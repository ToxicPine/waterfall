use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::{
    audio::normalize_device_name,
    config::{ConfigFile, DEFAULT_FPS, Defaults, ReasoningEffort, default_toml_path},
};

pub const DEFAULT_WAKE_PHRASE: &str = "hey waterfall";
pub const DEFAULT_STOP_PHRASE: &str = "stop waterfall";
pub const DEFAULT_WAKE_THRESHOLD: f32 = 0.25;

#[derive(Clone, Debug, PartialEq)]
pub struct WakeConfig {
    pub enabled: bool,
    pub start_phrases: Vec<String>,
    pub stop_phrases: Vec<String>,
    pub threshold: f32,
    pub chimes: bool,
}

impl Default for WakeConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            start_phrases: vec![DEFAULT_WAKE_PHRASE.to_owned()],
            stop_phrases: vec![DEFAULT_STOP_PHRASE.to_owned()],
            threshold: DEFAULT_WAKE_THRESHOLD,
            chimes: true,
        }
    }
}

impl WakeConfig {
    pub fn primary_start_phrase(&self) -> &str {
        self.start_phrases
            .first()
            .map(String::as_str)
            .unwrap_or(DEFAULT_WAKE_PHRASE)
    }

    pub fn primary_stop_phrase(&self) -> &str {
        self.stop_phrases
            .first()
            .map(String::as_str)
            .unwrap_or(DEFAULT_STOP_PHRASE)
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.threshold.is_finite() && (0.05..=0.95).contains(&self.threshold),
            "Use a wake-word threshold between 0.05 and 0.95"
        );
        ensure!(
            !self.start_phrases.is_empty() && self.start_phrases.len() <= 16,
            "Configure between 1 and 16 wake start phrases"
        );
        ensure!(
            self.stop_phrases.len() <= 16,
            "Configure at most 16 wake stop phrases"
        );
        for phrase in self.start_phrases.iter().chain(&self.stop_phrases) {
            let trimmed = phrase.trim();
            ensure!(
                !trimmed.is_empty()
                    && trimmed.len() <= 120
                    && !trimmed.chars().any(char::is_control),
                "Wake phrases must be non-empty single-line text up to 120 characters"
            );
        }
        Ok(())
    }
}

/// Which monitors a desktop session shares.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Monitors {
    /// The monitor focused when the session starts.
    #[default]
    Focused,
    /// The primary monitor, falling back to the focused output.
    Primary,
    /// Every active monitor, combined in its physical layout.
    All,
    /// A specific monitor selected by 1-based index, device/output name, or friendly name.
    Select(String),
}

impl Monitors {
    pub fn validate(&self) -> Result<()> {
        if let Self::Select(selector) = self {
            let trimmed = selector.trim();
            ensure!(
                !trimmed.is_empty()
                    && trimmed.chars().count() <= 128
                    && !trimmed.chars().any(char::is_control),
                "Monitor selector must be non-empty single-line text up to 128 characters"
            );
        }
        Ok(())
    }

    pub fn is_primary_or_focused(&self) -> bool {
        matches!(self, Self::Focused | Self::Primary)
    }
}

impl std::fmt::Display for Monitors {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Focused => f.write_str("focused"),
            Self::Primary => f.write_str("primary"),
            Self::All => f.write_str("all"),
            Self::Select(name) => f.write_str(name),
        }
    }
}

impl std::str::FromStr for Monitors {
    type Err = anyhow::Error;

    fn from_str(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        ensure!(
            !trimmed.is_empty()
                && trimmed.chars().count() <= 128
                && !trimmed.chars().any(char::is_control),
            "Monitor selector must be non-empty single-line text up to 128 characters"
        );
        if trimmed.eq_ignore_ascii_case("focused") {
            Ok(Self::Focused)
        } else if trimmed.eq_ignore_ascii_case("primary") {
            Ok(Self::Primary)
        } else if trimmed.eq_ignore_ascii_case("all") {
            Ok(Self::All)
        } else {
            Ok(Self::Select(trimmed.to_owned()))
        }
    }
}

impl Serialize for Monitors {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for Monitors {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        raw.parse().map_err(serde::de::Error::custom)
    }
}

/// Input transport for GNOME and KDE XDG Desktop Portal sessions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PortalInputMode {
    /// Prefer EIS (libei) and reopen the portal session for D-Bus if EIS is unusable.
    #[default]
    Auto,
    /// Require EIS (libei).
    Eis,
    /// Use RemoteDesktop D-Bus Notify* calls without connecting to EIS.
    Dbus,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BarTheme {
    #[default]
    Light,
    Dark,
}

/// Options frozen for a connection. The desktop takes a fresh snapshot on start.
#[derive(Clone, Debug, Default)]
pub struct Options {
    pub config: Option<PathBuf>,
    pub account: Option<String>,
    pub accounts: crate::auth::Accounts,
    pub allow_multiple: bool,
    pub trace: Option<PathBuf>,
    pub idle_timeout: Option<u32>,
    pub share_shortcuts: bool,
    pub loaded_config: ConfigFile,
    defaults: Defaults,
    pub(crate) session_mic: Option<bool>,
    pub(crate) session_context: Option<String>,
}

impl Options {
    pub fn load_config(&mut self) -> Result<()> {
        if self.config.is_none() {
            self.defaults = Defaults::discover()?;
        }
        let path = self.config.clone().or_else(default_toml_path);
        let user = match &path {
            Some(p) if self.config.is_some() || p.try_exists()? => Some(p.as_path()),
            _ => None,
        };
        self.loaded_config = self.defaults.load(user)?;
        Ok(())
    }

    pub(crate) fn save_preferences(&self, config: &ConfigFile) -> Result<ConfigFile> {
        let path = self
            .config
            .clone()
            .or_else(default_toml_path)
            .context("Could not determine configuration directory")?;
        let previous = path.try_exists()?.then_some(path.as_path());
        self.defaults.save(config, previous, &path)
    }

    pub fn mic(&self) -> bool {
        self.session_mic
            .unwrap_or_else(|| self.loaded_config.mic.unwrap_or_else(default_mic_available))
    }

    pub fn mic_device(&self) -> Option<String> {
        normalize_device_name(self.loaded_config.mic_device.as_deref())
    }

    pub fn speaker_device(&self) -> Option<String> {
        normalize_device_name(self.loaded_config.speaker_device.as_deref())
    }

    pub fn system_audio(&self) -> bool {
        self.loaded_config.system_audio.unwrap_or(false)
    }

    pub fn play_audio(&self) -> bool {
        self.loaded_config.play_audio.unwrap_or(false)
    }

    pub fn overlay(&self) -> bool {
        self.loaded_config.overlay.unwrap_or(true)
    }

    pub fn monitors(&self) -> Monitors {
        self.loaded_config.monitors.clone().unwrap_or_default()
    }

    pub fn portal_input(&self) -> PortalInputMode {
        self.loaded_config.portal_input.unwrap_or_default()
    }

    pub fn typewriter_enabled(&self) -> bool {
        self.loaded_config.typewriter.unwrap_or(false)
    }

    pub fn wake_word_enabled(&self) -> bool {
        self.loaded_config.wake_word.enabled.unwrap_or_default()
    }

    pub fn wake_config(&self) -> WakeConfig {
        let mut wake = self.loaded_config.resolved_wake_config();
        wake.enabled = self.wake_word_enabled();
        wake
    }

    pub fn reasoning_effort(&self) -> ReasoningEffort {
        self.loaded_config.reasoning_effort.unwrap_or_default()
    }
    pub fn fps(&self) -> f64 {
        self.loaded_config.fps.unwrap_or(DEFAULT_FPS)
    }
    pub fn limit(&self) -> Option<Duration> {
        self.loaded_config.timeout.map(Duration::from_secs_f64)
    }
    pub fn context(&self) -> Option<&str> {
        self.loaded_config.context.as_deref()
    }
    pub fn session_context(&self) -> Option<&str> {
        self.session_context
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }
}

pub(crate) fn default_mic_available() -> bool {
    executable("pacat").is_some()
}

fn executable_in(name: &str, search_path: &[PathBuf]) -> Option<PathBuf> {
    search_path.iter().map(|dir| dir.join(name)).find(|path| {
        path.metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    })
}

pub fn executable(name: &str) -> Option<PathBuf> {
    executable_in(name, &crate::environment::get().search_path)
}

pub fn ydotool_socket() -> Option<PathBuf> {
    let path = crate::environment::get()
        .ydotool_socket
        .as_deref()
        .unwrap_or_else(|| Path::new("/run/ydotoold/socket"));
    // Check reachability without injecting input. A stale socket path alone
    // says nothing about whether ydotoold is accepting commands.
    std::os::unix::net::UnixDatagram::unbound()
        .ok()?
        .connect(path)
        .ok()?;
    Some(path.to_owned())
}

#[cfg(test)]
mod tests;
