//! Reusable paint buffers for both Wayland overlays.
use crate::ink::{Ink, PaintScratch, View};
use anyhow::{Context, Result};
use std::time::Instant;
use tiny_skia::{Color as SkiaColor, Pixmap};

/// The output may be converted to a backend-specific pixel format after
/// painting. Always clear a reused buffer before drawing the next frame.
pub(super) struct FrameScratch {
    pub pixels: Pixmap,
    layers: PaintScratch,
}

impl FrameScratch {
    pub fn paint(
        previous: Option<Self>,
        ink: &Ink,
        (width, height): (u32, u32),
        view: Option<View>,
        now: Instant,
    ) -> Result<(Self, Option<Instant>)> {
        let mut frame = match previous {
            Some(mut frame) if frame.pixels.width() == width && frame.pixels.height() == height => {
                frame.pixels.fill(SkiaColor::TRANSPARENT);
                frame
            }
            _ => Self {
                pixels: Pixmap::new(width, height).context("Failed to allocate overlay buffer")?,
                layers: PaintScratch::default(),
            },
        };
        let next_frame = ink.paint_at(&mut frame.pixels, view, now, &mut frame.layers)?;
        Ok((frame, next_frame))
    }
}
