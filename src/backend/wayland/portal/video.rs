//! Negotiated PipeWire format. Copy on the stream thread, convert only frames
//! requested by the encoder. Color management is independent of the compositor.
use crate::backend::pixels::{PackedRgb, to_byte};
use anyhow::{Context, Result, bail, ensure};
use gainforge::{
    GainHdrMetadata, MappingColorSpace, ToneMapping, ToneMappingMethod, create_tone_mapper_rgb10,
};
use image::RgbaImage;
use moxcms::ColorProfile;
use pipewire::spa::{
    param::video::{VideoFormat, VideoInfoRaw},
    sys::{
        SPA_VIDEO_COLOR_PRIMARIES_BT2020, SPA_VIDEO_COLOR_PRIMARIES_UNKNOWN,
        SPA_VIDEO_COLOR_RANGE_16_235, SPA_VIDEO_TRANSFER_ARIB_STD_B67,
        SPA_VIDEO_TRANSFER_SMPTE2084,
    },
};

#[derive(Clone)]
pub(super) struct VideoLayout {
    width: u32,
    height: u32,
    format: PackedRgb,
    limited: bool,
    mapper: Option<ToneMapping<u16>>,
}

pub(super) struct Frame {
    layout: VideoLayout,
    pixels: Vec<u8>,
}

impl VideoLayout {
    pub fn new(info: VideoInfoRaw) -> Result<Self> {
        let (width, height) = (info.size().width, info.size().height);
        ensure!(
            width > 0 && height > 0 && u64::from(width) * u64::from(height) <= 64 * 1024 * 1024,
            "Invalid PipeWire frame dimensions {width}x{height}"
        );
        let format = match info.format() {
            VideoFormat::RGBA => PackedRgb::Rgba,
            VideoFormat::RGBx => PackedRgb::Rgbx,
            VideoFormat::BGRA => PackedRgb::Bgra,
            VideoFormat::BGRx => PackedRgb::Bgrx,
            VideoFormat::RGB => PackedRgb::Rgb,
            VideoFormat::BGR => PackedRgb::Bgr,
            VideoFormat::xRGB_210LE | VideoFormat::ARGB_210LE => PackedRgb::Xrgb210,
            VideoFormat::xBGR_210LE | VideoFormat::ABGR_210LE => PackedRgb::Xbgr210,
            other => bail!("Unsupported PipeWire pixel format {other:?}"),
        };
        let profile = match info.transfer_function() {
            SPA_VIDEO_TRANSFER_SMPTE2084 => Some(ColorProfile::new_bt2020_pq()),
            SPA_VIDEO_TRANSFER_ARIB_STD_B67 => Some(ColorProfile::new_bt2020_hlg()),
            _ => None,
        };
        let mapper = if let Some(profile) = profile {
            ensure!(
                matches!(
                    info.color_primaries(),
                    SPA_VIDEO_COLOR_PRIMARIES_BT2020 | SPA_VIDEO_COLOR_PRIMARIES_UNKNOWN
                ),
                "Unsupported PipeWire HDR color primaries {}",
                info.color_primaries()
            );
            // Raw SPA video has no mastering peak. Assume a 1000-nit BT.2020
            // source and map to SDR reference white for the agent's sRGB frame.
            Some(
                create_tone_mapper_rgb10(
                    &profile,
                    &ColorProfile::new_srgb(),
                    ToneMappingMethod::Itu2408(GainHdrMetadata::new(1000., 203.)),
                    MappingColorSpace::Rgb(Default::default()),
                )
                .context("Creating the HDR to sRGB tone mapper")?,
            )
        } else {
            None
        };
        let limited = info.color_range() == SPA_VIDEO_COLOR_RANGE_16_235;
        tracing::debug!(
            width,
            height,
            ?format,
            limited,
            transfer = info.transfer_function(),
            primaries = info.color_primaries(),
            hdr = mapper.is_some(),
            "Negotiated PipeWire video"
        );
        Ok(Self {
            width,
            height,
            format,
            limited,
            mapper,
        })
    }

    fn full_range_rgb(&self, pixel: &mut [u8; 4]) -> [u16; 3] {
        let samples = if self.format.ten_bit() {
            let rgb = self.format.rgb10(*pixel);
            pixel[3] = 255;
            rgb
        } else {
            self.format.to_rgba(pixel);
            let [r, g, b, _] = *pixel;
            [r, g, b].map(u16::from)
        };
        // Studio swing is 16..235 for eight bits and 64..940 for ten.
        let (black, white) = match (self.limited, self.format.ten_bit()) {
            (false, true) => return samples,
            (false, false) => (0, 255),
            (true, false) => (16, 235),
            (true, true) => (64, 940),
        };
        let range = u32::from(white - black);
        samples
            .map(|v| ((u32::from(v.clamp(black, white) - black) * 1023 + range / 2) / range) as u16)
    }

    pub fn copy(&self, src: &[u8], stride: i32) -> Result<Frame> {
        let row = self.width as usize * self.format.bytes();
        let stride = if stride == 0 {
            row
        } else {
            usize::try_from(stride).context("Negative PipeWire stride")?
        };
        ensure!(
            stride >= row,
            "PipeWire stride {stride} smaller than row {row}"
        );
        let height = self.height as usize;
        let required = stride
            .checked_mul(height - 1)
            .and_then(|v| v.checked_add(row))
            .context("PipeWire buffer size overflow")?;
        ensure!(
            src.len() >= required,
            "Truncated PipeWire buffer: got {} bytes, need {required}",
            src.len()
        );
        let pixels = if stride == row {
            src[..required].to_vec()
        } else {
            let mut pixels = Vec::with_capacity(row * height);
            for line in src[..required].chunks(stride) {
                pixels.extend_from_slice(&line[..row]);
            }
            pixels
        };
        Ok(Frame {
            layout: self.clone(),
            pixels,
        })
    }
}

impl Frame {
    pub fn dimensions(&self) -> (u32, u32) {
        (self.layout.width, self.layout.height)
    }

    pub fn decode(&self) -> Result<RgbaImage> {
        let (width, height) = self.dimensions();
        let format = self.layout.format;
        let bpp = format.bytes();
        let mut image = RgbaImage::new(width, height);

        // Common SDR path. Preserve all eight bits and avoid any color LUTs.
        if self.layout.mapper.is_none() && !self.layout.limited {
            for (src, dst) in self
                .pixels
                .chunks_exact(bpp)
                .zip(image.as_chunks_mut::<4>().0)
            {
                dst[3] = 255;
                dst[..bpp].copy_from_slice(src);
                format.to_rgba(dst);
            }
            return Ok(image);
        }

        // Keep ten bits until after tone mapping. Reuse one pair of scanlines,
        // regardless of display height. Alpha never passes through the mapper.
        let mut rgb = vec![0u16; width as usize * 3];
        let mut mapped = vec![0u16; rgb.len()];
        for (src, dst) in self
            .pixels
            .chunks_exact(width as usize * bpp)
            .zip(image.chunks_exact_mut(width as usize * 4))
        {
            let pixels = dst.as_chunks_mut::<4>().0;
            for ((input, pixel), color) in src
                .chunks_exact(bpp)
                .zip(&mut *pixels)
                .zip(rgb.as_chunks_mut::<3>().0)
            {
                pixel[3] = 255;
                pixel[..bpp].copy_from_slice(input);
                *color = self.layout.full_range_rgb(pixel);
            }
            let output = match &self.layout.mapper {
                Some(mapper) => {
                    mapper
                        .tonemap_lane(&rgb, &mut mapped)
                        .context("Tone mapping PipeWire HDR video")?;
                    &mapped
                }
                None => &rgb,
            };
            for (pixel, color) in pixels.iter_mut().zip(output.as_chunks::<3>().0) {
                pixel[..3].copy_from_slice(&color.map(to_byte));
            }
        }
        Ok(image)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pipewire::spa::{sys::SPA_VIDEO_COLOR_PRIMARIES_BT709, utils::Rectangle};

    fn info(format: VideoFormat) -> VideoInfoRaw {
        let mut info = VideoInfoRaw::new();
        info.set_size(Rectangle {
            width: 1,
            height: 1,
        });
        info.set_format(format);
        info
    }

    fn pixel(info: VideoInfoRaw, bytes: [u8; 4]) -> Result<[u8; 4]> {
        Ok(VideoLayout::new(info)?
            .copy(&bytes, 0)?
            .decode()?
            .get_pixel(0, 0)
            .0)
    }

    #[test]
    fn ten_bit_sdr_uses_the_channel_masks_without_tone_mapping() -> Result<()> {
        let bytes = (1023u32 << 20 | 512 << 10).to_le_bytes();
        assert_eq!(
            pixel(info(VideoFormat::xRGB_210LE), bytes)?,
            [255, 128, 0, 255]
        );
        assert_eq!(
            pixel(info(VideoFormat::ABGR_210LE), bytes)?,
            [0, 128, 255, 255]
        );
        Ok(())
    }

    #[test]
    fn studio_swing_expands_before_conversion() -> Result<()> {
        let mut limited = info(VideoFormat::BGRA);
        limited.set_color_range(SPA_VIDEO_COLOR_RANGE_16_235);
        assert_eq!(pixel(limited, [16, 235, 240, 99])?, [255, 255, 0, 99]);
        limited.set_format(VideoFormat::xRGB_210LE);
        assert_eq!(
            pixel(limited, (940u32 << 20 | 64 << 10).to_le_bytes())?,
            [255, 0, 0, 255]
        );
        Ok(())
    }

    #[test]
    fn pq_and_hlg_use_their_tagged_transfer_function() -> Result<()> {
        let mut hdr = info(VideoFormat::xRGB_210LE);
        hdr.set_color_primaries(SPA_VIDEO_COLOR_PRIMARIES_BT2020);
        let gray = (512u32 * 0x100401).to_le_bytes();
        let sdr = pixel(hdr, gray)?;
        hdr.set_transfer_function(SPA_VIDEO_TRANSFER_SMPTE2084);
        let pq = pixel(hdr, gray)?;
        hdr.set_transfer_function(SPA_VIDEO_TRANSFER_ARIB_STD_B67);
        let hlg = pixel(hdr, gray)?;
        for result in [pq, hlg] {
            assert_ne!(result, sdr);
            assert!((1..255).contains(&result[0]), "{result:?}");
            assert_eq!(result[3], 255);
        }
        assert_ne!(pq, hlg);
        hdr.set_color_primaries(SPA_VIDEO_COLOR_PRIMARIES_BT709);
        assert!(VideoLayout::new(hdr).is_err());
        Ok(())
    }

    #[test]
    fn invalid_negotiation_and_stride_are_errors() {
        assert!(VideoLayout::new(info(VideoFormat::NV12)).is_err());
        assert!(VideoLayout::new(VideoInfoRaw::new()).is_err());
        let layout = VideoLayout::new(info(VideoFormat::BGRA)).unwrap();
        assert!(layout.copy(&[0; 4], -4).is_err());
        assert!(layout.copy(&[0; 4], 3).is_err());
    }
}
