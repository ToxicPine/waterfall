use super::{
    Canvas, Color, Drawing, Point, draw_background,
    layer::{Layer, Mark},
    reveal::Reveal,
    shadow_depth,
    text::{ShapedLine, TextLayout, draw_shaped_lines, shape_lines},
};
use anyhow::{Result, ensure};
use std::time::Instant;
use tiny_skia::{BlendMode, Paint, Pixmap, Rect, Transform};

const DESKTOP_WIDTH: i32 = 900;

#[derive(Clone, Copy)]
struct CardStyle {
    size: f32,
    pad_x: f32,
    pad_y: f32,
    line_height: f32,
    color: Color,
}

impl CardStyle {
    fn new(size: f32, color: Color) -> Self {
        Self {
            size,
            pad_x: (size * 0.58).round(),
            pad_y: (size * 0.32).round(),
            line_height: (size * 1.36).ceil().max(size + 1.),
            color,
        }
    }
}

pub(super) struct Card {
    anchor: Point,
    last_input_y: f64,
    style: CardStyle,
    lines: Vec<ShapedLine>,
    reveal: Reveal,
    width: f32,
    placement: Transform,
    above: Vec<Rect>,
    is_reply: bool,
}

impl Card {
    fn new(anchor: Point, size: f32, color: Color) -> Self {
        Self {
            anchor,
            last_input_y: anchor.1,
            style: CardStyle::new(size, color),
            lines: vec![],
            reveal: Reveal::default(),
            width: 0.0,
            placement: Transform::identity(),
            above: Vec::new(),
            is_reply: true,
        }
    }

    pub(super) fn is_reply(&self) -> bool {
        self.is_reply
    }

    pub(super) fn diagram_label(
        text: &str,
        color: Color,
        area: Rect,
        scale: f32,
    ) -> Result<Option<Self>> {
        // Shape at the same readable desktop size as X11 callouts, then place
        // the whole card (including shadow) in the box in video coordinates.
        let mut card = Self::new((0., 0.), 17., color);
        card.is_reply = false;
        let width = (area.width() / scale).min(480.) as i32;
        let height = (area.height() / scale) as i32;
        card.shape(text.trim(), width, height, false)?;
        // Leave prose and anything that would shrink below 12 desktop
        // pixels to the floating reply window.
        if card.lines.len() > 2 || card.style.size * card.placement.sx < 12. {
            return Ok(None);
        }
        let scale = scale * card.placement.sx;
        let w = card.total_width() * scale;
        let h = (card.height(card.lines.len()) + shadow_depth(card.style.size)) * scale;
        card.placement = Transform::from_translate(
            area.left() + (area.width() - w) / 2.,
            area.top() + (area.height() - h) / 2.,
        )
        .pre_scale(scale, scale);
        Ok(Some(card))
    }

    fn height(&self, count: usize) -> f32 {
        self.style.line_height * count as f32 + 2.0 * self.style.pad_y
    }

    fn total_width(&self) -> f32 {
        self.width + 2.0 * self.style.pad_x
    }

    fn place(&mut self, w: f32, h: f32) {
        // A second line, whether wrapped or stacked, fills the reply column.
        if self.is_reply && self.lines.len() > 1 {
            self.width = self.width.max(self.wrap_width(w as i32) as f32);
        }
        let width = self.total_width();
        let height = self.height(self.lines.len()) + shadow_depth(self.style.size);
        let room = if self.lines.len() == 1 {
            (h - self.anchor.1 as f32).max(20.0).min(h)
        } else {
            h
        };
        let scale = 1.0_f32.min(room / height).min(w / width);
        let x = (self.anchor.0.round() as f32 - self.style.pad_x * scale)
            .min(w - width * scale)
            .max(0.0);
        let y = (self.anchor.1.round() as f32)
            .min(h - height * scale)
            .max(0.0);
        self.placement = Transform::from_translate(x, y).pre_scale(scale, scale);
    }

    pub(super) fn bounds(&self) -> Rect {
        let bottom = self.placement.ty
            + (self.height(self.lines.len()) + shadow_depth(self.style.size)) * self.placement.sy;
        let left = self.placement.tx.floor();
        let top = self.placement.ty.floor();
        let right = self.right().ceil().max(left + 1.0);
        let bottom = bottom.ceil().max(top + 1.0);
        Rect::from_ltrb(left, top, right, bottom).expect("non-empty card bounds")
    }

    pub(super) fn text_bottom(&self) -> f32 {
        // Bottom edge of the line box, excluding bottom padding.
        self.placement.ty + (self.height(self.lines.len()) - self.style.pad_y) * self.placement.sy
    }

    fn grazes(&self, bottom: f32) -> bool {
        let y = self.placement.ty;
        y < bottom && y + self.style.pad_y * self.placement.sy >= bottom
    }

    fn accepts(&self, other: &Self, text_scale: f64) -> bool {
        let bottom = self.placement.ty + self.height(self.lines.len()) * self.placement.sy;
        // Input anchors stay in video coordinates when the user shrinks the text.
        let next = self.last_input_y + 1.8 * f64::from(self.style.line_height) / text_scale;
        self.style.color == other.style.color
            && (self.style.size - other.style.size).abs() <= self.style.size * 0.25
            && other.anchor.1 > self.last_input_y
            && other.anchor.1 <= f64::from(bottom).max(next)
            && self.placement.tx < other.right()
            && other.placement.tx < self.right()
    }

    fn right(&self) -> f32 {
        self.placement.tx + self.total_width() * self.placement.sx
    }

    fn wrap_width(&self, w: i32) -> i32 {
        let available = (w - 2 * self.style.pad_x as i32).max(1);
        if w >= DESKTOP_WIDTH {
            available.min((w as f32 * 0.42) as i32).max(1)
        } else {
            available
        }
    }

    fn shape(&mut self, text: &str, w: i32, h: i32, animate: bool) -> Result<()> {
        let available = (w - 2 * self.style.pad_x as i32).max(1);
        let wrap = self.wrap_width(w);
        let mut shaped = shape_lines(text, f64::from(self.style.size), wrap, animate)?;
        // Widen very long standalone replies instead of crushing them into a narrow column.
        if self.lines.is_empty()
            && wrap < available
            && self.height(shaped.lines.len()) + shadow_depth(self.style.size) > h as f32
        {
            shaped = shape_lines(text, f64::from(self.style.size), available, animate)?;
            self.width = available as f32;
        }
        self.width = self.width.max(shaped.width);
        self.lines.extend(shaped.lines);
        self.place(w as f32, h as f32);
        Ok(())
    }

    pub(super) fn finish_reveal(&mut self) {
        self.reveal = Reveal::default();
    }

    pub(super) fn next_reveal(&self, now: Instant) -> Option<Instant> {
        self.reveal.next(now)
    }

    pub(super) fn paint_background_only(&self, pixmap: &mut Pixmap, transform: Transform) {
        let placed = transform.pre_concat(self.placement);
        let width = self.total_width();
        let height = self.height(self.lines.len());
        draw_background(
            pixmap,
            placed,
            width,
            height,
            self.style.size * 0.72,
            shadow_depth(self.style.size),
            self.style.color.label_background(),
        );
        if !self.above.is_empty() {
            let canvas =
                Rect::from_xywh(0.0, 0.0, pixmap.width() as f32, pixmap.height() as f32).unwrap();
            let clear = Paint {
                blend_mode: BlendMode::Clear,
                anti_alias: false,
                ..Paint::default()
            };
            for above in &self.above {
                if self.grazes(above.bottom())
                    && let Some(rect) = above
                        .transform(transform)
                        .and_then(|r| r.intersect(&canvas))
                        .and_then(|r| r.round_out())
                    && let Some(rect) = Rect::from_xywh(
                        rect.left() as f32,
                        rect.top() as f32,
                        rect.width() as f32,
                        rect.height() as f32,
                    )
                {
                    pixmap.fill_rect(rect, &clear, Transform::identity(), None);
                }
            }
        }
    }

    pub(super) fn paint(
        &self,
        pixmap: &mut Pixmap,
        transform: Transform,
        now: Option<Instant>,
    ) -> Result<()> {
        let placed = transform.pre_concat(self.placement);
        let width = self.total_width();
        let height = self.height(self.lines.len());
        self.paint_background_only(pixmap, transform);
        draw_shaped_lines(
            pixmap,
            placed,
            &TextLayout {
                lines: &self.lines,
                reveal: now.and_then(|time| self.reveal.visible(time)),
                pad_x: self.style.pad_x,
                pad_y: self.style.pad_y,
                line_height: self.style.line_height,
                box_w: width,
                box_h: height,
                color: self.style.color,
            },
        )
    }

    pub(super) fn needs_layer(&self) -> bool {
        !self.above.is_empty()
    }
}

impl Drawing {
    pub(super) fn add_card(
        &mut self,
        canvas: Canvas,
        anchor: Point,
        size: f64,
        color: Color,
        text: &str,
        now: Option<Instant>,
    ) -> Result<()> {
        ensure!(!text.trim().is_empty(), "Empty ink text");
        // Desktop ink uses 720p coordinates for a 1080p reference display.
        let size = if canvas.width >= DESKTOP_WIDTH {
            size * (2.0 / 3.0)
        } else {
            size
        };
        let size = ((size * canvas.text_scale) as f32)
            .min(canvas.width.min(canvas.height) as f32 / 2.0)
            .max(1.0);
        let mut new = Card::new(anchor, size, color);
        new.shape(text, canvas.width, canvas.height, now.is_some())?;
        // A translucent replacement must not show the previous glyphs through it.
        if self.can_stack
            && let Some(previous) = self.items.last_mut().and_then(Layer::stackable_card)
            && previous.anchor == anchor
        {
            self.items.pop();
        }
        if self.can_stack
            && let Some(card) = self.items.last_mut().and_then(Layer::stackable_card)
            && card.accepts(&new, canvas.text_scale)
        {
            let old_len = card.lines.len();
            if card.style.size != size {
                card.shape(text, canvas.width, canvas.height, now.is_some())?;
            } else {
                card.width = card.width.max(new.width);
                card.lines.append(&mut new.lines);
                card.place(canvas.width as f32, canvas.height as f32);
            }
            if let Some(now) = now {
                card.reveal.append(&mut card.lines, old_len, now);
            }
            card.last_input_y = anchor.1;
        } else {
            if let Some(now) = now {
                new.reveal.append(&mut new.lines, 0, now);
            }
            for item in &self.items {
                if let Mark::Card(card) = &item.mark {
                    let bottom = card.text_bottom();
                    if new.grazes(bottom) {
                        let bounds = card.bounds();
                        if new.placement.tx < bounds.right()
                            && bounds.left() < new.right()
                            && let Some(area) =
                                Rect::from_ltrb(bounds.left(), bounds.top(), bounds.right(), bottom)
                            && !new.above.contains(&area)
                        {
                            new.above.push(area);
                        }
                    }
                }
            }
            self.items.push(Layer::new(Mark::Card(new)));
        }
        Ok(())
    }
}
