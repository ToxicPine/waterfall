//! Retained marks own only geometry and edit history. Temporary surfaces
//! belong to the paint or hit-test operation, never to a mark.
use super::{
    Canvas, Color, Drawing, MAX_ITEM_ERASERS, MAX_VECTOR_ITEMS, Point, card::Card, draw_raster,
    empty, polyline, round_stroke,
};
use anyhow::{Context as _, Result};
use std::{sync::Arc, time::Instant};
use tiny_skia::{BlendMode, Color as SkiaColor, Paint, Path, Pixmap, PixmapPaint, Rect, Transform};

const MAX_SCRATCH_PIXELS: u64 = 4_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EraseOutcome {
    Missed,
    Partial,
    Cleared,
}

#[derive(Clone)]
struct Eraser {
    path: Arc<Path>,
    width: f32,
}

impl Eraser {
    fn apply(&self, surface: &mut Pixmap, transform: Transform, anti_alias: bool) {
        let paint = Paint {
            blend_mode: BlendMode::Clear,
            anti_alias,
            ..Paint::default()
        };
        surface.stroke_path(
            &self.path,
            &paint,
            &round_stroke(self.width),
            transform,
            None,
        );
    }

    fn erase_region(&self, surface: &mut Pixmap, offset: Transform, anti_alias: bool) -> bool {
        // Clear can only reduce alpha. Compare the affected rows without copying the surface.
        let radius = self.width / 2.0 + 1.0;
        let canvas =
            Rect::from_xywh(0.0, 0.0, surface.width() as f32, surface.height() as f32).unwrap();
        let Some(area) = self
            .path
            .bounds()
            .outset(radius, radius)
            .and_then(|bounds| bounds.transform(offset))
            .and_then(|bounds| bounds.intersect(&canvas))
            .and_then(|bounds| bounds.round_out())
        else {
            return false;
        };
        let alpha = |image: &Pixmap| {
            let stride = image.width() as usize;
            image.pixels()[area.top() as usize * stride..area.bottom() as usize * stride]
                .chunks_exact(stride)
                .flat_map(|row| &row[area.left() as usize..area.right() as usize])
                .map(|p| u64::from(p.alpha()))
                .sum::<u64>()
        };
        let before = alpha(surface);
        self.apply(surface, offset, anti_alias);
        before != alpha(surface)
    }
}

pub(super) struct PenStroke {
    path: Path,
    bounds: Rect,
    width: f32,
    color: Color,
}

impl PenStroke {
    fn new(path: Path, width: f32, color: Color) -> Self {
        let raw = path.bounds();
        let pad = width / 2.0 + 1.0;
        let left = (raw.left() - pad).floor();
        let top = (raw.top() - pad).floor();
        let right = (raw.right() + pad).ceil().max(left + 1.0);
        let bottom = (raw.bottom() + pad).ceil().max(top + 1.0);
        let bounds = Rect::from_ltrb(left, top, right, bottom).expect("non-empty stroke bounds");
        Self {
            path,
            bounds,
            width,
            color,
        }
    }

    fn paint(&self, target: &mut Pixmap, transform: Transform) {
        target.stroke_path(
            &self.path,
            &self.color.paint(),
            &round_stroke(self.width),
            transform,
            None,
        );
    }
}

pub(super) enum Mark {
    Pen(PenStroke),
    Card(Card),
}

pub(super) struct Layer {
    pub(super) mark: Mark,
    erasers: Vec<Eraser>,
}

/// A cleared intermediate surface. Scratch is borrowed until compositing
/// completes, so it cannot accidentally become part of the document.
#[derive(Default)]
pub(crate) struct PaintScratch(Option<Pixmap>);

impl PaintScratch {
    fn clear(&mut self, bounds: tiny_skia::IntRect) -> Result<&mut Pixmap> {
        let (w, h) = (bounds.width(), bounds.height());
        if let Some(buffer) = &mut self.0
            && buffer.width() == w
            && buffer.height() == h
        {
            buffer.fill(SkiaColor::TRANSPARENT);
        } else {
            self.0 = Pixmap::new(w, h);
        }
        self.0.as_mut().context("Allocating ink layer")
    }
}

fn offset(bounds: tiny_skia::IntRect) -> Transform {
    Transform::from_translate(-bounds.left() as f32, -bounds.top() as f32)
}

impl Layer {
    pub(super) fn new(mark: Mark) -> Self {
        Self {
            mark,
            erasers: Vec::new(),
        }
    }

    pub(super) fn pen(path: Path, width: f32, color: Color) -> Self {
        Self::new(Mark::Pen(PenStroke::new(path, width, color)))
    }

    pub(super) fn stackable_card(&mut self) -> Option<&mut Card> {
        match &mut self.mark {
            Mark::Card(card) if self.erasers.is_empty() && card.is_reply() => Some(card),
            _ => None,
        }
    }

    pub(super) fn eraser_count(&self) -> usize {
        self.erasers.len()
    }

    fn bounds(&self) -> Rect {
        match &self.mark {
            Mark::Pen(stroke) => stroke.bounds,
            Mark::Card(card) => card.bounds(),
        }
    }

    fn draw(&self, target: &mut Pixmap, transform: Transform, now: Option<Instant>) -> Result<()> {
        match &self.mark {
            Mark::Pen(stroke) => stroke.paint(target, transform),
            Mark::Card(card) => card.paint(target, transform, now)?,
        }
        for eraser in &self.erasers {
            eraser.apply(target, transform, true);
        }
        Ok(())
    }

    pub(super) fn paint(
        &self,
        target: &mut Pixmap,
        transform: Transform,
        canvas: Canvas,
        now: Option<Instant>,
        scratch: &mut PaintScratch,
    ) -> Result<()> {
        let isolated =
            !self.erasers.is_empty() || matches!(&self.mark,Mark::Card(card) if card.needs_layer());
        if !isolated {
            return self.draw(target, transform, now);
        }
        let output = Rect::from_xywh(0., 0., target.width() as f32, target.height() as f32)
            .context("Invalid output size")?;
        let Some(bounds) = self
            .bounds()
            .transform(transform)
            .and_then(|b| b.intersect(&output))
            .and_then(|b| b.round_out())
        else {
            return Ok(());
        };
        // A scaled stroke can span a huge desktop. Rasterize those strokes
        // in video pixels first, preserving native glyph resolution for cards.
        if matches!(self.mark, Mark::Pen(_))
            && u64::from(bounds.width()) * u64::from(bounds.height()) > MAX_SCRATCH_PIXELS
        {
            let Some(video) = self.video_bounds(canvas) else {
                return Ok(());
            };
            let layer = scratch.clear(video)?;
            self.draw(layer, offset(video), now)?;
            draw_raster(
                target,
                layer,
                transform.pre_translate(video.left() as f32, video.top() as f32),
            );
        } else {
            let layer = scratch.clear(bounds)?;
            self.draw(
                layer,
                transform.post_translate(-bounds.left() as f32, -bounds.top() as f32),
                now,
            )?;
            target.draw_pixmap(
                bounds.left(),
                bounds.top(),
                layer.as_ref(),
                &PixmapPaint::default(),
                Transform::identity(),
                None,
            );
        }
        Ok(())
    }

    fn video_bounds(&self, canvas: Canvas) -> Option<tiny_skia::IntRect> {
        let video = Rect::from_xywh(0., 0., canvas.width as f32, canvas.height as f32)?;
        self.bounds().intersect(&video)?.round_out()
    }

    // Card backgrounds cover their glyphs, so hit testing needs no text layout.
    fn coverage(&self, mask: &mut Pixmap, local: Transform) {
        match &self.mark {
            Mark::Pen(stroke) => stroke.paint(mask, local),
            Mark::Card(card) => card.paint_background_only(mask, local),
        }
        for eraser in &self.erasers {
            eraser.apply(mask, local, matches!(self.mark, Mark::Pen(_)));
        }
    }

    fn hit_test(
        &self,
        canvas: Canvas,
        points: &[Point],
        eraser: &Eraser,
        scratch: &mut PaintScratch,
    ) -> Result<EraseOutcome> {
        let radius = eraser.width / 2. + 1.;
        let target = self
            .bounds()
            .outset(radius, radius)
            .context("Invalid eraser bounds")?;
        if !intersects(points, target) {
            return Ok(EraseOutcome::Missed);
        }
        let Some(bounds) = self.video_bounds(canvas) else {
            return Ok(EraseOutcome::Missed);
        };
        let local = offset(bounds);
        let check = scratch.clear(bounds)?;
        self.coverage(check, local);
        if !eraser.erase_region(check, local, matches!(self.mark, Mark::Pen(_))) {
            Ok(EraseOutcome::Missed)
        } else if empty(check) {
            Ok(EraseOutcome::Cleared)
        } else {
            Ok(EraseOutcome::Partial)
        }
    }
}

impl Drawing {
    pub(super) fn erase(&mut self, canvas: Canvas, path: &[Point], width: f32) -> Result<()> {
        let eraser = Eraser {
            path: Arc::new(polyline(path)?),
            width,
        };
        // All fallible hit tests finish before any mark or raster changes.
        let mut scratch = PaintScratch::default();
        let results = self
            .items
            .iter()
            .map(|item| item.hit_test(canvas, path, &eraser, &mut scratch))
            .collect::<Result<Vec<_>>>()?;
        if let Some(raster) = &mut self.base_raster {
            eraser.apply(raster, Transform::identity(), true);
            if empty(raster) {
                self.base_raster = None;
            }
        }
        for (index, result) in results.into_iter().enumerate().rev() {
            let layer = &mut self.items[index];
            match result {
                EraseOutcome::Missed => (),
                EraseOutcome::Partial => layer.erasers.push(eraser.clone()),
                EraseOutcome::Cleared => {
                    self.items.remove(index);
                }
            }
        }
        Ok(())
    }

    // The ink protocol draws boxes as closed pen paths. Only infer a label
    // inside an intact rectangle, never from the bounds of an arrow, line, or
    // retraced open corner. For nested boxes, prefer the innermost containing
    // box (breaking ties by most recently drawn).

    pub(super) fn label_box(&self, x: f32, y: f32) -> Option<Rect> {
        let mut best: Option<(f32, Rect)> = None;
        for item in self.items.iter().rev() {
            let Mark::Pen(stroke) = &item.mark else {
                continue;
            };
            let rect = stroke.path.bounds();
            let points = stroke.path.points();
            if !item.erasers.is_empty()
                || x <= rect.left()
                || x >= rect.right()
                || y <= rect.top()
                || y >= rect.bottom()
                || points.len() < 5
                || points.first() != points.last()
                || !points.windows(2).all(|pair| {
                    let (a, b) = (pair[0], pair[1]);
                    (a.x == b.x && (a.x == rect.left() || a.x == rect.right()))
                        || (a.y == b.y && (a.y == rect.top() || a.y == rect.bottom()))
                })
            {
                continue;
            }
            // A closed boundary path encloses |W| * width * height area.
            // Requiring |2 * signed_area| >= width * height guarantees winding
            // number |W| >= 1, rejecting retraced L/C shapes with missing sides.
            let (ox, oy) = (f64::from(rect.left()), f64::from(rect.top()));
            let twice_area: f64 = points
                .windows(2)
                .map(|pair| {
                    let (ax, ay) = (f64::from(pair[0].x) - ox, f64::from(pair[0].y) - oy);
                    let (bx, by) = (f64::from(pair[1].x) - ox, f64::from(pair[1].y) - oy);
                    ax * by - bx * ay
                })
                .sum();
            let box_area = f64::from(rect.width()) * f64::from(rect.height());
            if twice_area.abs() < box_area {
                continue;
            }
            let inset = stroke.width / 2. + 1.;
            let Some(inner) = rect.inset(inset, inset) else {
                continue;
            };
            let area = rect.width() * rect.height();
            if best.is_none_or(|(best_area, _)| area < best_area) {
                best = Some((area, inner));
            }
        }
        best.map(|(_, rect)| rect)
    }

    pub(super) fn compact_if_needed(&mut self, canvas: Canvas) -> Result<()> {
        let mut compact_end = if self.items.len() > MAX_VECTOR_ITEMS {
            self.items.len() - MAX_VECTOR_ITEMS / 2
        } else {
            0
        };
        if let Some(last_heavy) = self
            .items
            .iter()
            .rposition(|item| item.eraser_count() > MAX_ITEM_ERASERS)
        {
            compact_end = compact_end.max(last_heavy + 1);
        }
        if self.can_stack && compact_end >= self.items.len() && !self.items.is_empty() {
            compact_end = self.items.len() - 1;
        }
        if compact_end == 0 {
            return Ok(());
        }

        if self.base_raster.is_none() {
            self.base_raster = Some(canvas.surface()?);
        }
        let raster = self.base_raster.as_mut().context("Missing ink raster")?;
        let mut scratch = PaintScratch::default();
        for _ in 0..compact_end {
            self.items[0].paint(raster, Transform::identity(), canvas, None, &mut scratch)?;
            self.items.remove(0);
        }
        if empty(raster) {
            self.base_raster = None;
        }
        Ok(())
    }
}
fn intersects(points: &[Point], rect: Rect) -> bool {
    let segment = |(x, y): Point, (u, v): Point| {
        let (mut enter, mut exit) = (0.0_f64, 1.0_f64);
        for (start, delta, low, high) in [
            (x, u - x, rect.left(), rect.right()),
            (y, v - y, rect.top(), rect.bottom()),
        ] {
            let (lo, hi) = (f64::from(low) - start, f64::from(high) - start);
            if delta == 0.0 {
                if lo > 0.0 || hi < 0.0 {
                    return false;
                }
            } else {
                let (a, b) = (lo / delta, hi / delta);
                enter = enter.max(a.min(b));
                exit = exit.min(a.max(b));
            }
        }
        enter <= exit
    };
    match points {
        [point] => segment(*point, *point),
        _ => points.windows(2).any(|p| segment(p[0], p[1])),
    }
}
