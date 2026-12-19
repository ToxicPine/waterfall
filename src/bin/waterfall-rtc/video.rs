//! The current input is immutable. A conversion buffer is either spare
//! storage for a pending frame or the prepared pixels of one specific input.
use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use waterfall::frame::{
    IncomingPacket, RAW_FRAME_HEADER_LEN, RawPixelFormat, VideoFrame, classify_packet,
};
use waterfall::protocol::rtc::Control;

use openh264::OpenH264API;
use openh264::encoder::{BitRate, Encoder, EncoderConfig, FrameRate, IntraFramePeriod, Profile};
use openh264::formats::{RgbSliceU8, YUVBuffer, YUVSlices, YUVSource};

pub(super) enum MediaPacket {
    Video(Update),
    Control(Control),
}

pub(super) enum Update {
    Replace(VideoFrame),
    Repeat,
}

impl MediaPacket {
    pub fn parse(packet: Vec<u8>) -> Result<Self> {
        let packet = Bytes::from(packet);
        let source = match classify_packet(&packet)? {
            IncomingPacket::Json(data) => {
                return Ok(Self::Control(
                    waterfall::protocol::decode(data).context("Decoding media control")?,
                ));
            }
            IncomingPacket::Repeat => return Ok(Self::Video(Update::Repeat)),

            IncomingPacket::Raw(raw) => VideoFrame {
                format: raw.format,
                width: raw.width,
                height: raw.height,
                data: packet.slice(RAW_FRAME_HEADER_LEN..),
            },
        };
        Ok(Self::Video(Update::Replace(source)))
    }
}

fn encoder() -> Result<Encoder> {
    let config = EncoderConfig::new()
        .bitrate(BitRate::from_bps(3_000_000))
        .max_frame_rate(FrameRate::from_hz(15.0))
        .profile(Profile::Baseline)
        .intra_frame_period(IntraFramePeriod::from_num_frames(20))
        .skip_frames(true);
    Ok(Encoder::with_api_config(
        OpenH264API::from_source(),
        config,
    )?)
}

enum Pixels {
    Converted(YUVBuffer),
    // Slices share the original immutable packet with the duplicate check.
    Planar {
        y: Bytes,
        u: Bytes,
        v: Bytes,
        dims: (usize, usize),
    },
}

impl Pixels {
    fn prepare(source: &VideoFrame, spare: Option<YUVBuffer>) -> Self {
        let dims = (source.width as usize, source.height as usize);
        let data = &source.data;
        if source.format == RawPixelFormat::I420 {
            let n = dims.0 * dims.1;
            return Self::Planar {
                y: data.slice(..n),
                u: data.slice(n..n + n / 4),
                v: data.slice(n + n / 4..),
                dims,
            };
        }
        let rgb = data.as_ref();
        let source = RgbSliceU8::new(rgb, dims);
        let yuv = match spare {
            Some(mut buffer) if buffer.dimensions() == dims => {
                buffer.read_rgb8(source);
                buffer
            }
            _ => YUVBuffer::from_rgb8_source(source),
        };
        Self::Converted(yuv)
    }

    fn encode(&self, codec: &mut Encoder) -> Result<Bytes> {
        let encoded = match self {
            Self::Converted(buffer) => codec.encode(buffer)?,
            Self::Planar { y, u, v, dims } => {
                let (w, _) = *dims;
                let planes = YUVSlices::new((y, u, v), *dims, (w, w / 2, w / 2));
                codec.encode(&planes)?
            }
        };
        Ok(encoded.to_vec().into())
    }
}

enum Frame {
    Pending {
        source: VideoFrame,
        spare: Option<YUVBuffer>,
    },
    Ready {
        source: VideoFrame,
        pixels: Pixels,
    },
}

impl Frame {
    fn source(&self) -> &VideoFrame {
        match self {
            Self::Pending { source, .. } | Self::Ready { source, .. } => source,
        }
    }

    fn recycle(self) -> Option<YUVBuffer> {
        match self {
            Self::Pending { spare, .. } => spare,
            Self::Ready {
                pixels: Pixels::Converted(buffer),
                ..
            } => Some(buffer),
            Self::Ready {
                pixels: Pixels::Planar { .. },
                ..
            } => None,
        }
    }
}

pub(super) struct FrameEncoder {
    codec: Encoder,
    frame: Option<Frame>,
    #[cfg(test)]
    pub conversions: u64,
    #[cfg(test)]
    pub cache_hits: u64,
}

impl FrameEncoder {
    pub fn new() -> Result<Self> {
        Ok(Self {
            codec: encoder()?,
            frame: None,
            #[cfg(test)]
            conversions: 0,
            #[cfg(test)]
            cache_hits: 0,
        })
    }

    pub fn ingest(&mut self, update: Update) -> Result<()> {
        match update {
            Update::Repeat => ensure!(
                self.frame.is_some(),
                "received repeat frame before any full frame"
            ),
            Update::Replace(source) => {
                if !self
                    .frame
                    .as_ref()
                    .is_some_and(|frame| frame.source().same_content(&source))
                {
                    self.frame = Some(Frame::Pending {
                        source,
                        spare: self.frame.take().and_then(Frame::recycle),
                    });
                }
            }
        }
        Ok(())
    }

    pub fn encode_current(&mut self) -> Result<Bytes> {
        // Defer conversion until connected. A failed decode leaves no input
        // available for Repeat, even if an older allocation could be reused.
        let frame = self.frame.take().context("no video frame ingested")?;
        let (source, pixels) = match frame {
            Frame::Pending { source, spare } => {
                let pixels = Pixels::prepare(&source, spare);
                #[cfg(test)]
                if matches!(pixels, Pixels::Converted(_)) {
                    self.conversions += 1;
                }
                (source, pixels)
            }
            Frame::Ready { source, pixels } => {
                #[cfg(test)]
                {
                    self.cache_hits += 1;
                }
                (source, pixels)
            }
        };
        let result = pixels.encode(&mut self.codec);
        self.frame = Some(Frame::Ready { source, pixels });
        result
    }
}
