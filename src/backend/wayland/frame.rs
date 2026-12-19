//! Shared frame timing and reusable paint buffers for both Wayland overlays.
use crate::ink::{Ink, PaintScratch, View};
use anyhow::{Context, Result};
use std::time::{Duration, Instant};
use tiny_skia::{Color as SkiaColor, Pixmap};

const FRAME_INTERVAL: Duration = Duration::from_millis(25);

fn next_animation_deadline(previous: Option<Instant>, now: Instant, end: Instant) -> Instant {
    let step = match previous {
        Some(deadline) if deadline > now => deadline.min(now + FRAME_INTERVAL),
        Some(deadline) if deadline + FRAME_INTERVAL > now => deadline + FRAME_INTERVAL,
        _ => now + FRAME_INTERVAL,
    };
    step.min(end).max(now + Duration::from_millis(1))
}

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
        previous_deadline: Option<Instant>,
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
        let next_frame = ink
            .paint_at(&mut frame.pixels, view, now, &mut frame.layers)?
            .map(|end| next_animation_deadline(previous_deadline, now, end));
        Ok((frame, next_frame))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_animation_deadline_paces_frames_and_clamps_to_settle() {
        let t0 = Instant::now();
        let end = t0 + Duration::from_millis(200);
        let first = next_animation_deadline(None, t0, end);
        assert_eq!(first, t0 + FRAME_INTERVAL);

        // Drift-free stepping when waking slightly after deadline.
        let second = next_animation_deadline(Some(first), first + Duration::from_millis(2), end);
        assert_eq!(second, first + FRAME_INTERVAL);

        // Long stall skips missed frames instead of bursting.
        let stalled = t0 + Duration::from_millis(120);
        assert_eq!(
            next_animation_deadline(Some(first), stalled, end),
            stalled + FRAME_INTERVAL
        );

        // Final tick clamps to exact settle instant, with a 1ms minimum floor.
        let near = end - Duration::from_millis(10);
        assert_eq!(next_animation_deadline(None, near, end), end);
        let tiny = end - Duration::from_micros(200);
        assert_eq!(
            next_animation_deadline(None, tiny, end),
            tiny + Duration::from_millis(1)
        );
    }
}
