//! Shared font resources, shaping and rasterization. Retained lines contain
//! glyphs in video coordinates. Output scaling and reveal progress are per paint.
use super::{Color, draw_raster};
use anyhow::{Context as _, Result, ensure};
use cosmic_text::{
    Attrs, Buffer, Family, FontSystem, LayoutGlyph, Metrics, PhysicalGlyph, Shaping, SwashCache,
    Weight, Wrap,
};
use std::sync::{Mutex, OnceLock};
use tiny_skia::{Pixmap, Transform};

// Glyph IDs refer to this font database. Only the shared lookup and
// rasterization caches require exclusive access during a paint.
struct TextEngine {
    font_system: FontSystem,
    swash_cache: SwashCache,
}

fn text_engine() -> Result<std::sync::MutexGuard<'static, TextEngine>> {
    static ENGINE: OnceLock<Mutex<TextEngine>> = OnceLock::new();
    ENGINE
        .get_or_init(|| {
            let mut font_system = FontSystem::new();
            // A minimal Linux install may lack fontdb's default generic sans family.
            for name in ["Adwaita Sans", "Cantarell", "Noto Sans", "DejaVu Sans"] {
                if font_system
                    .db()
                    .faces()
                    .any(|face| face.families.iter().any(|(family, _)| family == name))
                {
                    font_system.db_mut().set_sans_serif_family(name);
                    break;
                }
            }
            Mutex::new(TextEngine {
                font_system,
                swash_cache: SwashCache::new(),
            })
        })
        .lock()
        .map_err(|_| anyhow::anyhow!("Text engine lock poisoned"))
}

impl TextEngine {
    fn draw_glyph(
        &mut self,
        target: &mut Pixmap,
        glyph: &PhysicalGlyph,
        origin: (i32, i32),
        color: cosmic_text::Color,
    ) {
        self.swash_cache
            .with_pixels(&mut self.font_system, glyph.cache_key, color, |x, y, c| {
                let (r, g, b, a) = c.as_rgba_tuple();
                blend_pixel(
                    target,
                    origin.0 + x + glyph.x,
                    origin.1 + y + glyph.y,
                    r,
                    g,
                    b,
                    a,
                );
            });
    }
}

fn blend_pixel(pixmap: &mut Pixmap, x: i32, y: i32, r: u8, g: u8, b: u8, a: u8) {
    if a == 0 || x < 0 || y < 0 {
        return;
    }
    let (ux, uy) = (x as u32, y as u32);
    if ux >= pixmap.width() || uy >= pixmap.height() {
        return;
    }
    let idx = ((uy * pixmap.width() + ux) * 4) as usize;
    let dst = &mut pixmap.data_mut()[idx..idx + 4];
    let sa = u32::from(a);
    let inv = 255 - sa;
    let sr = (u32::from(r) * sa + 127) / 255;
    let sg = (u32::from(g) * sa + 127) / 255;
    let sb = (u32::from(b) * sa + 127) / 255;
    dst[0] = (sr + (u32::from(dst[0]) * inv + 127) / 255).min(255) as u8;
    dst[1] = (sg + (u32::from(dst[1]) * inv + 127) / 255).min(255) as u8;
    dst[2] = (sb + (u32::from(dst[2]) * inv + 127) / 255).min(255) as u8;
    dst[3] = (sa + (u32::from(dst[3]) * inv + 127) / 255).min(255) as u8;
}

pub(crate) struct TextBlock {
    glyphs: Box<[PhysicalGlyph]>,
    lines: usize,
    pub(crate) width: i32,
    pub(crate) height: i32,
}

impl TextBlock {
    pub(crate) fn new(text: &str, size: f64, max_width: i32) -> Result<Self> {
        Self::styled(text, size, max_width, Weight::BOLD, 1.25)
    }

    pub(crate) fn line_count(&self) -> usize {
        self.lines
    }

    pub(crate) fn with_weight(
        text: &str,
        size: f64,
        max_width: i32,
        weight: Weight,
    ) -> Result<Self> {
        Self::styled(text, size, max_width, weight, 1.25)
    }

    pub(super) fn styled(
        text: &str,
        size: f64,
        max_width: i32,
        weight: Weight,
        spacing: f64,
    ) -> Result<Self> {
        let buffer = layout(text, size, max_width, weight, spacing)?;
        let mut glyphs = Vec::new();
        let mut lines = 0;
        let mut max_w = 0.0f32;
        let mut total_h = 0.0f32;
        for run in buffer.layout_runs() {
            lines += 1;
            glyphs.extend(
                run.glyphs
                    .iter()
                    .map(|glyph| glyph.physical((0., run.line_y), 1.)),
            );
            max_w = max_w.max(run.line_w);
            total_h = total_h.max(run.line_top + run.line_height);
        }
        Ok(Self {
            glyphs: glyphs.into_boxed_slice(),
            lines,
            width: max_w.ceil().max(1.0) as i32,
            height: total_h.ceil().max(1.0) as i32,
        })
    }

    pub(crate) fn draw(&self, pixmap: &mut Pixmap, ox: i32, oy: i32, color: Color) -> Result<()> {
        let mut engine = text_engine()?;
        let color = color.to_text_color();
        for glyph in &self.glyphs {
            engine.draw_glyph(pixmap, glyph, (ox, oy), color);
        }
        Ok(())
    }
}

// The mutable cosmic-text buffer lives only through shaping. Fixed-size
// captions keep physical glyphs, scalable cards keep logical glyphs.
fn layout(text: &str, size: f64, max_width: i32, weight: Weight, spacing: f64) -> Result<Buffer> {
    ensure!(
        !text.contains('\0') && text.len() <= 64 * 1024,
        "Invalid display text"
    );
    let font_size = (size as f32).max(1.0);
    let line_height = ((size * spacing).ceil() as f32).max(font_size + 1.0);
    let mut engine = text_engine()?;
    let mut buffer = Buffer::new(
        &mut engine.font_system,
        Metrics::new(font_size, line_height),
    );
    let mut borrowed = buffer.borrow_with(&mut engine.font_system);
    borrowed.set_wrap(Wrap::WordOrGlyph);
    borrowed.set_size(Some(max_width.max(1) as f32), None);
    let attrs = Attrs::new().family(Family::SansSerif).weight(weight);
    borrowed.set_text(text, &attrs, Shaping::Advanced, None);
    borrowed.shape_until_scroll(false);

    Ok(buffer)
}

pub(super) struct ShapedLine {
    glyphs: Box<[LayoutGlyph]>,
    pub(super) chunk_ends: Box<[usize]>,
    baseline: f32,
}

// In scripts without spaces, prefer a clause or a wrapped line over an
// arbitrary cut between ideographs. The line breaker also handles NBSP,
// numeric punctuation, opening quotes and other context-sensitive cases.
fn phrase_boundary(c: char) -> bool {
    use unicode_linebreak::{BreakClass, break_property};
    c.is_whitespace()
        || matches!(
            break_property(c as u32),
            BreakClass::ClosePunctuation
                | BreakClass::CloseParenthesis
                | BreakClass::Exclamation
                | BreakClass::InfixSeparator
                | BreakClass::ZeroWidthSpace
        )
}

fn chunk_ends(text: &str, glyphs: &[LayoutGlyph]) -> Vec<usize> {
    use unicode_segmentation::{GraphemeCursor, UnicodeSegmentation};

    let Some(start) = glyphs.iter().map(|g| g.start).min() else {
        return Vec::new();
    };
    let end = glyphs.iter().map(|g| g.end).max().unwrap();
    // Layout runs may be in visual order. Sweep the glyph spans in reading
    // order to reject breaks inside a ligature or a combining sequence.
    let mut spans: Vec<_> = glyphs.iter().map(|g| (g.start, g.end)).collect();
    spans.sort_unstable();
    let mut spans = spans.into_iter().peekable();
    let mut covered = start;
    let mut chunk = start;
    let mut ends = Vec::new();
    for (offset, _) in unicode_linebreak::linebreaks(&text[start..end]) {
        let at = start + offset;
        if at == end {
            break;
        }
        if !text[..at].ends_with(phrase_boundary) {
            continue;
        }
        while let Some((_, right)) = spans.next_if(|&(left, _)| left < at) {
            covered = covered.max(right);
        }
        if covered > at
            || !GraphemeCursor::new(at, text.len(), true)
                .is_boundary(text, 0)
                .unwrap_or(false)
        {
            continue;
        }
        // Carry short words such as "in" or "the" into the next group.
        if text[chunk..at].trim().graphemes(true).nth(3).is_none() {
            continue;
        }
        ends.push(at);
        chunk = at;
    }
    let tail = text[chunk..end].trim();
    if let Some(last) = ends.last_mut()
        && tail.graphemes(true).nth(1).is_none()
    {
        *last = end;
    } else if !tail.is_empty() {
        ends.push(end);
    }
    ends
}

pub(super) struct ShapedText {
    pub(super) lines: Vec<ShapedLine>,
    pub(super) width: f32,
    pub(super) line_height: f32,
}

pub(super) fn shape_lines(
    text: &str,
    size: f64,
    max_width: i32,
    animate: bool,
) -> Result<ShapedText> {
    let spacing = 1.36;
    let buffer = layout(text, size, max_width, Weight::MEDIUM, spacing)?;
    let font_size = (size as f32).max(1.0);
    let line_height = ((size * spacing).ceil() as f32).max(font_size + 1.0);
    let mut lines = Vec::new();
    let mut max_w = 0.0_f32;
    for run in buffer.layout_runs() {
        let mut glyphs = run.glyphs.to_vec();
        // Right-aligned (e.g. RTL) runs are positioned relative to the wrap limit.
        let left = glyphs
            .iter()
            .map(|g| g.x)
            .reduce(f32::min)
            .unwrap_or_default();
        for glyph in &mut glyphs {
            glyph.x -= left;
        }
        let line_w = if glyphs.is_empty() {
            run.line_w
        } else {
            glyphs.iter().map(|g| g.x + g.w).fold(0.0_f32, f32::max)
        };
        max_w = max_w.max(line_w.ceil());
        let chunk_ends = if animate {
            chunk_ends(run.text, &glyphs)
        } else {
            Vec::new()
        };
        lines.push(ShapedLine {
            glyphs: glyphs.into_boxed_slice(),
            chunk_ends: chunk_ends.into_boxed_slice(),
            baseline: run.line_y - run.line_top,
        });
    }
    ensure!(!lines.is_empty(), "Empty ink text");
    Ok(ShapedText {
        lines,
        width: max_w.max(1.0),
        line_height,
    })
}

pub(super) struct TextLayout<'a> {
    pub(super) lines: &'a [ShapedLine],
    pub(super) reveal: Option<super::reveal::Cut>,
    pub(super) pad_x: f32,
    pub(super) pad_y: f32,
    pub(super) line_height: f32,
    pub(super) box_w: f32,
    pub(super) box_h: f32,
    pub(super) color: Color,
}

fn rasterize_shaped_lines(
    pixmap: &mut Pixmap,
    layout: &TextLayout<'_>,
    scale: f32,
    origin: (i32, i32),
    subpixel: (f32, f32),
) -> Result<()> {
    let mut engine = text_engine()?;
    let text_color = layout.color.to_text_color();
    let (ox, oy) = origin;
    let (dx, dy) = subpixel;
    for (index, line) in layout.lines.iter().enumerate() {
        if layout.reveal.is_some_and(|cut| index > cut.line) {
            break;
        }
        let y = layout.pad_y + index as f32 * layout.line_height + line.baseline;
        for glyph in &line.glyphs {
            if let Some(cut) = layout.reveal
                && index == cut.line
                && glyph.start >= cut.end
            {
                continue;
            }
            let physical = glyph.physical((layout.pad_x * scale + dx, y * scale + dy), scale);
            engine.draw_glyph(pixmap, &physical, (ox, oy), text_color);
        }
    }
    Ok(())
}

pub(super) fn draw_shaped_lines(
    pixmap: &mut Pixmap,
    placed: Transform,
    layout: &TextLayout<'_>,
) -> Result<()> {
    // Swash takes one uniform scale; blend directly when sx == sy to avoid an intermediate buffer.
    if (placed.sx - placed.sy).abs() <= 1e-4 {
        let scale = placed.sx;
        let ox = placed.tx.floor();
        let oy = placed.ty.floor();
        rasterize_shaped_lines(
            pixmap,
            layout,
            scale,
            (ox as i32, oy as i32),
            (placed.tx - ox, placed.ty - oy),
        )?;
    } else {
        let scale = placed.sx.min(placed.sy).max(1e-3);
        let w = (layout.box_w * scale).ceil().max(1.0) as u32;
        let h = (layout.box_h * scale).ceil().max(1.0) as u32;
        let mut layer = Pixmap::new(w, h).context("Failed to allocate text layer")?;
        rasterize_shaped_lines(&mut layer, layout, scale, (0, 0), (0.0, 0.0))?;
        let stretch = Transform::from_translate(placed.tx, placed.ty)
            .pre_scale(placed.sx / scale, placed.sy / scale);
        draw_raster(pixmap, &layer, stretch);
    }
    Ok(())
}
