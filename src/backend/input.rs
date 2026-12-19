//! Shared command semantics. Drivers handle their own permissions, coordinates
//! and device lifetime. No display server is selected during command execution.
use super::keys;
use crate::{cursor::Cursor, protocol::Screen};
use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use std::time::Duration;
use tokio::time::sleep;

pub(super) trait InputDevice {
    // A root window may contain gaps or unshared outputs. Never clamp an
    // invalid coordinate into a click on a different X11 monitor.
    const STRICT_POINTER: bool;
    fn screen(&self) -> Screen;
    fn modifiers(&self) -> &[String];
    fn pointer_target(&self, cmd: &Value) -> Result<Cursor>;
    fn before_click(&mut self) -> Result<()> {
        Ok(())
    }
    fn validate_drag(&self, _cmd: &Value) -> Result<()> {
        Ok(())
    }
    fn check_path(&self, _start: Cursor, _path: &[Cursor]) -> Result<()> {
        Ok(())
    }
    async fn ensure_output_cursor(&mut self) -> Result<()> {
        Ok(())
    }
    async fn before_text(&self) -> Result<()> {
        Ok(())
    }
    async fn move_to(&mut self, cursor: Cursor) -> Result<()>;
    async fn button(&mut self, button: &str, down: bool) -> Result<()>;
    async fn start_pointer_modifiers(&mut self) -> Result<()>;
    async fn release_pending_keys(&mut self) -> Result<()>;
    async fn scroll(&mut self, cmd: &Value) -> Result<()>;
    async fn hold(&mut self, key: &str, down: bool) -> Result<()>;
    async fn press(&mut self, key: &str, mods: &[String]) -> Result<()>;
    async fn hotkey(&mut self, cmd: &Value) -> Result<()>;
    async fn type_part(&mut self, text: &str) -> Result<()>;
    async fn inspect(&self) -> String;

    async fn action(&mut self, kind: &str, cmd: &Value) -> Result<()> {
        let button = cmd["button"].as_str().unwrap_or("left");
        match kind {
            "computer.move" => self.move_to(self.pointer_target(cmd)?).await?,
            "computer.click" => {
                let count = cmd
                    .get("count")
                    .or_else(|| cmd.get("clicks"))
                    .map_or(Some(1), Value::as_u64)
                    .context("Invalid click count")?;
                ensure!((1..=3).contains(&count), "Invalid click count");
                keys::button(button)?;
                self.before_click()?;
                if Self::STRICT_POINTER || cmd.get("x").is_some() || cmd.get("y").is_some() {
                    self.move_to(self.pointer_target(cmd)?).await?;
                } else {
                    self.ensure_output_cursor().await?;
                }
                self.start_pointer_modifiers().await?;
                for _ in 0..count {
                    self.button(button, true).await?;
                    self.button(button, false).await?;
                }
                self.release_pending_keys().await?;
            }
            "computer.drag" => self.drag(cmd, button).await?,
            "computer.scroll" => self.scroll(cmd).await?,
            "computer.hold" | "computer.release" => {
                let down = kind == "computer.hold";
                let field = |name: &str| cmd[name].as_str().filter(|s| !s.is_empty());
                if let Some(button) = field("button") {
                    if down && Self::STRICT_POINTER {
                        self.move_to(self.pointer_target(cmd)?).await?;
                    } else if down {
                        self.ensure_output_cursor().await?;
                    }
                    self.button(&button.to_ascii_lowercase(), down).await?;
                } else {
                    let key = field("key").or_else(|| field("character")).unwrap_or("");
                    if down
                        && Self::STRICT_POINTER
                        && keys::button(&key.to_ascii_lowercase()).is_ok()
                    {
                        self.move_to(self.pointer_target(cmd)?).await?;
                    }
                    self.hold(&key.to_ascii_lowercase(), down).await?;
                }
            }
            "computer.press" => {
                let key = cmd["character"]
                    .as_str()
                    .or_else(|| cmd["key"].as_str())
                    .context("Missing key")?;
                let modifiers = self.modifiers().to_vec();
                self.press(key, &modifiers).await?;
            }
            "computer.hotkey" => self.hotkey(cmd).await?,
            "computer.text" => {
                self.type_text(cmd["text"].as_str().context("Missing text")?)
                    .await?
            }
            "computer.inspect" => println!("[COMMAND OUTPUT] {}", self.inspect().await),
            _ => bail!("Unsupported command: {kind}"),
        }
        Ok(())
    }

    async fn drag(&mut self, cmd: &Value, button: &str) -> Result<()> {
        keys::button(button)?;
        self.validate_drag(cmd)?;
        let start = self.pointer_target(cmd.get("from").unwrap_or(&Value::Null))?;
        let target = cmd.get("to").unwrap_or(cmd);
        let held = target.get("x").is_none() && target.get("y").is_none();
        let end = start.resolve(target, self.screen(), Self::STRICT_POINTER)?;
        let path = (1..=8)
            .map(|i| {
                let interpolate = |x: u32, y: u32| (x * (8 - i) + y * i + 4) / 8;
                Cursor {
                    x: interpolate(start.x, end.x),
                    y: interpolate(start.y, end.y),
                }
            })
            .collect::<Vec<_>>();
        self.check_path(start, &path)?;
        if cmd.get("from").is_some() || Self::STRICT_POINTER {
            self.move_to(start).await?;
        } else {
            self.ensure_output_cursor().await?;
        }
        self.button(button, true).await?;
        if held {
            return Ok(());
        }
        // execute() releases on errors, reset() on session cancellation.
        for point in path {
            sleep(Duration::from_millis(15)).await;
            self.move_to(point).await?;
        }
        self.button(button, false).await
    }

    async fn type_text(&mut self, text: &str) -> Result<()> {
        ensure!(!text.contains('\0'), "Invalid text");
        self.before_text().await?;
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        for chunk in text.split_inclusive(['\n', '\t']) {
            let part = chunk.trim_end_matches(['\n', '\t']);
            if !part.is_empty() {
                self.type_part(part).await?;
            }
            if chunk.ends_with('\n') {
                self.press("enter", &[]).await?;
            }
            if chunk.ends_with('\t') {
                self.press("tab", &[]).await?;
            }
        }
        Ok(())
    }
}
