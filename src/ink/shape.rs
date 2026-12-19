//! Prepare legacy annotations once. Repainting never reads the wire command
//! or shapes text, even when the same scene is shown on several outputs.
use super::{
    Canvas, Color, Point, arc_path, coordinate,
    label::{LabelAnchor, LabelLayout},
    point, points, polyline, round_stroke,
};
use anyhow::{Context as _, Result, bail, ensure};
use serde_json::Value;
use std::f64::consts::PI;
use tiny_skia::{FillRule, Path, PathBuilder, Pixmap, Rect, Transform};

const MAX_SHAPES: usize = 200;

#[derive(Default)]
pub(super) struct Shapes(Vec<Shape>);

impl Shapes {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn insert(&mut self, shape: Shape) {
        if let Some(id) = &shape.id {
            self.0.retain(|existing| existing.id.as_ref() != Some(id));
        }
        if self.0.len() == MAX_SHAPES {
            self.0.remove(0);
        }
        self.0.push(shape);
    }

    pub fn paint(&self, target: &mut Pixmap, transform: Transform) -> Result<()> {
        for shape in &self.0 {
            shape.paint(target, transform)?;
        }
        Ok(())
    }
}

pub(super) struct Shape {
    // Opaque replacement key. Only equality is significant here.
    id: Option<Value>,
    color: Color,
    outline: Option<Outline>,
    label: Option<LabelLayout>,
}

struct Outline {
    path: Path,
    width: f32,
    fill: Option<Color>,
}

impl Shape {
    pub fn label(layout: LabelLayout, color: Color) -> Self {
        Self {
            id: None,
            color,
            outline: None,
            label: Some(layout),
        }
    }

    pub fn prepare(canvas: Canvas, short: &str, cmd: &Value) -> Result<Self> {
        let style = &cmd["style"];
        let color = Color::parse(
            [
                &style["color"],
                &style["stroke"],
                &style["fill"],
                &cmd["color"],
                &cmd["stroke"],
                &cmd["fill"],
                &cmd["tint"],
            ]
            .into_iter()
            .find_map(Value::as_str)
            .unwrap_or("cyan"),
        );
        let line = style["width"]
            .as_f64()
            .or_else(|| cmd["stroke_width"].as_f64())
            .or_else(|| {
                cmd["height"]
                    .is_null()
                    .then(|| cmd["width"].as_f64())
                    .flatten()
            })
            .unwrap_or(4.0)
            .clamp(2.0, 512.0) as f32;
        let label = ["label", "title", "text", "label_text"]
            .iter()
            .find_map(|k| cmd[*k].as_str());

        let mut shape = Self {
            id: cmd.get("drawing_id").filter(|v| !v.is_null()).cloned(),
            color,
            outline: None,
            label: None,
        };
        let outline = |path| Outline {
            path,
            width: line,
            fill: None,
        };
        match short {
            "box" | "rect" | "fill" | "platter" => {
                let (x, y, w, h) = rectangle(cmd)?;
                if let Some(rect) = Rect::from_xywh(
                    x.min(x + w) as f32,
                    y.min(y + h) as f32,
                    w.abs() as f32,
                    h.abs() as f32,
                ) {
                    let fill = match short {
                        "fill" => Some(Color(color.0, color.1, color.2, 0.25)),
                        "platter" => Some(Color(color.0, color.1, color.2, 0.72)),
                        _ => None,
                    };
                    shape.outline = Some(Outline {
                        fill,
                        ..outline(PathBuilder::from_rect(rect))
                    });
                    if let Some(text) = label {
                        let anchor = LabelAnchor::Box {
                            rect,
                            half_stroke: line / 2.,
                        };
                        shape.label = Some(LabelLayout::new(canvas, anchor, text, 20.)?);
                    }
                }
            }
            "circle" | "arc" => {
                let (x, y) = point(cmd.get("center").unwrap_or(cmd), None)?;
                let r = cmd["radius"].as_f64().unwrap_or(30.0);
                ensure!(r > 0.0 && r <= 1_000_000.0, "Invalid radius");
                let (start, end) = if short == "circle" {
                    (0.0, 2.0 * PI)
                } else {
                    (
                        cmd["start_degrees"].as_f64().unwrap_or(0.0).to_radians(),
                        cmd["end_degrees"].as_f64().unwrap_or(180.0).to_radians(),
                    )
                };
                ensure!(
                    start.abs() <= 4.0 * PI && end.abs() <= 4.0 * PI,
                    "Invalid arc angles"
                );
                shape.outline = arc_path(x, y, r, start, end).map(outline);
            }
            "line" => {
                let endpoint = |name: &str, x: &str, y: &str| -> Result<Point> {
                    if let Some(p) = cmd.get(name) {
                        point(p, None)
                    } else {
                        Ok((coordinate(&cmd[x], None)?, coordinate(&cmd[y], None)?))
                    }
                };
                let path = polyline(&[endpoint("from", "x1", "y1")?, endpoint("to", "x2", "y2")?])?;
                shape.outline = Some(outline(path));
            }
            "polyline" | "angle" => {
                let vertices = points(cmd.get("points").unwrap_or(&cmd["ink"]["points"]), None)?;
                shape.outline = Some(outline(polyline(&vertices)?));
            }
            "label" | "text" | "text1" => {
                let at = cmd.get("at").or_else(|| cmd.get("origin")).unwrap_or(cmd);
                let anchor = LabelAnchor::At(point(at, None)?);
                shape.label = Some(LabelLayout::new(
                    canvas,
                    anchor,
                    label.context("Missing label")?,
                    cmd["size"].as_f64().unwrap_or(22.).max(1.),
                )?);
            }
            _ => bail!("Unsupported shape"),
        }
        Ok(shape)
    }

    fn paint(&self, target: &mut Pixmap, transform: Transform) -> Result<()> {
        if let Some(outline) = &self.outline {
            if let Some(fill) = outline.fill {
                target.fill_path(
                    &outline.path,
                    &fill.paint(),
                    FillRule::Winding,
                    transform,
                    None,
                );
            }
            target.stroke_path(
                &outline.path,
                &self.color.paint(),
                &round_stroke(outline.width),
                transform,
                None,
            );
        }
        if let Some(label) = &self.label {
            label.paint(target, transform, self.color)?;
        }
        Ok(())
    }
}

pub(super) fn rectangle(cmd: &Value) -> Result<(f64, f64, f64, f64)> {
    if let (Some(origin), Some(size)) = (cmd.get("origin"), cmd.get("size")) {
        let (x, y) = point(origin, None)?;
        let (w, h) = if size.is_object() {
            (
                coordinate(&size["width"], None)?,
                coordinate(&size["height"], None)?,
            )
        } else {
            point(size, None)?
        };
        Ok((x, y, w, h))
    } else if let (Some(from), Some(to)) = (cmd.get("from"), cmd.get("to")) {
        let (x, y) = point(from, None)?;
        let (a, b) = point(to, Some((x, y)))?;
        Ok((x.min(a), y.min(b), (x - a).abs(), (y - b).abs()))
    } else {
        let (x, y) = point(cmd, None)?;
        let dimension = |keys: [&str; 3], default: f64| {
            keys.iter()
                .find_map(|k| cmd[*k].as_f64())
                .unwrap_or(default)
                .clamp(-1_000_000.0, 1_000_000.0)
        };
        Ok((
            x,
            y,
            dimension(["width_px", "w", "width"], 120.0),
            dimension(["height_px", "h", "height"], 60.0),
        ))
    }
}
