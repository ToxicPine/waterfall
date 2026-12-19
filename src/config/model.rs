//! The on-disk schema. An omitted value inherits, while an explicit false,
//! empty string is an override. Resolve defaults only
//! after combining profiles.
use super::{CommandCorner, CommandShortcut};
use crate::{
    audio::validate_device_name,
    options::{BarTheme, Monitors, PortalInputMode, WakeConfig},
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fmt,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    None,
    Xlow,
    #[default]
    Low,
    Medium,
    High,
}

pub(super) trait Layer {
    fn inherit(&mut self, base: &Self);
    fn remove_inherited(&mut self, base: &Self, previous: &Self);
}

impl<T: Clone + PartialEq> Layer for Option<T> {
    fn inherit(&mut self, base: &Self) {
        if self.is_none() {
            self.clone_from(base);
        }
    }

    fn remove_inherited(&mut self, base: &Self, previous: &Self) {
        // Keep an explicit override even when it matches today's system value.
        if self == base && self != previous {
            *self = None;
        }
    }
}

fn is_unset<T: Default + PartialEq>(value: &T) -> bool {
    *value == T::default()
}

// Keep serialization and both layering operations exhaustive as fields are added.
macro_rules! settings_table {
    (pub struct $name:ident { $( $(#[$attr:meta])* $vis:vis $key:ident: $ty:ty, )* }) => {
        #[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
        #[serde(default, deny_unknown_fields)]
        pub struct $name {
            $(
                $(#[$attr])*
                #[serde(skip_serializing_if = "is_unset")]
                $vis $key: $ty,
            )*
        }

        impl Layer for $name {
            fn inherit(&mut self, base: &Self) {
                $(self.$key.inherit(&base.$key);)*
            }

            fn remove_inherited(&mut self, base: &Self, previous: &Self) {
                $(self.$key.remove_inherited(&base.$key, &previous.$key);)*
            }
        }
    };
}

settings_table! {
    pub struct ConfigFile {
        pub command_shortcut: Option<CommandShortcut>,
        pub command_corner: Option<CommandCorner>,
        pub bar_theme: Option<BarTheme>,
        pub mic: Option<bool>,
        pub mic_device: Option<String>,
        pub system_audio: Option<bool>,
        pub overlay: Option<bool>,
        pub ink_text_scale: Option<u16>,
        pub typewriter: Option<bool>,
        pub portal_input: Option<PortalInputMode>,
        pub monitors: Option<Monitors>,
        pub auto_connect: Option<bool>,
        pub play_audio: Option<bool>,
        pub speaker_device: Option<String>,
        pub model: Option<String>,
        pub reasoning_effort: Option<ReasoningEffort>,
        pub fps: Option<f64>,
        pub timeout: Option<f64>,
        pub context: Option<String>,
        pub wake_word: WakeWordTable,
    }
}

settings_table! {
    pub struct WakeWordTable {
        pub enabled: Option<bool>,
        pub start_phrases: Option<Vec<String>>,
        pub stop_phrases: Option<Vec<String>>,
        pub threshold: Option<f64>,
        pub chimes: Option<bool>,
    }
}

/// A static schema key is safe to record even for a private profile.
#[derive(Debug)]
pub(crate) struct InvalidField(pub &'static str);

impl fmt::Display for InvalidField {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Invalid setting {}", self.0)
    }
}

impl ConfigFile {
    pub fn resolved_wake_config(&self) -> WakeConfig {
        let table = &self.wake_word;
        let defaults = WakeConfig::default();
        let phrases = |list: &[String]| list.iter().map(|p| p.trim().to_owned()).collect();
        WakeConfig {
            enabled: table.enabled.unwrap_or(defaults.enabled),
            start_phrases: table
                .start_phrases
                .as_deref()
                .map(phrases)
                .unwrap_or(defaults.start_phrases),
            stop_phrases: table
                .stop_phrases
                .as_deref()
                .map(phrases)
                .unwrap_or(defaults.stop_phrases),
            threshold: table
                .threshold
                .map(|x| x as f32)
                .unwrap_or(defaults.threshold),
            chimes: table.chimes.unwrap_or(defaults.chimes),
        }
    }

    pub fn validate(&self) -> Result<()> {
        // A blank override restores server selection even over a system default.
        if let Some(model) = self.model.as_deref().filter(|s| !s.is_empty())
            && !(model.len() <= 256
                && model.as_bytes()[0].is_ascii_alphanumeric()
                && model
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b)))
        {
            return Err(anyhow::anyhow!("Invalid Skydive model ID")).context(InvalidField("model"));
        }
        if let Some(percent) = self.ink_text_scale
            && !(50..=200).contains(&percent)
        {
            return Err(anyhow::anyhow!(
                "Ink text scale must be between 50 and 200 percent"
            ))
            .context(InvalidField("ink_text_scale"));
        }
        if let Some(fps) = self.fps {
            validate_fps(fps).context(InvalidField("fps"))?;
        }
        if let Some(seconds) = self.timeout {
            validate_timeout(seconds).context(InvalidField("timeout"))?;
        }
        if let Some(monitors) = &self.monitors {
            monitors.validate().context(InvalidField("monitors"))?;
        }
        if let Some(device) = &self.mic_device {
            validate_device_name(device).context(InvalidField("mic_device"))?;
        }
        if let Some(device) = &self.speaker_device {
            validate_device_name(device).context(InvalidField("speaker_device"))?;
        }
        if let Some(threshold) = self.wake_word.threshold {
            // Check at file precision before narrowing for inference.
            if !(0.05..=0.95).contains(&threshold) {
                return Err(anyhow::anyhow!(
                    "Use a wake-word threshold between 0.05 and 0.95"
                ))
                .context(InvalidField("wake_word.threshold"));
            }
        }
        self.resolved_wake_config()
            .validate()
            .context(InvalidField("wake_word"))?;
        Ok(())
    }
}

pub(crate) fn validate_fps(fps: f64) -> Result<()> {
    ensure!(
        fps.is_finite()
            && fps > 0.0
            && fps <= 30.0
            && Duration::try_from_secs_f64(1.0 / fps)
                .is_ok_and(|d| Instant::now().checked_add(d).is_some()),
        "fps must be a positive frame rate up to 30"
    );
    Ok(())
}

pub(crate) fn validate_timeout(seconds: f64) -> Result<()> {
    ensure!(
        Duration::try_from_secs_f64(seconds)
            .is_ok_and(|d| !d.is_zero() && Instant::now().checked_add(d).is_some()),
        "timeout must be a positive, finite duration"
    );
    Ok(())
}
