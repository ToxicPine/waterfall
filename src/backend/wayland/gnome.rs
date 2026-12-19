//! GNOME Shell D-Bus click-through overlay client and extension installer.
//!
//! GNOME Mutter does not implement `zwlr_layer_shell_v1`. When the optional
//! `waterfall@toxicpine.github.io` GNOME Shell extension is enabled, this
//! module renders `Ink` via `tiny-skia` to a private PNG in `$XDG_RUNTIME_DIR`
//! and asks the extension to composite it onto a non-reactive `St.DrawingArea`
//! in `Main.uiGroup`.
use std::{
    fs,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, anyhow, ensure};
use ashpd::zbus::Connection;
use image::{
    ColorType, ImageEncoder,
    codecs::png::{CompressionType, FilterType, PngEncoder},
};
use tiny_skia::Pixmap;
use tokio::{sync::mpsc, time::timeout};

use super::frame::FrameScratch;
use crate::{ink::Ink, renderer::Request};

pub const EXTENSION_UUID: &str = "waterfall@toxicpine.github.io";
const DBUS_DEST: &str = "org.gnome.Shell";
const DBUS_PATH: &str = "/io/github/ToxicPine/Waterfall/Overlay";
const DBUS_IFACE: &str = "io.github.ToxicPine.Waterfall.Overlay";
const EXTENSION_METADATA: &str = include_str!("../../../contrib/gnome-extension/metadata.json");
const EXTENSION_JS: &str = include_str!("../../../contrib/gnome-extension/extension.js");

pub async fn extension_version() -> Result<u32> {
    timeout(Duration::from_millis(1500), async {
        let conn = Connection::session()
            .await
            .map_err(|e| anyhow!("D-Bus session unavailable: {e}"))?;
        let reply = conn
            .call_method(Some(DBUS_DEST), DBUS_PATH, Some(DBUS_IFACE), "Version", &())
            .await
            .map_err(|e| anyhow!("GNOME overlay extension not active ({e})"))?;
        let version: u32 = reply
            .body()
            .deserialize()
            .map_err(|e| anyhow!("Invalid extension Version reply: {e}"))?;
        Ok(version)
    })
    .await
    .context("GNOME overlay extension probe timed out")?
}

fn extension_base_dir() -> Result<PathBuf> {
    let data = crate::environment::get()
        .data_home
        .as_ref()
        .context("Could not determine XDG_DATA_HOME or HOME")?;
    Ok(data.join("gnome-shell/extensions"))
}

pub(crate) fn install_extension_into(extensions_dir: &Path) -> Result<PathBuf> {
    let target = extensions_dir.join(EXTENSION_UUID);
    fs::create_dir_all(&target).with_context(|| format!("Creating {}", target.display()))?;
    fs::write(target.join("metadata.json"), EXTENSION_METADATA)?;
    fs::write(target.join("extension.js"), EXTENSION_JS)?;
    fs::write(target.join("LICENSE"), include_str!("../../../LICENSE"))?;
    Ok(target)
}

#[derive(Debug, PartialEq)]
enum ExtensionState {
    Undiscovered,
    Inactive,
    Active,
    Failed(String),
    OutOfDate,
}

async fn extension_state(proxy: &ashpd::zbus::Proxy<'_>) -> Result<ExtensionState> {
    use ashpd::zbus::OwnedVariant;
    use std::collections::HashMap;

    let info: HashMap<String, OwnedVariant> =
        proxy.call("GetExtensionInfo", &(EXTENSION_UUID,)).await?;
    // org.gnome.Shell.Extensions encodes the state as a double and returns
    // an empty dictionary for an extension it hasn't discovered.
    Ok(match info.get("state").map(f64::try_from).transpose()? {
        None | Some(99.0) => ExtensionState::Undiscovered,
        Some(1.0) => ExtensionState::Active,
        Some(3.0) => ExtensionState::Failed(
            info.get("error")
                .and_then(|v| <&str>::try_from(v).ok())
                .unwrap_or_default()
                .to_owned(),
        ),
        Some(4.0) => ExtensionState::OutOfDate,
        _ => ExtensionState::Inactive,
    })
}

fn activation_message(
    shell: &str,
    state: ExtensionState,
    user_extensions: bool,
    was_active: bool,
) -> Result<String> {
    #[derive(serde::Deserialize)]
    struct Metadata {
        #[serde(rename = "shell-version")]
        versions: Vec<String>,
    }
    let Metadata { versions } = serde_json::from_str(EXTENSION_METADATA)?;
    let major = shell.split('.').next().unwrap_or_default();

    Ok(match state {
        ExtensionState::Active if was_active =>
            "The overlay was already active. Log out and back in to load any updated code.".into(),
        ExtensionState::Active => "The overlay is active.".into(),
        ExtensionState::Failed(error) => format!(
            "GNOME Shell failed to load the overlay. {error}\nRun `gnome-extensions info {EXTENSION_UUID}` for details."
        ),
        _ if !versions.iter().any(|v| v == major) => format!(
            "The overlay is inactive. This extension does not support GNOME Shell {shell}.\nSupported Shell versions are {}. Install a compatible Waterfall release.",
            versions.join(", ")
        ),
        ExtensionState::OutOfDate => format!(
            "GNOME Shell {shell} still marks the overlay as incompatible. The installed files support this version.\nLog out and back in so GNOME Shell reads the new metadata."
        ),
        _ if !user_extensions =>
            "GNOME Shell has user extensions turned off. Turn them on in Extensions, then run `waterfall --install-gnome-extension` again.".into(),
        ExtensionState::Undiscovered => format!(
            "GNOME Shell {shell} has not discovered the overlay yet.\nLog out and back in, then run `gnome-extensions enable {EXTENSION_UUID}`."
        ),
        ExtensionState::Inactive => format!(
            "The overlay is not active. Check `gnome-extensions info {EXTENSION_UUID}` for details."
        ),
    })
}

async fn enable_extension() -> Result<String> {
    let conn = Connection::session().await?;
    let service = "org.gnome.Shell.Extensions";
    let proxy =
        ashpd::zbus::Proxy::new(&conn, service, "/org/gnome/Shell/Extensions", service).await?;
    let shell: String = proxy.get_property("ShellVersion").await?;
    let user_extensions: bool = proxy.get_property("UserExtensionsEnabled").await?;
    let mut state = extension_state(&proxy).await?;
    let was_active = state == ExtensionState::Active;
    let enabled: bool = proxy.call("EnableExtension", &(EXTENSION_UUID,)).await?;

    // EnableExtension acknowledges the preference change before loading finishes.
    if enabled && user_extensions && !was_active {
        for _ in 0..10 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            state = extension_state(&proxy).await?;
            if state != ExtensionState::Inactive {
                break;
            }
        }
    }
    activation_message(&shell, state, user_extensions, was_active)
}

pub async fn install_extension() -> Result<()> {
    let target = install_extension_into(&extension_base_dir()?)?;
    println!("Installed GNOME Shell extension to {}", target.display());
    match timeout(Duration::from_secs(5), enable_extension()).await {
        Ok(Ok(message)) => println!("{message}"),
        Ok(Err(err)) => eprintln!(
            "Could not confirm activation with GNOME Shell ({err}).\nRun `gnome-extensions enable {EXTENSION_UUID}` in your GNOME session."
        ),
        Err(_) => eprintln!(
            "GNOME Shell did not respond in time. Check `gnome-extensions info {EXTENSION_UUID}`."
        ),
    }
    Ok(())
}

// PNG expects straight alpha. The frame buffer is cleared before reuse.
fn unpremultiply(pixels: &mut Pixmap) {
    let bytes = pixels.data_mut();
    for [r, g, b, a] in bytes.as_chunks_mut::<4>().0 {
        match *a {
            0 => {
                *r = 0;
                *g = 0;
                *b = 0;
            }
            255 => (),
            alpha => {
                let unpremul = |c: u8| {
                    ((u16::from(c) * 255 + u16::from(alpha) / 2) / u16::from(alpha)).min(255) as u8
                };
                *r = unpremul(*r);
                *g = unpremul(*g);
                *b = unpremul(*b);
            }
        }
    }
}

fn paint_png(
    file: impl std::io::Write,
    ink: &Ink,
    size: (u32, u32),
    previous: Option<(Instant, FrameScratch)>,
    now: Instant,
) -> Result<Option<(Instant, FrameScratch)>> {
    let (deadline, scratch) = previous.unzip();
    let (mut frame, next) = FrameScratch::paint(scratch, ink, size, None, deadline, now)?;
    unpremultiply(&mut frame.pixels);
    // Most of the screen is transparent. Skip adaptive filtering on
    // every frame and let deflate compress those empty runs.
    PngEncoder::new_with_quality(file, CompressionType::Fast, FilterType::NoFilter).write_image(
        frame.pixels.data(),
        size.0,
        size.1,
        ColorType::Rgba8.into(),
    )?;
    Ok(next.map(|deadline| (deadline, frame)))
}

struct ShellTarget {
    conn: Connection,
    width: u32,
    height: u32,
    png_path: PathBuf,
    tmp_path: PathBuf,
    animation: Option<(Instant, FrameScratch)>,
}

pub struct GnomeOverlay {
    target: ShellTarget,
    ink: Ink,
    visible: bool,
}

impl GnomeOverlay {
    pub async fn open(ink: Ink, rect: Option<(i32, i32, u32, u32)>) -> Result<Self> {
        let conn = Connection::session()
            .await
            .map_err(|e| anyhow!("D-Bus session unavailable: {e}"))?;
        let reply = timeout(
            Duration::from_millis(1500),
            conn.call_method(Some(DBUS_DEST), DBUS_PATH, Some(DBUS_IFACE), "Version", &()),
        )
        .await
        .context("GNOME overlay extension timed out")?
        .map_err(|e| {
            anyhow!(
                "GNOME overlay extension not active ({e}). Run `waterfall --install-gnome-extension` for click-through ink on GNOME Wayland"
            )
        })?;
        let version: u32 = reply
            .body()
            .deserialize()
            .map_err(|e| anyhow!("Invalid extension Version reply: {e}"))?;
        ensure!(version >= 1, "Unsupported GNOME overlay extension version");

        let (x, y, w, h) = rect.unwrap_or((0, 0, 0, 0));
        conn.call_method(
            Some(DBUS_DEST),
            DBUS_PATH,
            Some(DBUS_IFACE),
            "SetMonitor",
            &(x, y, w as i32, h as i32),
        )
        .await
        .map_err(|e| anyhow!("GNOME overlay SetMonitor failed: {e}"))?;

        let env = crate::environment::get();
        let runtime_dir = env.runtime_dir.as_ref().unwrap_or(&env.temp_dir).clone();
        let pid = std::process::id();
        let png_path = runtime_dir.join(format!("waterfall-overlay-{pid}.png"));
        let tmp_path = runtime_dir.join(format!("waterfall-overlay-{pid}.tmp.png"));

        let (render_w, render_h) = if w > 0 && h > 0 {
            (w, h)
        } else {
            ink.dimensions()
        };
        let mut target = ShellTarget {
            conn,
            width: render_w.clamp(1, 8192),
            height: render_h.clamp(1, 8192),
            png_path,
            tmp_path,
            animation: None,
        };
        target.clear_remote().await?;
        Ok(Self {
            target,
            ink,
            visible: true,
        })
    }
}

impl ShellTarget {
    async fn clear_remote(&mut self) -> Result<()> {
        self.animation = None;
        let _ = fs::remove_file(&self.png_path);
        let _ = fs::remove_file(&self.tmp_path);
        self.conn
            .call_method(Some(DBUS_DEST), DBUS_PATH, Some(DBUS_IFACE), "Clear", &())
            .await
            .map_err(|e| anyhow!("GNOME overlay Clear failed: {e}"))?;
        Ok(())
    }

    async fn redraw(&mut self, ink: &Ink) -> Result<()> {
        if ink.is_empty() {
            return self.clear_remote().await;
        }
        let file = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(&self.tmp_path)?;
        let animation = paint_png(
            file,
            ink,
            (self.width, self.height),
            self.animation.take(),
            Instant::now(),
        )?;
        fs::rename(&self.tmp_path, &self.png_path)?;
        let path_str = self
            .png_path
            .to_str()
            .context("Overlay PNG path is not valid UTF-8")?;
        self.conn
            .call_method(
                Some(DBUS_DEST),
                DBUS_PATH,
                Some(DBUS_IFACE),
                "SetPng",
                &(path_str,),
            )
            .await
            .map_err(|e| anyhow!("GNOME overlay SetPng failed: {e}"))?;
        self.animation = animation;
        Ok(())
    }
}

impl GnomeOverlay {
    pub(crate) async fn run(mut self, mut requests: mpsc::Receiver<Request>) -> Result<()> {
        let result = self.serve(&mut requests).await;
        let cleared = self
            .target
            .clear_remote()
            .await
            .context("Clearing GNOME overlay");
        result.and(cleared)
    }

    async fn serve(&mut self, requests: &mut mpsc::Receiver<Request>) -> Result<()> {
        loop {
            // Wait without polling when idle. Never queue old frames behind a
            // slow Shell or make stop, clear or hide wait for the full reveal.
            let request = if let Some((deadline, _)) = &self.target.animation {
                match tokio::time::timeout_at((*deadline).into(), requests.recv()).await {
                    Ok(request) => request,
                    Err(_) => {
                        self.target.redraw(&self.ink).await?;
                        continue;
                    }
                }
            } else {
                requests.recv().await
            };
            let Some(request) = request else {
                return Ok(());
            };
            match request {
                Request::Apply(cmd, reply) => {
                    let res = match self.ink.apply(&cmd) {
                        Ok(_) if self.visible => self.target.redraw(&self.ink).await,
                        Ok(_) => Ok(()),
                        Err(e) => Err(e),
                    };
                    let _ = reply.send(res);
                }
                Request::Status(text, tone, reply) => {
                    self.ink.set_status(text, tone.tone());
                    let res = if self.visible {
                        self.target.redraw(&self.ink).await
                    } else {
                        Ok(())
                    };
                    let _ = reply.send(res);
                }
                Request::Visible(next, reply) => {
                    let res = if self.visible == next {
                        Ok(())
                    } else if next {
                        self.target.redraw(&self.ink).await
                    } else {
                        self.target.clear_remote().await
                    };
                    if res.is_ok() {
                        self.visible = next;
                    }
                    let _ = reply.send(res);
                }
                Request::Typewriter(enabled, reply) => {
                    self.ink.set_typewriter(enabled);
                    let result = if !enabled && self.target.animation.is_some() {
                        self.target.redraw(&self.ink).await
                    } else {
                        Ok(())
                    };
                    let _ = reply.send(result);
                }
                Request::Reset(reply) => {
                    self.ink.reset();
                    self.visible = true;
                    let _ = reply.send(self.target.clear_remote().await);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gnome_extension_installer_writes_valid_metadata_and_esm_script() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let installed = install_extension_into(dir.path())?;
        assert_eq!(installed, dir.path().join(EXTENSION_UUID));

        let meta_raw = fs::read_to_string(installed.join("metadata.json"))?;
        let meta: serde_json::Value = serde_json::from_str(&meta_raw)?;
        assert_eq!(meta["uuid"], EXTENSION_UUID);
        let versions = meta["shell-version"].as_array().context("shell-version")?;
        assert!(versions.iter().any(|v| v == "46"));
        assert!(versions.iter().any(|v| v == "48"));
        assert!(versions.iter().any(|v| v == "51"));

        let js = fs::read_to_string(installed.join("extension.js"))?;
        assert!(js.contains("import Cairo from 'cairo'"));
        assert!(js.contains("reactive: false"));
        assert_eq!(meta["url"], env!("CARGO_PKG_REPOSITORY"));
        assert!(js.contains(&format!("const APP_ID = '{}'", crate::APP_ID)));
        assert!(js.contains(DBUS_IFACE));
        assert!(js.contains(DBUS_PATH));
        assert!(js.contains("cr.$dispose()"));
        Ok(())
    }

    #[test]
    fn installer_distinguishes_discovery_from_shell_version_mismatches() -> Result<()> {
        use ExtensionState::*;
        let fresh = activation_message("51.2", Undiscovered, true, false)?;
        assert!(fresh.contains("not discovered"));
        assert!(fresh.contains(&format!("gnome-extensions enable {EXTENSION_UUID}")));

        let stale = activation_message("51.2", OutOfDate, true, false)?;
        assert!(stale.contains("new metadata"));
        for state in [Undiscovered, OutOfDate] {
            let unsupported = activation_message("44.1", state, true, false)?;
            assert!(unsupported.contains("GNOME Shell 44.1"));
            assert!(unsupported.contains("45, 46"));
            assert!(!unsupported.contains("Log out"));
        }
        Ok(())
    }

    #[test]
    fn installer_reports_live_state_instead_of_the_enable_preference() -> Result<()> {
        use ExtensionState::*;
        assert!(activation_message("51", Inactive, false, false)?.contains("turned off"));
        assert!(activation_message("51", Inactive, true, false)?.contains("not active"));
        assert!(activation_message("51", Active, true, false)?.contains("is active"));
        assert!(activation_message("51", Active, true, true)?.contains("already active"));
        let error = Failed("TypeError in enable()".into());
        assert!(activation_message("51", error, true, false)?.contains("TypeError in enable()"));
        Ok(())
    }

    #[test]
    fn gnome_reveals_text_and_stops_scheduling_when_finished_or_disabled() -> Result<()> {
        let start = Instant::now();
        let reply = serde_json::json!({
            "type": "text1", "points": [[55, 30]], "text": "Citrus", "color": "cyan"
        });
        let render = |ink: &Ink, previous, now| -> Result<_> {
            let mut png = Vec::new();
            let next = paint_png(&mut png, ink, (360, 140), previous, now)?;
            Ok((png, next))
        };
        let mut ink = Ink::new(360, 140);
        ink.apply_at(&reply, start)?;
        let (complete, idle) = render(&ink, None, start)?;
        assert!(idle.is_none());

        ink.reset();
        ink.set_typewriter(true);
        ink.apply_at(&reply, start)?;
        let end = ink.reveal_end(start).expect("a short label should animate");
        let (first, next) = render(&ink, None, start)?;
        let deadline = next.as_ref().unwrap().0;
        assert!(start < deadline && deadline < end);
        let (middle, next) = render(&ink, next, start + (end - start) / 2)?;
        assert!(first != middle && middle != complete && next.is_some());
        let (last, idle) = render(&ink, next, end)?;
        assert!(last == complete && idle.is_none());

        ink.apply_at(&reply, end)?;
        let (_, next) = render(&ink, None, end)?;
        assert!(next.is_some());
        ink.set_typewriter(false);
        let (finished, idle) = render(&ink, next, end)?;
        assert!(finished == complete && idle.is_none());
        ink.set_typewriter(true);
        let (unchanged, idle) = render(&ink, None, end)?;
        assert!(unchanged == complete && idle.is_none());
        Ok(())
    }

    #[test]
    fn premultiplied_rgba_unpremultiplies_to_straight_rgba() {
        // Transparent, opaque (R=30, G=20, B=10, A=255), half-alpha cyan (R=0, G=128, B=128, A=128)
        let premul = [0, 0, 0, 0, 30, 20, 10, 255, 0, 128, 128, 128];
        let mut pixels = Pixmap::new(3, 1).unwrap();
        pixels.data_mut().copy_from_slice(&premul);
        unpremultiply(&mut pixels);
        let rgba = pixels.data();
        assert_eq!(&rgba[0..4], &[0, 0, 0, 0]);
        assert_eq!(&rgba[4..8], &[30, 20, 10, 255]);
        assert_eq!(&rgba[8..12], &[0, 255, 255, 128]);
    }
}
