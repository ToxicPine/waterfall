//! Wayland output selection and the mapping between stream and desktop coordinates.
use super::portal::{PortalCapture, PortalOpenResult};
use crate::{
    backend::{
        capture::{Dimensions, scale_screen},
        display::Compositor,
    },
    cursor::Cursor,
    ink::View,
    options::Monitors,
    process::run,
    protocol::Screen,
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    sync::{Arc, RwLock},
};
type Rect = (i32, i32, u32, u32);
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum OutputTransform {
    Normal,
    #[serde(rename = "90")]
    Rotate90,
    #[serde(rename = "180")]
    Rotate180,
    #[serde(rename = "270")]
    Rotate270,
    Flipped,
    Flipped90,
    Flipped180,
    Flipped270,
}

pub(super) struct GrimOutput<'a> {
    compositor: Compositor,
    name: &'a str,
    offset: (i32, i32),
    dimensions: (u32, u32),
    screen: Screen,
    transform: OutputTransform,
}

/// One output of a capture that spans several outputs, in logical layout coordinates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputRect {
    pub name: String,
    pub rect: Rect,
    pub focused: bool,
}

#[derive(Clone)]
pub struct Monitor {
    pub transform: OutputTransform,
    pub compositor: Compositor,
    pub output: Option<String>,
    pub logical_rect: Option<(i32, i32, u32, u32)>,
    pub offset: (i32, i32),
    pub dimensions: Dimensions,
    pub screen: Screen,
    /// Outputs inside `logical_rect` when one capture spans several of them.
    pub outputs: Vec<OutputRect>,

    pub(super) portal: Option<PortalCapture>,
}

impl Monitor {
    pub(crate) fn default_for(compositor: Compositor) -> Self {
        Self {
            compositor,
            output: None,
            transform: OutputTransform::Normal,
            logical_rect: None,
            offset: (0, 0),
            dimensions: Arc::new(RwLock::new((1280, 720))),
            screen: Screen {
                width: 1280,
                height: 720,
                ink: false,
            },
            outputs: Vec::new(),
            portal: None,
        }
    }

    pub(crate) fn from_portal(compositor: Compositor, opened: &PortalOpenResult) -> Self {
        let offset = opened.logical_rect.map_or((0, 0), |(x, y, _, _)| (x, y));
        Self {
            compositor,
            output: None,
            transform: OutputTransform::Normal,
            logical_rect: opened.logical_rect,
            offset,
            dimensions: Arc::new(RwLock::new(opened.dimensions)),
            screen: opened.screen,
            outputs: Vec::new(),
            portal: Some(opened.capture.clone()),
        }
    }

    pub async fn detect_with(compositor: Compositor, monitors: &Monitors) -> Result<Self> {
        match compositor {
            Compositor::Hyprland => {
                let data = run("hyprctl", &["monitors", "-j"]).await?;
                Self::hyprland(&serde_json::from_str(&data)?, monitors)
            }
            Compositor::Niri => {
                let target = Self::focused_output().await?;
                if !target.is_null()
                    && let Some(output) = Self::niri(&target, None)?
                {
                    return Ok(Self::grim_output(output));
                }
                let data = run("niri", &["msg", "-j", "outputs"]).await?;
                Self::niri_outputs(&data)
            }
            Compositor::Umbriel => {
                let data = run("umbriel", &["outputs", "--json"]).await?;
                Self::umbriel(&serde_json::from_str(&data)?, monitors)
            }
            Compositor::X11 => bail!("X11 requires a RandR display selection"),
            Compositor::GenericWayland
            | Compositor::GnomeWayland
            | Compositor::KdeWayland
            | Compositor::Sway
            | Compositor::None => Ok(Self::default_for(compositor)),
        }
    }

    fn hyprland_rect(target: &Value) -> Result<(&str, Rect)> {
        let name = target["name"].as_str().context("Missing monitor name")?;
        let scale = target["scale"].as_f64().unwrap_or(1.0);
        ensure!(scale.is_finite() && scale > 0.0, "Invalid monitor scale");
        let dimension = |key: &str| -> Result<u32> {
            let d = (target[key].as_f64().context("Missing output size")? / scale).round() as u32;
            ensure!((1..=65536).contains(&d), "Invalid monitor size");
            Ok(d)
        };
        let (mut w, mut h) = (dimension("width")?, dimension("height")?);
        if target["transform"].as_u64().unwrap_or_default() % 2 == 1 {
            std::mem::swap(&mut w, &mut h);
        }
        let coordinate = |key: &str| -> Result<i32> {
            i32::try_from(target[key].as_i64().unwrap_or(0)).context("Invalid monitor position")
        };
        Ok((name, (coordinate("x")?, coordinate("y")?, w, h)))
    }

    fn hyprland(list: &Value, monitors: &Monitors) -> Result<Self> {
        let outputs = list.as_array().context("No Hyprland outputs")?;
        let target = outputs
            .iter()
            .find(|v| v["focused"] == true)
            .or_else(|| outputs.first())
            .context("No Hyprland monitor")?;
        let (name, (x, y, w, h)) = Self::hyprland_rect(target)?;
        match monitors {
            Monitors::Focused | Monitors::Primary => Ok(Self::grim_output(GrimOutput {
                compositor: Compositor::Hyprland,
                name,
                offset: (x, y),
                dimensions: (w, h),
                screen: scale_screen(w, h)?,
                transform: OutputTransform::Normal,
            })),
            Monitors::All => {
                let shown = outputs
                    .iter()
                    .filter(|v| {
                        v["disabled"] != true && v["mirrorOf"].as_str().is_none_or(|m| m == "none")
                    })
                    .map(Self::hyprland_rect)
                    .collect::<Result<Vec<_>>>()?;
                if shown.len() < 2 {
                    return Ok(Self::grim_output(GrimOutput {
                        compositor: Compositor::Hyprland,
                        name,
                        offset: (x, y),
                        dimensions: (w, h),
                        screen: scale_screen(w, h)?,
                        transform: OutputTransform::Normal,
                    }));
                }
                Self::layout(Compositor::Hyprland, &shown, name)
            }
            Monitors::Select(selector) => {
                let active: Vec<(&str, Rect)> = outputs
                    .iter()
                    .filter(|v| v["disabled"] != true)
                    .map(Self::hyprland_rect)
                    .collect::<Result<Vec<_>>>()?;
                let trimmed = selector.trim();
                let picked = active
                    .iter()
                    .find(|(out_name, _)| out_name.eq_ignore_ascii_case(trimmed))
                    .or_else(|| {
                        trimmed
                            .chars()
                            .all(|c| c.is_ascii_digit())
                            .then(|| trimmed.parse::<usize>().ok())
                            .flatten()
                            .and_then(|idx| idx.checked_sub(1).and_then(|i| active.get(i)))
                    });
                let Some((picked_name, (px, py, pw, ph))) = picked else {
                    let names: Vec<_> = active.iter().map(|(n, _)| *n).collect();
                    bail!(
                        "Hyprland monitor {trimmed:?} not found; available monitors: {}",
                        names.join(", ")
                    );
                };
                Ok(Self::grim_output(GrimOutput {
                    compositor: Compositor::Hyprland,
                    name: picked_name,
                    offset: (*px, *py),
                    dimensions: (*pw, *ph),
                    screen: scale_screen(*pw, *ph)?,
                    transform: OutputTransform::Normal,
                }))
            }
        }
    }

    fn umbriel_rect(target: &Value) -> Result<Option<(&str, Rect, bool)>> {
        if target["enabled"] == false {
            return Ok(None);
        }
        let name = target["name"]
            .as_str()
            .filter(|s| !s.is_empty())
            .context("Missing Umbriel output name")?;
        let logical = target
            .get("logical_size")
            .and_then(Value::as_object)
            .context("Missing Umbriel output logical_size")?;
        let w = logical
            .get("width")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .context("Missing Umbriel output width")?;
        let h = logical
            .get("height")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .context("Missing Umbriel output height")?;
        if w == 0 || h == 0 {
            return Ok(None);
        }
        ensure!(
            (1..=65536).contains(&w) && (1..=65536).contains(&h),
            "Invalid Umbriel monitor size"
        );
        let pos = target.get("position").and_then(Value::as_object);
        let x = pos
            .and_then(|p| p.get("x"))
            .and_then(Value::as_i64)
            .map(|v| i32::try_from(v).context("Invalid Umbriel monitor position"))
            .transpose()?
            .unwrap_or(0);
        let y = pos
            .and_then(|p| p.get("y"))
            .and_then(Value::as_i64)
            .map(|v| i32::try_from(v).context("Invalid Umbriel monitor position"))
            .transpose()?
            .unwrap_or(0);
        let focused = target["focused"] == true;
        Ok(Some((name, (x, y, w, h), focused)))
    }

    fn umbriel(list: &Value, monitors: &Monitors) -> Result<Self> {
        let raw = list.as_array().context("No Umbriel outputs")?;
        let mut active: Vec<(&str, Rect, bool)> = Vec::new();
        for entry in raw {
            if let Some(parsed) = Self::umbriel_rect(entry)? {
                active.push(parsed);
            }
        }
        let (focused_name, (fx, fy, fw, fh), _) = active
            .iter()
            .find(|(_, _, focused)| *focused)
            .or_else(|| active.first())
            .copied()
            .context("No enabled Umbriel output")?;
        match monitors {
            Monitors::Focused | Monitors::Primary => Ok(Self::grim_output(GrimOutput {
                compositor: Compositor::Umbriel,
                name: focused_name,
                offset: (fx, fy),
                dimensions: (fw, fh),
                screen: scale_screen(fw, fh)?,
                transform: OutputTransform::Normal,
            })),
            Monitors::All => {
                if active.len() < 2 {
                    return Ok(Self::grim_output(GrimOutput {
                        compositor: Compositor::Umbriel,
                        name: focused_name,
                        offset: (fx, fy),
                        dimensions: (fw, fh),
                        screen: scale_screen(fw, fh)?,
                        transform: OutputTransform::Normal,
                    }));
                }
                let shown: Vec<(&str, Rect)> = active
                    .iter()
                    .map(|(name, rect, _)| (*name, *rect))
                    .collect();
                Self::layout(Compositor::Umbriel, &shown, focused_name)
            }
            Monitors::Select(selector) => {
                let trimmed = selector.trim();
                let picked = active
                    .iter()
                    .find(|(out_name, _, _)| out_name.eq_ignore_ascii_case(trimmed))
                    .or_else(|| {
                        trimmed
                            .chars()
                            .all(|c| c.is_ascii_digit())
                            .then(|| trimmed.parse::<usize>().ok())
                            .flatten()
                            .and_then(|idx| idx.checked_sub(1).and_then(|i| active.get(i)))
                    });
                let Some((picked_name, (px, py, pw, ph), _)) = picked else {
                    let names: Vec<_> = active.iter().map(|(n, _, _)| *n).collect();
                    bail!(
                        "Umbriel monitor {trimmed:?} not found; available monitors: {}",
                        names.join(", ")
                    );
                };
                Ok(Self::grim_output(GrimOutput {
                    compositor: Compositor::Umbriel,
                    name: picked_name,
                    offset: (*px, *py),
                    dimensions: (*pw, *ph),
                    screen: scale_screen(*pw, *ph)?,
                    transform: OutputTransform::Normal,
                }))
            }
        }
    }

    /// Captures the bounding box of several outputs as one screen.
    fn layout(compositor: Compositor, shown: &[(&str, Rect)], focused: &str) -> Result<Self> {
        let edges = |(x, y, w, h): Rect| {
            let (x, y) = (i64::from(x), i64::from(y));
            (x, y, x + i64::from(w), y + i64::from(h))
        };
        let (left, top, right, bottom) = shown.iter().map(|(_, rect)| edges(*rect)).fold(
            (i64::MAX, i64::MAX, i64::MIN, i64::MIN),
            |(l, t, r, b), (x0, y0, x1, y1)| (l.min(x0), t.min(y0), r.max(x1), b.max(y1)),
        );
        let w = u32::try_from(right - left).context("Invalid monitor layout")?;
        let h = u32::try_from(bottom - top).context("Invalid monitor layout")?;
        let offset = (
            i32::try_from(left).context("Invalid monitor layout")?,
            i32::try_from(top).context("Invalid monitor layout")?,
        );
        let names = shown.iter().map(|(n, _)| *n).collect::<Vec<_>>().join("+");
        let mut monitor = Self::grim_output(GrimOutput {
            compositor,
            name: &names,
            offset,
            dimensions: (w, h),
            screen: scale_screen(w, h)?,
            transform: OutputTransform::Normal,
        });
        monitor.output = None;
        monitor.outputs = shown
            .iter()
            .map(|(name, rect)| OutputRect {
                name: (*name).to_owned(),
                rect: *rect,
                focused: *name == focused,
            })
            .collect();
        Ok(monitor)
    }

    /// Where each output of a multi-output capture appears in the video.
    pub(crate) fn views(&self) -> Vec<(String, View)> {
        let Some((ux, uy, uw, uh)) = self.logical_rect else {
            return Vec::new();
        };
        let sx = self.screen.width as f32 / uw.max(1) as f32;
        let sy = self.screen.height as f32 / uh.max(1) as f32;
        self.outputs
            .iter()
            .map(|output| {
                let (x, y, w, h) = output.rect;
                let view = View {
                    x: (i64::from(x) - i64::from(ux)) as f32 * sx,
                    y: (i64::from(y) - i64::from(uy)) as f32 * sy,
                    width: w as f32 * sx,
                    height: h as f32 * sy,
                    status: output.focused,
                };
                (output.name.clone(), view)
            })
            .collect()
    }

    pub(crate) fn describe_layout(&self) -> Option<String> {
        let views = self.views();
        if views.len() < 2 {
            return None;
        }
        let displays: Vec<_> = views
            .iter()
            .zip(&self.outputs)
            .map(|((name, v), output)| {
                let (x0, y0) = (v.x.round() as i64, v.y.round() as i64);
                let (x1, y1) = (
                    (v.x + v.width).round() as i64,
                    (v.y + v.height).round() as i64,
                );
                let focused = if output.focused { ", focused" } else { "" };
                format!("{name} (x {x0}..{x1}, y {y0}..{y1}{focused})")
            })
            .collect();
        Some(format!(
            "\nThe image shows {} displays in their physical arrangement: {}. Black areas are outside every display.",
            displays.len(),
            displays.join("; ")
        ))
    }

    pub(super) async fn focused_output() -> Result<Value> {
        let data = run("niri", &["msg", "-j", "focused-output"]).await?;
        serde_json::from_str(&data).context("Invalid Niri focused output")
    }

    fn niri_outputs(data: &str) -> Result<Self> {
        let outputs = serde_json::from_str(data)?;
        let first = Self::enabled_outputs(&outputs)?
            .into_iter()
            .next()
            .context("No enabled Niri output")?;
        Ok(Self::grim_output(first))
    }

    fn enabled_outputs(outputs: &BTreeMap<String, Value>) -> Result<Vec<GrimOutput<'_>>> {
        outputs
            .iter()
            .filter_map(|(name, output)| Self::niri(output, Some(name)).transpose())
            .collect()
    }

    pub(crate) fn niri_names(data: &str) -> Result<Vec<String>> {
        let outputs = serde_json::from_str(data)?;
        Ok(Self::enabled_outputs(&outputs)?
            .into_iter()
            .map(|output| output.name.to_owned())
            .collect())
    }

    fn niri<'a>(target: &'a Value, key: Option<&str>) -> Result<Option<GrimOutput<'a>>> {
        #[derive(Deserialize)]
        struct Logical {
            x: i32,
            y: i32,
            width: u32,
            height: u32,
            transform: OutputTransform,
        }
        let name = target["name"]
            .as_str()
            .filter(|s| !s.is_empty())
            .context("Missing Niri output name")?;
        ensure!(
            key.is_none_or(|key| key == name),
            "Mismatched Niri output name"
        );
        let logical = target
            .get("logical")
            .context("Missing Niri logical geometry")?;
        if logical.is_null() {
            return Ok(None);
        }
        ensure!(logical.is_object(), "Invalid Niri logical geometry");
        let logical = Logical::deserialize(logical).context("Invalid Niri logical geometry")?;
        Ok(Some(GrimOutput {
            compositor: Compositor::Niri,
            name,
            offset: (logical.x, logical.y),
            dimensions: (logical.width, logical.height),
            screen: scale_screen(logical.width, logical.height)?,
            transform: logical.transform,
        }))
    }

    fn grim_output(output: GrimOutput<'_>) -> Self {
        let GrimOutput {
            compositor,
            name,
            offset,
            dimensions: (w, h),
            screen,
            transform,
        } = output;
        tracing::debug!(
            ?compositor,
            width = w,
            height = h,
            frame_width = screen.width,
            frame_height = screen.height,
            "Selected monitor"
        );
        Self {
            compositor,
            transform,
            output: Some(name.to_owned()),
            logical_rect: Some((offset.0, offset.1, w, h)),
            offset,
            dimensions: Arc::new(RwLock::new((w, h))),
            screen,
            outputs: Vec::new(),
            portal: None,
        }
    }

    pub fn position(&self, cursor: Cursor) -> (i32, i32) {
        let (x, y) = cursor.scale(self.screen, *self.dimensions.read().unwrap());
        let offset = self.offset;
        (x.saturating_add(offset.0), y.saturating_add(offset.1))
    }
}

#[derive(Clone)]
pub struct DisplayTarget {
    pub(crate) epoch: u64,
    pub(crate) monitor: Arc<Monitor>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn monitor_coordinates_use_focused_output_scale_and_signed_offsets() -> Result<()> {
        let monitor = Monitor::hyprland(
            &json!([{"name":"other"},{"focused":true,"name":"DP-2","width":4300,"height":1800,"scale":1.25,"x":-3440,"y":-120}]),
            &Monitors::Focused,
        )?;
        assert_eq!(monitor.output.as_deref(), Some("DP-2"));
        assert_eq!(monitor.screen.width, 1720);
        assert_eq!(monitor.position(Cursor { x: 550, y: 330 }), (-2340, 540));
        Ok(())
    }

    #[test]
    fn all_hyprland_monitors_share_one_signed_layout() -> Result<()> {
        let list = json!([
            {"focused":true,"name":"DP-1","width":3440,"height":1440,"scale":1.0,"x":0,"y":0},
            {"name":"HDMI-A-1","width":2880,"height":1620,"scale":1.5,"x":760,"y":-1080},
            {"name":"DP-3","width":1920,"height":1080,"x":0,"y":0,"mirrorOf":"DP-1"},
            {"name":"DP-4","width":1920,"height":1080,"x":9000,"y":0,"disabled":true},
        ]);
        let focused = Monitor::hyprland(&list, &Monitors::Focused)?;
        assert_eq!(focused.output.as_deref(), Some("DP-1"));
        assert!(focused.outputs.is_empty() && focused.describe_layout().is_none());

        let all = Monitor::hyprland(&list, &Monitors::All)?;
        assert_eq!(all.output, None);
        assert_eq!(all.logical_rect, Some((0, -1080, 3440, 2520)));
        assert_eq!((all.screen.width, all.screen.height), (984, 720));
        let views = all.views();
        let names: Vec<_> = views.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["DP-1", "HDMI-A-1"]);
        let (lower, upper) = (views[0].1, views[1].1);
        assert!(lower.status && !upper.status);
        assert_eq!((upper.y, upper.height), (0.0, lower.y));
        assert!((lower.y - 1080.0 * 720.0 / 2520.0).abs() < 1e-3);

        let center = |v: View| Cursor {
            x: (v.x + v.width / 2.0).round() as u32,
            y: (v.y + v.height / 2.0).round() as u32,
        };
        let (x, y) = all.position(center(upper));
        assert!((x - 1720).abs() <= 3 && (y + 540).abs() <= 3, "{x},{y}");
        let (x, y) = all.position(center(lower));
        assert!((x - 1720).abs() <= 3 && (y - 720).abs() <= 3, "{x},{y}");

        let layout = all.describe_layout().context("layout")?;
        assert!(
            layout.contains("DP-1 (x 0..984, y 309..720, focused)"),
            "{layout}"
        );
        assert!(
            layout.contains("HDMI-A-1 (x 217..767, y 0..309)"),
            "{layout}"
        );

        let single = json!([{"focused":true,"name":"DP-1","width":1920,"height":1080}]);
        assert!(
            Monitor::hyprland(&single, &Monitors::All)?
                .outputs
                .is_empty()
        );
        Ok(())
    }

    #[test]
    fn niri_uses_signed_logical_geometry_without_rescaling_or_rotating() -> Result<()> {
        let output = json!({"name":"DP-1", "logical":{
            "x":-1080, "y":-120, "width":1080, "height":1920, "scale":1.5, "transform":"90"
        }});
        let monitor = Monitor::grim_output(Monitor::niri(&output, None)?.unwrap());
        assert_eq!(monitor.transform, OutputTransform::Rotate90);
        assert_eq!(monitor.output.as_deref(), Some("DP-1"));
        assert_eq!(monitor.logical_rect, Some((-1080, -120, 1080, 1920)));
        assert_eq!(*monitor.dimensions.read().unwrap(), (1080, 1920));
        assert_eq!((monitor.screen.width, monitor.screen.height), (406, 720));
        assert_eq!(monitor.position(Cursor { x: 203, y: 360 }), (-540, 840));
        Ok(())
    }

    #[test]
    fn niri_fallback_skips_disabled_outputs_and_validates_geometry() -> Result<()> {
        let mut outputs = json!({
            "HDMI-A-1":{"name":"HDMI-A-1","logical":{"x":1920,"y":0,"width":1920,"height":1080,"transform":"Normal"}},
            "DP-2":{"name":"DP-2","logical":{"x":0,"y":0,"width":1920,"height":1080,"transform":"Normal"}},
            "DP-1":{"name":"DP-1","logical":null}
        });
        assert_eq!(
            Monitor::niri_outputs(&outputs.to_string())?
                .output
                .as_deref(),
            Some("DP-2")
        );
        for invalid in [
            json!({"logical":outputs["HDMI-A-1"]["logical"]}),
            json!({"name":"DP-2"}),
            json!({"name":"DP-2","logical":false}),
            json!({"logical":null}),
            json!({"name":"","logical":null}),
            json!({"name":"DP-2","logical":[0,0,1920,1080,"Normal"]}),
            json!({"name":"DP-1","logical":null}),
            json!({"name":"DP-1","logical":outputs["HDMI-A-1"]["logical"]}),
        ] {
            outputs["DP-2"] = invalid;
            assert!(Monitor::niri_outputs(&outputs.to_string()).is_err());
        }
        outputs["DP-2"] = json!({"name":"DP-2","logical":null});
        assert_eq!(
            Monitor::niri_outputs(&outputs.to_string())?.offset,
            (1920, 0)
        );
        outputs["DP-2"]["logical"] = outputs["HDMI-A-1"]["logical"].clone();
        outputs["HDMI-A-1"]["logical"]["transform"] = json!("unknown");
        assert!(Monitor::niri_outputs(&outputs.to_string()).is_err());
        outputs["HDMI-A-1"]["logical"]["transform"] = json!("Normal");
        outputs["HDMI-A-1"]["logical"]["width"] = json!(0);
        assert!(Monitor::niri_outputs(&outputs.to_string()).is_err());
        outputs["DP-2"]["logical"] = Value::Null;
        outputs["HDMI-A-1"]["logical"] = Value::Null;
        assert!(Monitor::niri_outputs(&outputs.to_string()).is_err());
        Ok(())
    }

    #[test]
    fn umbriel_outputs_select_focused_all_named_and_skip_disabled() -> Result<()> {
        let outputs = json!([
            {
                "name": "HDMI-A-1",
                "enabled": false,
                "focused": false,
                "position": {"x": 0, "y": 0},
                "logical_size": {"width": 0, "height": 0},
                "transform": "normal"
            },
            {
                "name": "DP-1",
                "enabled": true,
                "focused": false,
                "position": {"x": 0, "y": 0},
                "logical_size": {"width": 1920, "height": 1080},
                "transform": "normal"
            },
            {
                "name": "DP-2",
                "enabled": true,
                "focused": true,
                "position": {"x": 1920, "y": 0},
                "logical_size": {"width": 2560, "height": 1440},
                "transform": "90"
            }
        ]);

        let focused = Monitor::umbriel(&outputs, &Monitors::Focused)?;
        assert_eq!(focused.compositor, Compositor::Umbriel);
        assert_eq!(focused.output.as_deref(), Some("DP-2"));
        assert_eq!(focused.offset, (1920, 0));
        assert_eq!(*focused.dimensions.read().unwrap(), (2560, 1440));
        assert_eq!(focused.screen.width, 1280);
        assert_eq!(focused.screen.height, 720);
        assert_eq!(focused.transform, OutputTransform::Normal);

        let all = Monitor::umbriel(&outputs, &Monitors::All)?;
        assert_eq!(all.compositor, Compositor::Umbriel);
        assert_eq!(all.output, None);
        assert_eq!(all.offset, (0, 0));
        assert_eq!(*all.dimensions.read().unwrap(), (4480, 1440));
        assert_eq!(all.outputs.len(), 2);
        assert_eq!(all.outputs[0].name, "DP-1");
        assert!(!all.outputs[0].focused);
        assert_eq!(all.outputs[1].name, "DP-2");
        assert!(all.outputs[1].focused);

        let by_name = Monitor::umbriel(&outputs, &Monitors::Select("dp-1".into()))?;
        assert_eq!(by_name.output.as_deref(), Some("DP-1"));
        assert_eq!(*by_name.dimensions.read().unwrap(), (1920, 1080));

        let by_index = Monitor::umbriel(&outputs, &Monitors::Select("1".into()))?;
        assert_eq!(by_index.output.as_deref(), Some("DP-1"));

        assert!(Monitor::umbriel(&outputs, &Monitors::Select("DP-9".into())).is_err());
        assert!(Monitor::umbriel(&json!([]), &Monitors::Focused).is_err());
        Ok(())
    }
}
