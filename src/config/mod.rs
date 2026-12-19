//! TOML settings, atomic persistence and XDG paths.
mod defaults;
mod model;
pub(crate) use defaults::Defaults;
pub(crate) use model::InvalidField;
pub use model::{ConfigFile, ReasoningEffort, WakeWordTable};

use std::{
    io::Write,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

pub const CONFIG_TOML_NAME: &str = "config.toml";
pub const DEFAULT_FPS: f64 = 10.0;
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CommandCorner {
    #[default]
    BottomRight,
    BottomLeft,
    TopRight,
    TopLeft,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CommandShortcut {
    #[default]
    SuperShiftK,
    SuperShiftReturn,
    CtrlAltK,
    Disabled,
}
impl CommandShortcut {
    pub const ALL: [Self; 4] = [
        Self::SuperShiftK,
        Self::SuperShiftReturn,
        Self::CtrlAltK,
        Self::Disabled,
    ];
    pub fn accelerator(self) -> &'static str {
        match self {
            Self::SuperShiftK => "<Super><Shift>k",
            Self::SuperShiftReturn => "<Super><Shift>Return",
            Self::CtrlAltK => "<Control><Alt>k",
            Self::Disabled => "",
        }
    }
}

impl ConfigFile {
    pub fn parse_str(content: &str, path: &Path) -> Result<Self> {
        let config = toml::from_str::<Self>(content)
            .with_context(|| format!("Parsing TOML config {}", path.display()))?;
        config
            .validate()
            .with_context(|| format!("Invalid settings in {}", path.display()))?;
        Ok(config)
    }

    pub fn load_from_path(path: &Path) -> Result<Self> {
        let content =
            std::fs::read_to_string(path).with_context(|| format!("Reading {}", path.display()))?;
        Self::parse_str(&content, path)
    }

    pub fn to_toml(&self) -> Result<String> {
        self.validate()?;
        toml::to_string_pretty(self).context("Serializing TOML settings")
    }

    pub fn save_to_path(&self, path: &Path) -> Result<()> {
        write_atomic(path, &self.to_toml()?)
    }
}

pub(crate) fn write_atomic(path: &Path, rendered: &str) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)
        .with_context(|| format!("Creating config directory {}", parent.display()))?;
    let mut temp = NamedTempFile::new_in(parent)
        .with_context(|| format!("Creating temporary file in {}", parent.display()))?;
    temp.write_all(rendered.as_bytes())
        .with_context(|| format!("Writing {}", path.display()))?;
    temp.as_file()
        .sync_all()
        .with_context(|| format!("Syncing {}", path.display()))?;
    temp.persist(path)
        .map_err(|e| e.error)
        .with_context(|| format!("Replacing {}", path.display()))?;
    Ok(())
}

pub fn default_config_dir() -> Option<PathBuf> {
    crate::environment::get().config_home.clone()
}

/// Directory for per-user state files (`$XDG_STATE_HOME/waterfall`).
pub fn default_state_dir() -> Option<PathBuf> {
    crate::environment::get()
        .state_home
        .as_ref()
        .map(|dir| dir.join("waterfall"))
}

pub fn default_toml_path() -> Option<PathBuf> {
    default_config_dir().map(|dir| dir.join("waterfall").join(CONFIG_TOML_NAME))
}

pub fn display_path(path: &Path) -> String {
    if let Some(home) = &crate::environment::get().home
        && let Ok(rel) = path.strip_prefix(home)
    {
        return format!("~/{}", rel.display());
    }
    path.display().to_string()
}

#[cfg(test)]
mod tests;
