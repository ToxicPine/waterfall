//! Decide whether a reply fits a diagram, a callout on one output, or the floating bar.
use super::Layout;
use crate::{
    cursor::Cursor,
    ink::{Color, Ink, TextBlock},
};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use tiny_skia::Rect;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Caption<'a> {
    Placed,
    Floating(&'a str),
}

pub(crate) fn caption_text(raw: &str) -> &str {
    raw.strip_prefix("@label ").unwrap_or(raw)
}

impl Layout {
    pub(super) fn caption<'a>(&self, ink: &mut Ink, cmd: &'a Value) -> Result<Caption<'a>> {
        let raw = cmd["text"].as_str().context("Missing ink text")?;
        let text = caption_text(raw);
        ensure!(
            !text.trim().is_empty() && !text.contains('\0') && text.len() <= 65536,
            "Invalid ink text"
        );
        // A text reply has no spatial requirement. Missing, relative without an
        // origin, or off-screen label positions can still yield readable text.
        let Some((x, y)) = ink.caption_anchor(&cmd["points"]) else {
            return Ok(Caption::Floating(text));
        };
        if x < 0. || y < 0. {
            return Ok(Caption::Floating(text));
        }
        let cursor = Cursor {
            x: x.round() as u32,
            y: y.round() as u32,
        };
        let Ok(point) = self.position(cursor) else {
            return Ok(Caption::Floating(text));
        };
        let Some(rect) = self
            .regions
            .iter()
            .map(|o| o.rect)
            .find(|r| r.contains(point))
        else {
            return Ok(Caption::Floating(text));
        };
        let scale = f64::from(self.screen.height) / f64::from(self.bounds.height);
        // A box may straddle a gap. Only use the part on the anchor's output.
        let (left, top) = self.video_point((rect.x, rect.y));
        let (right, bottom) =
            self.video_point((rect.x + rect.width as i32, rect.y + rect.height as i32));
        let color = cmd["color"].as_str();
        if let Some(output) = Rect::from_ltrb(left as f32, top as f32, right as f32, bottom as f32)
            && ink.label_diagram(
                (x, y),
                output,
                scale as f32,
                text,
                Color::parse(color.unwrap_or("primary")),
            )?
        {
            return Ok(Caption::Placed);
        }
        if raw == text {
            return Ok(Caption::Floating(text));
        }
        // Keep a short, intentional callout on its target output, including
        // the background padding. Longer labels become floating captions.
        let width = rect.width as i32;
        let height = rect.height as i32;
        let block = TextBlock::new(text, 17., (width - 16).min(480))?;
        if block.line_count() != 1 || block.width + 16 > width || block.height + 8 > height {
            return Ok(Caption::Floating(text));
        }
        let at = self.video_point((
            point.0.clamp(rect.x + 8, rect.x + width - block.width - 8),
            point
                .1
                .clamp(rect.y + 4, rect.y + height - block.height - 4),
        ));
        ink.label_at(at, text, 17. * scale, Color::parse(color.unwrap_or("cyan")))?;
        Ok(Caption::Placed)
    }
}
