//! Immutable annotation label placement.
use super::{
    Canvas, Color, Point, draw_background, shadow_depth,
    text::{ShapedText, TextLayout, draw_shaped_lines, shape_lines},
};
use anyhow::{Result, ensure};
use tiny_skia::{Pixmap, Rect, Transform};

pub(super) enum LabelAnchor {
    At(Point),
    Box { rect: Rect, half_stroke: f32 },
}

pub(super) struct LabelLayout {
    x: f64,
    y: f64,
    scale: f64,
    width: f64,
    height: f64,
    shadow: f64,
    size: f64,
    pad_x: f64,
    pad_y: f64,
    shaped: ShapedText,
}

impl LabelLayout {
    pub(super) fn new(canvas: Canvas, anchor: LabelAnchor, text: &str, size: f64) -> Result<Self> {
        ensure!(!text.trim().is_empty(), "Empty ink text");
        let Canvas {
            width: canvas_w,
            height: canvas_h,
            ..
        } = canvas;
        let (w, h) = (f64::from(canvas_w), f64::from(canvas_h));
        let size = size.min(h / 2.0).min(w / 2.0).max(1.0);
        let pad_x = (size * 0.58).round().max(8.0);
        let pad_y = (size * 0.32).round().max(5.0);
        let shaped = shape_lines(text, size, (canvas_w - 2 * pad_x as i32).max(1), false)?;
        let text_height = f64::from(shaped.line_height) * shaped.lines.len() as f64;
        let width = f64::from(shaped.width) + 2.0 * pad_x;
        let height = text_height + 2.0 * pad_y;
        let shadow = f64::from(shadow_depth(size as f32));
        let chip_height = height + shadow;
        const MIN_ROOM: f64 = 20.0;
        let fit = |room_w: f64, room_h: f64| 1.0f64.min(room_h / chip_height).min(room_w / width);
        let place_at_text = |px: f64, py: f64, room: f64| {
            let scale = fit(w, room);
            let x = (px.round() - pad_x * scale).min(w - width * scale).max(0.0);
            let y = py.round().min(h - chip_height * scale).max(0.0);
            (x, y, scale)
        };
        let (x, y, scale) = match anchor {
            LabelAnchor::At((x, y)) => {
                // Keep a single label below an adjacent box. Move multiline answers up to fit.
                let room = if shaped.lines.len() == 1 {
                    h.min((h - y).max(MIN_ROOM))
                } else {
                    h
                };
                place_at_text(x, y, room)
            }
            LabelAnchor::Box { rect, half_stroke } => {
                const GAP: f64 = 1.0;
                let x = f64::from(rect.left());
                let above = f64::from(rect.top() - half_stroke).floor();
                let below = h - f64::from(rect.bottom() + half_stroke).ceil();
                let place_above = || place_at_text(x, above - chip_height - GAP, h);
                if above.max(below) < MIN_ROOM {
                    let interior = |start: f32, end: f32, limit: f64| {
                        let start = f64::from(start + half_stroke).ceil().max(0.0);
                        let end = f64::from(end - half_stroke).floor().min(limit);
                        if end - start > 2.0 * GAP {
                            (start + GAP, end - GAP)
                        } else {
                            (start, end)
                        }
                    };
                    let (left, right) = interior(rect.left(), rect.right(), w);
                    let (top, bottom) = interior(rect.top(), rect.bottom(), h);
                    if right > left && bottom > top {
                        (left, top, fit(right - left, bottom - top))
                    } else {
                        place_above()
                    }
                } else if above >= chip_height + GAP {
                    place_above()
                } else if below > above {
                    place_at_text(x, h - below + GAP, h.min(below - GAP))
                } else {
                    place_at_text(x, 0.0, above - GAP)
                }
            }
        };

        Ok(Self {
            x,
            y,
            scale,
            width,
            height,
            shadow,
            size,
            pad_x,
            pad_y,
            shaped,
        })
    }

    pub(super) fn paint(
        &self,
        pixmap: &mut Pixmap,
        transform: Transform,
        color: Color,
    ) -> Result<()> {
        let Self {
            x,
            y,
            scale,
            width,
            height,
            shadow,
            size,
            pad_x,
            pad_y,
            ref shaped,
        } = *self;
        let placed = transform
            .pre_translate(x as f32, y as f32)
            .pre_scale(scale as f32, scale as f32);
        draw_background(
            pixmap,
            placed,
            width as f32,
            height as f32,
            size as f32 * 0.72,
            shadow as f32,
            color.label_background(),
        );
        draw_shaped_lines(
            pixmap,
            placed,
            &TextLayout {
                lines: &shaped.lines,
                reveal: None,
                pad_x: pad_x as f32,
                pad_y: pad_y as f32,
                line_height: shaped.line_height,
                box_w: width as f32,
                box_h: height as f32,
                color,
            },
        )
    }
}
