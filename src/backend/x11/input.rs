//! Confine X11 input to the RandR layout selected at connection time.
use super::Desktop;
use crate::{
    backend::{input::InputDevice, keys},
    cursor::Cursor,
    failure::with_cleanup,
    options::executable,
    process::command,
    protocol::Screen,
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use enigo::{Axis, Coordinate, Direction, Enigo, Key as EnigoKey, Keyboard, Mouse, Settings};
use serde_json::Value;
use std::{
    collections::BTreeSet,
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{process::Child, time::timeout};
#[derive(Clone, Copy, PartialEq, Eq)]
enum X11Action {
    Move,
    Pointer,
    Keyboard,
    Release,
}

pub(crate) struct X11Input {
    desktop: Arc<Desktop>,
    enigo: Option<Arc<Mutex<Enigo>>>,
    cursor: Cursor,
    pointer_invalid: bool,
    launcher: Option<Child>,
    buttons: BTreeSet<String>,
    held_keys: BTreeSet<u32>,
    pub(in crate::backend) modifiers: Vec<String>,
    pending_enigo_keys: Vec<EnigoKey>,
}
fn release_modifiers(enigo: &mut Enigo, keys: &[EnigoKey]) -> Result<()> {
    let mut result = Ok(());
    for &key in keys.iter().rev() {
        result = with_cleanup(
            result,
            enigo.key(key, Direction::Release).map_err(Into::into),
            "Releasing X11 modifier",
        );
    }
    result
}

impl X11Input {
    pub(super) async fn new(desktop: Arc<Desktop>) -> Result<Self> {
        let mut input = Self {
            cursor: Cursor::center(desktop.layout.screen),
            desktop,
            enigo: None,
            pointer_invalid: false,
            launcher: None,
            buttons: BTreeSet::new(),
            held_keys: BTreeSet::new(),
            modifiers: Vec::new(),
            pending_enigo_keys: Vec::new(),
        };
        input.connection().await?;
        Ok(input)
    }
    async fn connection(&mut self) -> Result<Arc<Mutex<Enigo>>> {
        let enigo = if let Some(existing) = &self.enigo {
            existing.clone()
        } else {
            let created = timeout(
                Duration::from_secs(3),
                tokio::task::spawn_blocking(|| {
                    Enigo::new(&Settings::default())
                        .context("Failed to initialize X11 input via enigo")
                }),
            )
            .await
            .context("Initializing X11 input timed out")??;
            let shared = Arc::new(Mutex::new(created?));
            self.enigo = Some(shared.clone());
            shared
        };
        Ok(enigo)
    }
    async fn enigo_input<F>(&mut self, action: X11Action, op: F) -> Result<()>
    where
        F: FnOnce(&mut Enigo) -> Result<()> + Send + 'static,
    {
        let desktop = self.desktop.clone();
        let enigo = self.connection().await?;
        timeout(
            Duration::from_secs(3),
            tokio::task::spawn_blocking(move || {
                let mut guard = enigo
                    .lock()
                    .map_err(|_| anyhow!("X11 input lock poisoned"))?;
                if action != X11Action::Release {
                    desktop.check()?;
                    if matches!(action, X11Action::Keyboard | X11Action::Pointer) {
                        desktop.check_target(action == X11Action::Keyboard)?;
                    }
                }
                op(&mut guard)
            }),
        )
        .await
        .context("X11 input timed out")??
    }

    pub(in crate::backend) async fn execute(&mut self, kind: &str, cmd: &Value) -> Result<()> {
        let result = async {
            self.desktop.check()?;
            self.action(kind, cmd).await
        }
        .await;
        if let Err(error) = result {
            if matches!(
                kind,
                "computer.move"
                    | "computer.click"
                    | "computer.scroll"
                    | "computer.drag"
                    | "computer.hold"
            ) {
                self.pointer_invalid = true;
            }
            let error = if matches!(
                error.downcast_ref::<enigo::InputError>(),
                Some(enigo::InputError::Simulate(_))
            ) || error.is::<tokio::time::error::Elapsed>()
                || error.is::<tokio::task::JoinError>()
            {
                error.context(crate::backend::ControlUnavailable::Input)
            } else {
                error
            };
            return with_cleanup(Err(error), self.release_all().await, "Releasing X11 input");
        }
        Ok(())
    }
    pub(in crate::backend) async fn release_all(&mut self) -> Result<()> {
        self.modifiers.clear();
        let mut result = self.release_pending_keys().await;
        for code in self.held_keys.clone() {
            result = with_cleanup(
                result,
                self.key_edge(code, false).await,
                "Releasing held X11 key",
            );
        }
        for button in self.buttons.clone() {
            result = with_cleanup(
                result,
                self.button(&button, false).await,
                "Releasing X11 button",
            );
        }
        result
    }
    pub(in crate::backend) async fn reset(&mut self) -> Result<()> {
        self.pointer_invalid = false;
        let mut result = self.release_all().await;
        if let Some(enigo) = self.enigo.take() {
            let closed = tokio::task::spawn_blocking(move || drop(enigo)).await;
            result = with_cleanup(result, closed.map_err(Into::into), "Closing X11 input");
        }
        if let Some(mut child) = self.launcher.take() {
            result = with_cleanup(
                result,
                child.kill().await.map_err(Into::into),
                "Stopping X11 launcher",
            );
        }
        result
    }
    async fn key_edge(&mut self, code: u32, down: bool) -> Result<()> {
        if self.held_keys.contains(&code) == down {
            return Ok(());
        }
        if down {
            self.held_keys.insert(code);
        } else if self.enigo.is_none() {
            self.held_keys.remove(&code);
            return Ok(());
        }
        let direction = if down {
            Direction::Press
        } else {
            Direction::Release
        };
        // XKB keycodes start eight above the corresponding evdev codes.
        self.enigo_input(
            if down {
                X11Action::Keyboard
            } else {
                X11Action::Release
            },
            move |enigo| {
                enigo
                    .raw((code + 8) as u16, direction)
                    .context("X11 key event failed")
            },
        )
        .await?;

        if !down {
            self.held_keys.remove(&code);
        }
        Ok(())
    }

    async fn open_launcher(&mut self) -> Result<()> {
        if let Some(launcher) = &mut self.launcher
            && launcher.try_wait()?.is_none()
        {
            return Ok(());
        }
        let candidates: &[(&str, &[&str])] = &[
            ("rofi", &["-show", "drun"]),
            ("dmenu_run", &[]),
            ("dmenu", &[]),
        ];
        for (program, args) in candidates {
            if executable(program).is_none() {
                continue;
            }
            let mut launcher = command(program).args(*args).stdout(Stdio::null()).spawn()?;
            if timeout(Duration::from_millis(200), launcher.wait())
                .await
                .is_err()
            {
                self.launcher = Some(launcher);
                return Ok(());
            }
        }

        self.press("super", &[]).await
    }
}

impl InputDevice for X11Input {
    const STRICT_POINTER: bool = true;
    fn screen(&self) -> Screen {
        self.desktop.layout.screen
    }
    fn modifiers(&self) -> &[String] {
        &self.modifiers
    }
    fn validate_drag(&self, cmd: &Value) -> Result<()> {
        for key in ["from", "to"] {
            if let Some(point) = cmd.get(key) {
                ensure!(
                    point.get("x").is_some() || point.get("y").is_some(),
                    "Invalid drag {key} coordinate"
                );
            }
        }
        ensure!(
            cmd.get("path").is_none(),
            "Use from/to or held moves for an X11 drag path"
        );

        Ok(())
    }
    fn check_path(&self, mut previous: Cursor, path: &[Cursor]) -> Result<()> {
        for &next in path {
            self.desktop.layout.check_segment(previous, next)?;
            previous = next;
        }
        Ok(())
    }
    fn pointer_target(&self, cmd: &Value) -> Result<Cursor> {
        if self.pointer_invalid {
            ensure!(
                cmd.get("x").is_some()
                    && cmd.get("y").is_some()
                    && cmd["x"].get("relative").is_none()
                    && cmd["y"].get("relative").is_none(),
                "Provide an absolute on-screen position after a failed move"
            );
        }
        self.cursor.resolve(cmd, self.screen(), true)
    }

    async fn move_to(&mut self, cursor: Cursor) -> Result<()> {
        if !self.buttons.is_empty() {
            self.desktop.layout.check_segment(self.cursor, cursor)?;
        }
        self.desktop.check()?;
        let (sx, sy) = self.desktop.layout.position(cursor)?;
        self.enigo_input(X11Action::Move, move |enigo| {
            enigo
                .move_mouse(sx, sy, Coordinate::Abs)
                .context("X11 pointer move failed")?;
            ensure!(
                enigo.location()? == (sx, sy),
                "X11 pointer missed the selected display"
            );
            Ok(())
        })
        .await?;

        self.cursor = cursor;
        self.pointer_invalid = false;
        Ok(())
    }
    async fn button(&mut self, button: &str, down: bool) -> Result<()> {
        if down {
            self.buttons.insert(button.to_owned());
        }
        let enigo_button = keys::enigo_button(button)?;
        let expected = down
            .then(|| self.desktop.layout.position(self.cursor))
            .transpose()?;
        let dir = if down {
            Direction::Press
        } else {
            Direction::Release
        };
        self.enigo_input(
            if down {
                X11Action::Pointer
            } else {
                X11Action::Release
            },
            move |enigo| {
                ensure!(
                    expected.is_none() || Some(enigo.location()?) == expected,
                    "X11 pointer moved before press"
                );
                enigo
                    .button(enigo_button, dir)
                    .context("X11 mouse button failed")
            },
        )
        .await?;

        if !down {
            self.buttons.remove(button);
        }
        Ok(())
    }
    async fn start_pointer_modifiers(&mut self) -> Result<()> {
        if self.modifiers.is_empty() {
            return Ok(());
        }
        let mods: Vec<EnigoKey> = self
            .modifiers
            .iter()
            .map(|m| keys::enigo_modifier(m))
            .collect::<Result<_>>()?;
        self.pending_enigo_keys = mods.clone();
        self.enigo_input(X11Action::Keyboard, move |enigo| {
            for key in mods {
                enigo
                    .key(key, Direction::Press)
                    .context("X11 modifier press failed")?;
            }
            Ok(())
        })
        .await?;

        Ok(())
    }
    async fn release_pending_keys(&mut self) -> Result<()> {
        if !self.pending_enigo_keys.is_empty() && self.enigo.is_some() {
            // Keep unconfirmed releases available to reset if the task is cancelled.
            let keys = self.pending_enigo_keys.clone();
            self.enigo_input(X11Action::Release, move |enigo| {
                release_modifiers(enigo, &keys)
            })
            .await?;
        }
        self.pending_enigo_keys.clear();
        Ok(())
    }
    async fn press(&mut self, key: &str, mods: &[String]) -> Result<()> {
        let mut enigo_mods: Vec<EnigoKey> = mods
            .iter()
            .map(|m| keys::enigo_modifier(m))
            .collect::<Result<_>>()?;
        if enigo_mods.is_empty() && key.chars().count() == 1 && !key.contains(['\n', '\r', '\t']) {
            return self.type_part(key).await;
        }
        let target =
            if !enigo_mods.is_empty() && key.len() == 1 && key.as_bytes()[0].is_ascii_uppercase() {
                if !enigo_mods.contains(&EnigoKey::Shift) && !enigo_mods.contains(&EnigoKey::RShift)
                {
                    enigo_mods.push(EnigoKey::Shift);
                }
                EnigoKey::Unicode(key.as_bytes()[0].to_ascii_lowercase() as char)
            } else {
                keys::enigo_key(key)?
            };
        self.pending_enigo_keys = enigo_mods.clone();
        self.enigo_input(X11Action::Keyboard, move |enigo| {
            for &m in &enigo_mods {
                enigo
                    .key(m, Direction::Press)
                    .context("X11 modifier press failed")?;
            }
            let click_result = enigo
                .key(target, Direction::Click)
                .context("X11 key press failed");
            with_cleanup(
                click_result,
                release_modifiers(enigo, &enigo_mods),
                "Releasing X11 shortcut",
            )
        })
        .await?;
        self.pending_enigo_keys.clear();
        Ok(())
    }

    async fn type_part(&mut self, text: &str) -> Result<()> {
        let owned = text.to_owned();
        return self
            .enigo_input(X11Action::Keyboard, move |enigo| {
                enigo.text(&owned).context("X11 text input failed")
            })
            .await;
    }
    async fn hold(&mut self, key: &str, down: bool) -> Result<()> {
        if !down && key.is_empty() {
            return self.release_all().await;
        }
        let Ok((_, code, _)) = keys::modifier(key) else {
            let (code, _) =
                keys::key(key).with_context(|| format!("Unsupported held key: {key}"))?;
            return self.key_edge(code, down).await;
        };
        self.modifiers
            .retain(|m| !keys::modifier(m).is_ok_and(|(_, held, _)| held == code));
        if down {
            self.modifiers.push(key.to_owned());
        }
        Ok(())
    }
    async fn hotkey(&mut self, cmd: &Value) -> Result<()> {
        if let Some(name) = cmd["name"].as_str() {
            return match name.to_ascii_lowercase().as_str() {
                "spotlight" | "spotlight_window" => self.open_launcher().await,
                "show_desktop" => self.press("d", &["super".into()]).await,
                _ => bail!("Unsupported hotkey: {name}"),
            };
        }
        let keys: Vec<String> = serde_json::from_value(cmd["keys"].clone())?;
        let (key, mods) = keys.split_last().context("Empty hotkey")?;
        self.press(key, mods).await
    }
    async fn inspect(&self) -> String {
        let (w, h) = self.desktop.layout.bounds.size();
        let Screen { width, height, .. } = self.screen();
        format!("display={w}x{h}; stream={width}x{height}")
    }
    async fn scroll(&mut self, cmd: &Value) -> Result<()> {
        let (dx, dy) = keys::scroll(cmd);
        // A lone numeric y is the legacy scroll delta, not a position.
        let vertical = cmd.get("dy").is_some() || cmd.get("delta_y").is_some();
        let legacy = !vertical
            && cmd.get("x").is_none()
            && cmd.get("dx").is_none()
            && cmd.get("delta_x").is_none()
            && cmd["y"].is_number();
        let dy = if vertical || legacy { dy } else { 0 };
        let target = self.pointer_target(if legacy { &Value::Null } else { cmd })?;
        self.move_to(target).await?;
        let expected = self.desktop.layout.position(target)?;
        self.start_pointer_modifiers().await?;
        let scroll_result = self
            .enigo_input(X11Action::Pointer, move |enigo| {
                ensure!(
                    enigo.location()? == expected,
                    "X11 pointer moved before scroll"
                );
                if dy != 0 {
                    enigo
                        .scroll(-dy, Axis::Vertical)
                        .context("X11 vertical scroll failed")?;
                }
                if dx != 0 {
                    enigo
                        .scroll(-dx, Axis::Horizontal)
                        .context("X11 horizontal scroll failed")?;
                }
                Ok(())
            })
            .await;
        let release_result = self.release_pending_keys().await;
        with_cleanup(scroll_result, release_result, "Releasing scroll modifiers")?;

        Ok(())
    }
}
