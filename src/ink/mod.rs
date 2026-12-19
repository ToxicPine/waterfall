//! Ink is stored in video pixels, separately from the application and status layer.
use std::{
    collections::HashMap,
    f64::consts::{FRAC_PI_2, PI},
    time::Instant,
};

use anyhow::{Context as _, Result, bail, ensure};
use cosmic_text::Color as TextColor;
use serde_json::Value;
use tiny_skia::{
    Color as SkiaColor, FillRule, FilterQuality, LineCap, LineJoin, Paint, Path, PathBuilder,
    Pixmap, PixmapPaint, Rect, Stroke, Transform,
};

mod card;
mod label;
mod layer;
mod reveal;
mod shape;
mod text;

use card::Card;
use label::{LabelAnchor, LabelLayout};
pub(crate) use layer::PaintScratch;
use layer::{Layer, Mark};
use shape::{Shape, Shapes};
pub(crate) use text::TextBlock;

type Point = (f64, f64);

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Color(
    pub(crate) f64,
    pub(crate) f64,
    pub(crate) f64,
    pub(crate) f64,
);

impl Color {
    pub(crate) fn parse(name: &str) -> Self {
        let key = name.trim().to_ascii_lowercase();
        match key.as_str() {
            "red" => Self(1.0, 0.25, 0.25, 0.92),
            "green" => Self(0.20, 0.85, 0.45, 0.92),
            "blue" => Self(0.25, 0.58, 1.0, 0.92),
            "yellow" => Self(1.0, 0.85, 0.15, 0.92),
            "orange" => Self(1.0, 0.55, 0.15, 0.92),
            "purple" => Self(0.72, 0.35, 1.0, 0.92),
            "pink" => Self(1.0, 0.42, 0.72, 0.92),
            "magenta" => Self(0.95, 0.30, 0.85, 0.92),
            "white" => Self(1.0, 1.0, 1.0, 0.95),
            "black" => Self(0.08, 0.08, 0.10, 0.90),
            "gray" | "grey" => Self(0.65, 0.68, 0.72, 0.88),
            "primary" => Self(0.25, 0.75, 1.0, 0.95),
            "secondary" => Self(0.95, 0.65, 0.20, 0.90),
            hex if hex.starts_with('#')
                && matches!(hex.len(), 7 | 9)
                && hex[1..].bytes().all(|b| b.is_ascii_hexdigit()) =>
            {
                let component =
                    |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).unwrap() as f64 / 255.0;
                Self(
                    component(1),
                    component(3),
                    component(5),
                    if hex.len() == 9 { component(7) } else { 0.92 },
                )
            }
            _ => Self(0.15, 0.88, 0.95, 0.92),
        }
    }

    pub(crate) fn to_skia(self) -> SkiaColor {
        SkiaColor::from_rgba(self.0 as f32, self.1 as f32, self.2 as f32, self.3 as f32)
            .unwrap_or(SkiaColor::TRANSPARENT)
    }

    fn label_background(self) -> Self {
        let luma =
            0.2126 * self.0.powf(2.2) + 0.7152 * self.1.powf(2.2) + 0.0722 * self.2.powf(2.2);
        if luma < 0.18 {
            Self(0.97, 0.98, 1.0, 0.91)
        } else {
            Self(0.0, 0.0, 0.0, 0.86)
        }
    }

    fn to_text_color(self) -> TextColor {
        let byte = |v: f64| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
        TextColor::rgba(byte(self.0), byte(self.1), byte(self.2), byte(self.3))
    }

    pub(crate) fn paint(self) -> Paint<'static> {
        let mut paint = Paint::default();
        paint.set_color(self.to_skia());
        paint.anti_alias = true;
        paint
    }
}

pub(crate) fn pixmap_to_bgra_in_place(pixmap: &mut Pixmap) {
    for px in pixmap.data_mut().as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }
}

fn coordinate(value: &Value, last: Option<f64>) -> Result<f64> {
    let (number, relative) = if let Some(delta) = value.get("relative") {
        (delta, true)
    } else if let Some(abs) = value.get("absolute") {
        (abs, false)
    } else {
        (
            value,
            value
                .as_str()
                .is_some_and(|s| s.trim().starts_with(['+', '-'])),
        )
    };
    let mut n = number
        .as_f64()
        .or_else(|| number.as_str()?.trim().parse().ok())
        .context("Invalid ink coordinate")?;
    if relative {
        n += last.context("Relative ink needs a previous point")?;
    }
    ensure!(
        n.is_finite() && n.abs() <= 1_000_000.0,
        "Invalid ink coordinate"
    );
    Ok(n)
}

fn point(value: &Value, previous: Option<Point>) -> Result<Point> {
    let pair = |x: &Value, y: &Value| -> Result<Point> {
        Ok((
            coordinate(x, previous.map(|p| p.0))?,
            coordinate(y, previous.map(|p| p.1))?,
        ))
    };
    match value {
        Value::String(s) => {
            let (x, y) = s.split_once(',').context("Expected x,y")?;
            pair(&Value::from(x), &Value::from(y))
        }
        Value::Array(a) if a.len() == 2 => pair(&a[0], &a[1]),
        Value::Object(_) => pair(&value["x"], &value["y"]),
        _ => bail!("Invalid point"),
    }
}

fn points(values: &Value, mut last: Option<Point>) -> Result<Vec<Point>> {
    let list = values.as_array().context("Missing points")?;
    ensure!(!list.is_empty(), "Ink needs at least one point");
    list.iter()
        .map(|v| {
            let next = point(v, last)?;
            last = Some(next);
            Ok(next)
        })
        .collect()
}

pub(crate) fn rounded_rect_path(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<Path> {
    let r = r.max(0.0).min(w / 2.0).min(h / 2.0);
    let k = 0.552_284_8 * r;
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    pb.close();
    pb.finish()
}

fn arc_path(cx: f64, cy: f64, r: f64, start: f64, end: f64) -> Option<Path> {
    let sweep = end - start;
    if sweep.abs() >= 2.0 * PI - 1e-4 {
        return PathBuilder::from_circle(cx as f32, cy as f32, r as f32);
    }
    let segments = ((sweep.abs() / FRAC_PI_2).ceil() as usize).max(1);
    let step = sweep / segments as f64;
    let alpha = (4.0 / 3.0) * (step / 4.0).tan();
    let mut pb = PathBuilder::new();
    let mut a = start;
    pb.move_to((cx + r * a.cos()) as f32, (cy + r * a.sin()) as f32);
    for _ in 0..segments {
        let next = a + step;
        let (sa, ca) = a.sin_cos();
        let (sn, cn) = next.sin_cos();
        let x1 = cx + r * (ca - alpha * sa);
        let y1 = cy + r * (sa + alpha * ca);
        let x2 = cx + r * (cn + alpha * sn);
        let y2 = cy + r * (sn - alpha * cn);
        let x3 = cx + r * cn;
        let y3 = cy + r * sn;
        pb.cubic_to(
            x1 as f32, y1 as f32, x2 as f32, y2 as f32, x3 as f32, y3 as f32,
        );
        a = next;
    }
    pb.finish()
}

fn polyline(path: &[Point]) -> Result<Path> {
    let mut pb = PathBuilder::new();
    let (x0, y0) = path[0];
    pb.move_to(x0 as f32, y0 as f32);
    if path.len() == 1 {
        // Zero-length segment with round cap draws a dot, matching Cairo's line_to(x0, y0).
        pb.line_to(x0 as f32 + 0.01, y0 as f32);
    } else {
        for &(x, y) in &path[1..] {
            pb.line_to(x as f32, y as f32);
        }
    }
    pb.finish().context("Invalid ink path")
}

fn round_stroke(width: f32) -> Stroke {
    Stroke {
        width,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Default::default()
    }
}

fn empty(surface: &Pixmap) -> bool {
    surface.pixels().iter().all(|p| p.alpha() == 0)
}

const MAX_VECTOR_ITEMS: usize = 32;
const MAX_ITEM_ERASERS: usize = 24;
fn draw_raster(canvas: &mut Pixmap, layer: &Pixmap, transform: Transform) {
    let quality = if transform.is_identity() {
        FilterQuality::Nearest
    } else {
        FilterQuality::Bilinear
    };
    canvas.draw_pixmap(
        0,
        0,
        layer.as_ref(),
        &PixmapPaint {
            quality,
            ..Default::default()
        },
        transform,
        None,
    );
}

#[derive(Clone, Copy, Debug)]
pub enum Tone {
    Info,
    Warning,
    Error,
}

/// Fixed video coordinate space, independent of any output's scale or crop.
#[derive(Clone, Copy)]
struct Canvas {
    text_scale: f64,
    width: i32,
    height: i32,
}

impl Canvas {
    fn surface(self) -> Result<Pixmap> {
        Pixmap::new(self.width as u32, self.height as u32).context("Failed to allocate ink surface")
    }
}

/// Everything discarded by an annotations.clear command.
#[derive(Default)]
struct Drawing {
    base_raster: Option<Pixmap>,
    items: Vec<Layer>,
    shapes: Shapes,
    can_stack: bool,
    positions: HashMap<Tool, Point>,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Tool {
    Pen,
    Pen2,
    Pen3,
    Pen4,
    Pen5,
    Pen6,
    Pen7,
    Text1,
    Eraser,
}

impl Tool {
    fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "pen" => Self::Pen,
            "pen2" => Self::Pen2,
            "pen3" => Self::Pen3,
            "pen4" => Self::Pen4,
            "pen5" => Self::Pen5,
            "pen6" => Self::Pen6,
            "pen7" => Self::Pen7,
            "text1" => Self::Text1,
            "eraser" => Self::Eraser,
            _ => return None,
        })
    }
}

/// The document is owned by its renderer. Paint operations only borrow it.
pub struct Ink {
    canvas: Canvas,
    drawing: Drawing,
    typewriter: bool,
    status: Option<(String, Tone)>,
}

/// The part of the video an overlay surface shows, in video pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct View {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub status: bool,
}

pub fn is_drawing(kind: &str) -> bool {
    let short = kind.rsplit('.').next().unwrap_or_default();
    matches!(
        short,
        "ink"
            | "clear"
            | "box"
            | "rect"
            | "fill"
            | "platter"
            | "line"
            | "circle"
            | "arc"
            | "angle"
            | "polyline"
            | "label"
    ) || Tool::parse(short).is_some()
        || matches!(
            kind,
            "annotation.text" | "annotations.text" | "drawing.text"
        )
}

const DEFAULT_TEXT_SIZE: f64 = 26.;

pub fn is_reply(cmd: &Value) -> bool {
    let Some(kind) = cmd["type"].as_str() else {
        return false;
    };
    let short = kind.rsplit('.').next().unwrap_or_default();
    (short == "ink" && cmd["tool"] == "text1") || (short == "text1" && cmd["points"].is_array())
}

impl Ink {
    pub fn new(width: u32, height: u32) -> Self {
        Self::with_typewriter(width, height, false)
    }

    pub fn with_typewriter(width: u32, height: u32, typewriter: bool) -> Self {
        Self {
            canvas: Canvas {
                text_scale: 1.0,
                width: width as i32,
                height: height as i32,
            },
            typewriter,
            drawing: Drawing::default(),
            status: None,
        }
    }

    pub(crate) fn dimensions(&self) -> (u32, u32) {
        (self.canvas.width as u32, self.canvas.height as u32)
    }

    pub(crate) fn with_text_scale(mut self, percent: u16) -> Self {
        self.canvas.text_scale = f64::from(percent) / 100.0;
        self
    }

    pub fn is_empty(&self) -> bool {
        self.drawing.base_raster.is_none()
            && self.drawing.items.is_empty()
            && self.drawing.shapes.is_empty()
            && self.status.is_none()
    }

    pub(crate) fn typewriter_enabled(&self) -> bool {
        self.typewriter
    }

    pub(crate) fn set_typewriter(&mut self, enabled: bool) {
        if self.typewriter && !enabled {
            for item in &mut self.drawing.items {
                if let Mark::Card(card) = &mut item.mark {
                    card.finish_reveal();
                }
            }
        }
        self.typewriter = enabled;
    }

    pub fn reset(&mut self) {
        self.drawing = Drawing::default();
        self.status = None;
    }

    pub fn set_status(&mut self, text: String, tone: Tone) {
        self.status = (!text.trim().is_empty() && !text.contains('\0'))
            .then(|| (text.chars().take(500).collect(), tone));
    }

    pub fn apply(&mut self, cmd: &Value) -> Result<()> {
        self.apply_inner(cmd, self.typewriter.then(Instant::now))
    }

    #[cfg(test)]
    pub(crate) fn apply_at(&mut self, cmd: &Value, now: Instant) -> Result<()> {
        self.apply_inner(cmd, self.typewriter.then_some(now))
    }

    fn apply_inner(&mut self, cmd: &Value, now: Option<Instant>) -> Result<()> {
        let kind = cmd["type"].as_str().context("Missing drawing type")?;
        ensure!(is_drawing(kind), "Unsupported drawing type");
        let short = kind.rsplit('.').next().unwrap_or_default();
        match short {
            "clear" => {
                self.drawing = Drawing::default();
                Ok(())
            }
            "ink" => {
                let tool = Tool::parse(cmd["tool"].as_str().unwrap_or("pen"))
                    .context("Unsupported ink tool")?;
                self.draw_ink(cmd, tool, now)
            }
            short
                if let Some(tool) = Tool::parse(short)
                    && (tool != Tool::Text1 || cmd["points"].is_array()) =>
            {
                self.draw_ink(cmd, tool, now)
            }
            _ => {
                let shape = Shape::prepare(self.canvas, short, cmd)?;
                self.drawing.shapes.insert(shape);
                self.drawing.can_stack = false;
                Ok(())
            }
        }
    }

    /// Resolve relative text points even when the caller will display the reply
    /// outside the drawing. Later commands can still use the last point.
    pub(crate) fn caption_anchor(&mut self, values: &Value) -> Option<Point> {
        let path = points(values, self.drawing.positions.get(&Tool::Text1).copied()).ok()?;
        self.drawing.positions.insert(Tool::Text1, *path.last()?);
        path.first().copied()
    }

    pub(crate) fn label_diagram(
        &mut self,
        (x, y): Point,
        visible: Rect,
        scale: f32,
        text: &str,
        color: Color,
    ) -> Result<bool> {
        let Some(area) = self
            .drawing
            .label_box(x as f32, y as f32)
            .and_then(|area| area.intersect(&visible))
        else {
            return Ok(false);
        };
        let Some(card) = Card::diagram_label(text, color, area, scale)? else {
            return Ok(false);
        };
        self.drawing.items.push(Layer::new(Mark::Card(card)));
        self.drawing.can_stack = false;
        self.drawing.compact_if_needed(self.canvas)?;
        Ok(true)
    }

    pub(crate) fn label_at(
        &mut self,
        at: Point,
        text: &str,
        size: f64,
        color: Color,
    ) -> Result<()> {
        let label = LabelLayout::new(self.canvas, LabelAnchor::At(at), text, size)?;
        self.drawing.shapes.insert(Shape::label(label, color));
        self.drawing.can_stack = false;
        Ok(())
    }

    fn draw_ink(&mut self, cmd: &Value, tool: Tool, now: Option<Instant>) -> Result<()> {
        let size = cmd["size"].as_f64().unwrap_or(if tool == Tool::Text1 {
            DEFAULT_TEXT_SIZE
        } else {
            5.0
        });
        ensure!(
            size > 0.0 && size <= 2.0 * f64::from(self.canvas.width.max(self.canvas.height)),
            "Invalid ink size"
        );
        let path = points(&cmd["points"], self.drawing.positions.get(&tool).copied())?;
        let color = Color::parse(cmd["color"].as_str().unwrap_or("primary"));
        if tool == Tool::Text1 {
            let text = cmd["text"].as_str().context("Missing ink text")?;
            self.drawing
                .add_card(self.canvas, path[0], size, color, text, now)?;
        } else if tool == Tool::Eraser {
            self.drawing.erase(self.canvas, &path, size as f32)?;
        } else {
            self.drawing
                .items
                .push(Layer::pen(polyline(&path)?, size as f32, color));
        }
        self.drawing.can_stack = tool == Tool::Text1;
        self.drawing.compact_if_needed(self.canvas)?;
        self.drawing.positions.insert(tool, *path.last().unwrap());
        Ok(())
    }

    pub fn paint(&self, pixmap: &mut Pixmap) -> Result<()> {
        self.paint_view(pixmap, None)
    }

    /// Paint a region in video pixels to fill the destination.
    pub fn paint_view(&self, pixmap: &mut Pixmap, view: Option<View>) -> Result<()> {
        self.paint_with_time(pixmap, view, None, &mut PaintScratch::default())
    }

    pub(crate) fn paint_at(
        &self,
        pixmap: &mut Pixmap,
        view: Option<View>,
        now: Instant,
        scratch: &mut PaintScratch,
    ) -> Result<Option<Instant>> {
        self.paint_with_time(pixmap, view, self.typewriter.then_some(now), scratch)?;
        Ok(self.reveal_end(now))
    }

    pub(crate) fn reveal_end(&self, now: Instant) -> Option<Instant> {
        if !self.typewriter {
            return None;
        }
        self.drawing
            .items
            .iter()
            .filter_map(|item| match &item.mark {
                Mark::Card(card) => card.reveal_end(now),
                Mark::Pen(_) => None,
            })
            .max()
    }

    fn paint_with_time(
        &self,
        pixmap: &mut Pixmap,
        view: Option<View>,
        now: Option<Instant>,
        scratch: &mut PaintScratch,
    ) -> Result<()> {
        let (width, height) = (pixmap.width() as i32, pixmap.height() as i32);
        let view = view.unwrap_or(View {
            x: 0.0,
            y: 0.0,
            width: self.canvas.width.max(1) as f32,
            height: self.canvas.height.max(1) as f32,
            status: true,
        });
        let sx = width.max(1) as f32 / view.width.max(f32::EPSILON);
        let sy = height.max(1) as f32 / view.height.max(f32::EPSILON);
        let scale = Transform::from_scale(sx, sy).pre_translate(-view.x, -view.y);
        self.drawing.shapes.paint(pixmap, scale)?;
        if let Some(raster) = &self.drawing.base_raster {
            draw_raster(pixmap, raster, scale);
        }
        for item in &self.drawing.items {
            item.paint(pixmap, scale, self.canvas, now, scratch)?;
        }
        if view.status {
            self.paint_status(pixmap, 0, 0, width)?;
        }
        Ok(())
    }

    pub(crate) fn paint_with_status(
        &self,
        pixmap: &mut Pixmap,
        (x, y, w): (i32, i32, i32),
    ) -> Result<()> {
        self.paint_view(
            pixmap,
            Some(View {
                x: 0.,
                y: 0.,
                width: self.canvas.width as f32,
                height: self.canvas.height as f32,
                status: false,
            }),
        )?;
        self.paint_status(pixmap, x, y, w)
    }

    fn paint_status(&self, pixmap: &mut Pixmap, left: i32, top: i32, width: i32) -> Result<()> {
        if let Some((text, tone)) = self.status.as_ref() {
            let block = TextBlock::new(text, 20.0, width - 64)?;
            let w = (block.width + 44) as f32;
            let h = (block.height + 24) as f32;
            let x = left as f32 + (width as f32 - w) / 2.0;
            let y = top as f32 + 22.0;
            if let Some(pill) = rounded_rect_path(x, y, w, h, (h / 2.0).min(24.0)) {
                let fill = Color(0.08, 0.11, 0.16, 0.90).paint();
                pixmap.fill_path(&pill, &fill, FillRule::Winding, Transform::identity(), None);
                let border = match tone {
                    Tone::Warning => "orange",
                    Tone::Error => "red",
                    Tone::Info => "cyan",
                };
                let stroke_paint = Color::parse(border).paint();
                let stroke = Stroke {
                    width: 2.5,
                    ..Default::default()
                };
                pixmap.stroke_path(&pill, &stroke_paint, &stroke, Transform::identity(), None);
            }
            block.draw(
                pixmap,
                (x + 22.0).round() as i32,
                (y + 12.0).round() as i32,
                Color(0.96, 0.98, 1.0, 1.0),
            )?;
        }
        Ok(())
    }
}

fn shadow_depth(size: f32) -> f32 {
    (size * 0.15).round().max(1.0)
}

fn draw_background(
    pixmap: &mut Pixmap,
    transform: Transform,
    width: f32,
    height: f32,
    radius: f32,
    shadow: f32,
    fill: Color,
) {
    if let Some(bg) = rounded_rect_path(0.0, 0.0, width, height, radius) {
        for (offset, opacity) in [(1.0, 0.03), (0.75, 0.04), (0.5, 0.05), (0.25, 0.06)] {
            pixmap.fill_path(
                &bg,
                &Color(0.0, 0.0, 0.0, opacity).paint(),
                FillRule::Winding,
                transform.pre_translate(0.0, shadow * offset),
                None,
            );
        }
        pixmap.fill_path(&bg, &fill.paint(), FillRule::Winding, transform, None);
        // Keep the border inside the same rounded outline even at fractional scales.
        if let Some(inner) = rounded_rect_path(1., 1., width - 2., height - 2., radius - 1.) {
            let mut ring = PathBuilder::new();
            ring.push_path(&bg);
            ring.push_path(&inner);
            let shade = if fill.0 > 0.5 { 0. } else { 1. };
            if let Some(edge) = ring.finish() {
                pixmap.fill_path(
                    &edge,
                    &Color(shade, shade, shade, 0.22).paint(),
                    FillRule::EvenOdd,
                    transform,
                    None,
                );
            }
        }
    }
}

#[cfg(test)]
mod tests;
