//! Video frame payloads and length-prefixed stdin framing for `waterfall-rtc`.
//!
//! Wire packets on `waterfall-rtc`'s stdin are each preceded by a 4-byte big-endian
//! length. Payload discrimination is unambiguous by prefix:
//! - `b"\x00FFR"`: raw uncompressed frame (16-byte header + pixel bytes)
//! - `b"\x00FFK"`: repeat the previously delivered frame (4 bytes total)
//! - anything else: UTF-8 JSON control message (`{...}`)
use anyhow::{Context, Result, bail, ensure};
use bytes::Bytes;
use image::{ExtendedColorType, RgbImage, codecs::jpeg::JpegEncoder};

/// Maximum length-prefixed stdin packet between `waterfall` and `waterfall-rtc`.
/// Sized for uncompressed RGB24 frames up to max scaled ultrawide resolutions
/// (8192x720 RGB24 is 17.7 MiB).
pub const MAX_MEDIA_PACKET_SIZE: usize = 24 * 1024 * 1024;

/// 4-byte magic prefix for raw uncompressed video frames (`\x00FFR`).
/// Leading NUL cannot appear at the start of UTF-8 JSON.
pub const RAW_FRAME_MAGIC: [u8; 4] = [0x00, b'F', b'F', b'R'];
pub const RAW_FRAME_HEADER_LEN: usize = 16;

/// 4-byte packet asking `waterfall-rtc` to re-encode the previously delivered frame
/// without re-transmitting pixels or re-running decode / RGB->YUV conversion.
pub const REPEAT_FRAME_MAGIC: [u8; 4] = [0x00, b'F', b'F', b'K'];

/// Uncompressed pixel layout carried after `RAW_FRAME_HEADER_LEN`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum RawPixelFormat {
    /// Tightly packed 8-bit RGB (`width * height * 3` bytes).
    Rgb24 = 1,
    /// Planar YUV 4:2:0 (`Y: w*h`, `U: (w/2)*(h/2)`, `V: (w/2)*(h/2)`).
    I420 = 2,
}

impl RawPixelFormat {
    pub fn from_tag(tag: u8) -> Result<Self> {
        match tag {
            1 => Ok(Self::Rgb24),
            2 => Ok(Self::I420),
            other => bail!("unsupported raw frame format tag: {other}"),
        }
    }

    /// Validate even positive dimensions and return the exact byte size of the pixel payload.
    pub fn payload_len(self, width: u32, height: u32) -> Result<usize> {
        ensure!(
            width > 0 && height > 0 && width.is_multiple_of(2) && height.is_multiple_of(2),
            "raw frame dimensions must be positive and even, got {width}x{height}"
        );
        let pixels = (width as usize)
            .checked_mul(height as usize)
            .context("raw frame dimensions overflow")?;
        let bytes = match self {
            Self::Rgb24 => pixels.checked_mul(3),
            Self::I420 => pixels.checked_mul(3).map(|n| n / 2),
        }
        .context("raw frame byte size overflow")?;
        ensure!(
            bytes <= MAX_MEDIA_PACKET_SIZE - RAW_FRAME_HEADER_LEN,
            "raw frame exceeds maximum packet size ({bytes} bytes)"
        );
        Ok(bytes)
    }
}

/// Immutable captured pixels shared by the media writer and snapshot consumers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VideoFrame {
    pub format: RawPixelFormat,
    pub width: u32,
    pub height: u32,
    pub data: Bytes,
}

impl VideoFrame {
    pub fn rgb24(width: u32, height: u32, data: impl Into<Bytes>) -> Result<Self> {
        Self::raw(RawPixelFormat::Rgb24, width, height, data)
    }

    pub fn i420(width: u32, height: u32, data: impl Into<Bytes>) -> Result<Self> {
        Self::raw(RawPixelFormat::I420, width, height, data)
    }

    pub fn raw(
        format: RawPixelFormat,
        width: u32,
        height: u32,
        data: impl Into<Bytes>,
    ) -> Result<Self> {
        let data = data.into();
        let expected = format.payload_len(width, height)?;
        ensure!(
            data.len() == expected,
            "raw frame payload size mismatch: got {}, expected {expected}",
            data.len()
        );
        Ok(Self {
            format,
            width,
            height,
            data,
        })
    }

    pub fn from_rgb_image(rgb: RgbImage) -> Result<Self> {
        let (width, height) = rgb.dimensions();
        Self::rgb24(width, height, rgb.into_raw())
    }

    pub fn same_content(&self, other: &Self) -> bool {
        self.format == other.format
            && self.width == other.width
            && self.height == other.height
            && bytes_same(&self.data, &other.data)
    }

    /// Only still-image consumers pay for JPEG encoding.
    pub fn jpeg(&self) -> Result<Vec<u8>> {
        ensure!(
            self.format == RawPixelFormat::Rgb24,
            "Expected an RGB capture for a still image"
        );
        let mut jpeg = Vec::new();
        JpegEncoder::new_with_quality(&mut jpeg, 80).encode(
            &self.data,
            self.width,
            self.height,
            ExtendedColorType::Rgb8,
        )?;
        Ok(jpeg)
    }
    pub fn to_wire_bytes(&self) -> Result<Vec<u8>> {
        let mut packet = Vec::with_capacity(RAW_FRAME_HEADER_LEN + self.data.len());
        packet.extend_from_slice(&encode_raw_header(self.format, self.width, self.height));
        packet.extend_from_slice(&self.data);
        Ok(packet)
    }
}

fn bytes_same(a: &Bytes, b: &Bytes) -> bool {
    (a.len() == b.len() && std::ptr::eq(a.as_ptr(), b.as_ptr())) || a == b
}

/// Build the 16-byte raw frame header:
/// `[0..4]` magic, `[4]` format tag, `[5..8]` reserved zeros,
/// `[8..12]` width BE u32, `[12..16]` height BE u32.
pub fn encode_raw_header(
    format: RawPixelFormat,
    width: u32,
    height: u32,
) -> [u8; RAW_FRAME_HEADER_LEN] {
    let mut header = [0u8; RAW_FRAME_HEADER_LEN];
    header[..4].copy_from_slice(&RAW_FRAME_MAGIC);
    header[4] = format as u8;
    header[8..12].copy_from_slice(&width.to_be_bytes());
    header[12..16].copy_from_slice(&height.to_be_bytes());
    header
}

/// Zero-copy view of a validated raw video frame packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RawFrameRef<'a> {
    pub format: RawPixelFormat,
    pub width: u32,
    pub height: u32,
    pub data: &'a [u8],
}

/// Decoded packet classification for a length-prefixed `waterfall-rtc` stdin payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IncomingPacket<'a> {
    Raw(RawFrameRef<'a>),
    Repeat,
    Json(&'a [u8]),
}

pub fn parse_raw_frame(packet: &[u8]) -> Result<RawFrameRef<'_>> {
    ensure!(
        packet.len() >= RAW_FRAME_HEADER_LEN,
        "truncated raw frame header"
    );
    ensure!(packet[..4] == RAW_FRAME_MAGIC, "invalid raw frame magic");
    let format = RawPixelFormat::from_tag(packet[4])?;
    ensure!(
        packet[5..8] == [0, 0, 0],
        "non-zero reserved bytes in raw frame header"
    );
    let width = u32::from_be_bytes(packet[8..12].try_into().unwrap());
    let height = u32::from_be_bytes(packet[12..16].try_into().unwrap());
    let expected = format.payload_len(width, height)?;
    let data = &packet[RAW_FRAME_HEADER_LEN..];
    ensure!(
        data.len() == expected,
        "raw frame payload size mismatch: got {}, expected {expected}",
        data.len()
    );
    Ok(RawFrameRef {
        format,
        width,
        height,
        data,
    })
}

pub fn classify_packet(packet: &[u8]) -> Result<IncomingPacket<'_>> {
    if packet.starts_with(&RAW_FRAME_MAGIC) {
        Ok(IncomingPacket::Raw(parse_raw_frame(packet)?))
    } else if packet.starts_with(&REPEAT_FRAME_MAGIC) {
        ensure!(
            packet.len() == REPEAT_FRAME_MAGIC.len(),
            "unexpected trailing bytes in repeat frame packet"
        );
        Ok(IncomingPacket::Repeat)
    } else {
        Ok(IncomingPacket::Json(packet))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_classification_distinguishes_json_raw_and_repeat() -> Result<()> {
        assert_eq!(
            classify_packet(br#"{"kind":"dc_send"}"#)?,
            IncomingPacket::Json(br#"{"kind":"dc_send"}"#)
        );

        let rgb = VideoFrame::rgb24(4, 2, vec![42u8; 4 * 2 * 3])?;
        let rgb_wire = rgb.to_wire_bytes()?;
        assert_eq!(rgb_wire.len(), RAW_FRAME_HEADER_LEN + 24);
        assert_eq!(
            classify_packet(&rgb_wire)?,
            IncomingPacket::Raw(RawFrameRef {
                format: RawPixelFormat::Rgb24,
                width: 4,
                height: 2,
                data: &[42u8; 24],
            })
        );

        let i420 = VideoFrame::i420(4, 2, vec![128u8; 4 * 2 * 3 / 2])?;
        let i420_wire = i420.to_wire_bytes()?;
        assert_eq!(i420_wire.len(), RAW_FRAME_HEADER_LEN + 12);
        assert_eq!(
            classify_packet(&i420_wire)?,
            IncomingPacket::Raw(RawFrameRef {
                format: RawPixelFormat::I420,
                width: 4,
                height: 2,
                data: &[128u8; 12],
            })
        );

        assert_eq!(
            classify_packet(&REPEAT_FRAME_MAGIC)?,
            IncomingPacket::Repeat
        );
        Ok(())
    }

    #[test]
    fn raw_frame_validation_rejects_malformed_headers_and_sizes() {
        // Truncated header
        assert!(classify_packet(&RAW_FRAME_MAGIC).is_err());

        // Unknown pixel format tag
        let mut bad_format = encode_raw_header(RawPixelFormat::Rgb24, 2, 2).to_vec();
        bad_format[4] = 99;
        bad_format.extend_from_slice(&[0u8; 12]);
        assert!(classify_packet(&bad_format).is_err());

        // Non-zero reserved bytes
        let mut bad_reserved = encode_raw_header(RawPixelFormat::Rgb24, 2, 2).to_vec();
        bad_reserved[5] = 1;
        bad_reserved.extend_from_slice(&[0u8; 12]);
        assert!(classify_packet(&bad_reserved).is_err());

        // Odd or zero dimensions
        assert!(VideoFrame::rgb24(3, 2, vec![0u8; 18]).is_err());
        assert!(VideoFrame::rgb24(2, 3, vec![0u8; 18]).is_err());
        assert!(VideoFrame::rgb24(0, 2, vec![]).is_err());
        assert!(VideoFrame::i420(3, 2, vec![0u8; 9]).is_err());

        // Payload length mismatch
        let mut short_payload = encode_raw_header(RawPixelFormat::Rgb24, 4, 2).to_vec();
        short_payload.extend_from_slice(&[0u8; 10]);
        assert!(classify_packet(&short_payload).is_err());

        // Trailing bytes on repeat packet
        let mut bad_repeat = REPEAT_FRAME_MAGIC.to_vec();
        bad_repeat.push(0);
        assert!(classify_packet(&bad_repeat).is_err());
    }

    #[test]
    fn same_content_matches_shared_and_distinct_allocations() -> Result<()> {
        let a = VideoFrame::rgb24(2, 2, vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12])?;
        let a_clone = a.clone();
        let b = VideoFrame::rgb24(2, 2, vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12])?;
        let c = VideoFrame::rgb24(2, 2, vec![9; 12])?;

        assert!(a.same_content(&a_clone));
        assert!(a.same_content(&b));
        assert!(!a.same_content(&c));

        Ok(())
    }

    #[test]
    fn still_image_encodes_rgb24() -> Result<()> {
        let rgb = VideoFrame::rgb24(4, 4, vec![200u8; 4 * 4 * 3])?;
        let encoded = rgb.jpeg()?;
        assert!(encoded.starts_with(&[0xff, 0xd8]));
        let decoded = image::load_from_memory(&encoded)?.into_rgb8();
        assert_eq!(decoded.dimensions(), (4, 4));
        Ok(())
    }
}
