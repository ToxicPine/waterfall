//! System settings are a read-only base. Only the user's overrides belong in
//! their config file, so a later system update can still change other defaults.
use super::{CONFIG_TOML_NAME, ConfigFile, model::Layer};
use anyhow::{Context, Result};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Clone, Debug, Default)]
pub(crate) struct Defaults(Option<Arc<ConfigFile>>);

impl Defaults {
    pub fn discover() -> Result<Self> {
        Self::from_dirs(crate::environment::get().config_dirs.iter().cloned())
    }

    fn from_dirs(dirs: impl IntoIterator<Item = PathBuf>) -> Result<Self> {
        for dir in dirs.into_iter().filter(|dir| dir.is_absolute()) {
            let path = dir.join("waterfall").join(CONFIG_TOML_NAME);
            if path
                .try_exists()
                .with_context(|| format!("Checking {}", path.display()))?
            {
                return Ok(Self(Some(Arc::new(ConfigFile::load_from_path(&path)?))));
            }
        }
        Ok(Self::default())
    }

    fn overrides(user: Option<&Path>) -> Result<ConfigFile> {
        Ok(user
            .map(ConfigFile::load_from_path)
            .transpose()?
            .unwrap_or_default())
    }

    pub fn load(&self, user: Option<&Path>) -> Result<ConfigFile> {
        let mut profile = Self::overrides(user)?;
        if let Some(base) = &self.0 {
            profile.inherit(base);
            profile
                .validate()
                .context("Combining system and user settings")?;
        }
        Ok(profile)
    }

    pub fn save(
        &self,
        config: &ConfigFile,
        user: Option<&Path>,
        path: &Path,
    ) -> Result<ConfigFile> {
        let Some(base) = &self.0 else {
            config.save_to_path(path)?;
            return Ok(config.clone());
        };
        let previous = Self::overrides(user)?;
        let mut overrides = config.clone();
        overrides.remove_inherited(base, &previous);
        let mut effective = overrides.clone();
        effective.inherit(base);
        effective
            .validate()
            .context("Combining system and user settings")?;
        overrides.save_to_path(path)?;
        Ok(effective)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CommandCorner;
    use std::fs;

    fn system(dir: &Path, text: &str) -> Result<Defaults> {
        let path = dir.join("waterfall/config.toml");
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(path, text)?;
        Defaults::from_dirs([dir.to_owned()])
    }

    #[test]
    fn edits_preserve_explicit_overrides_and_follow_new_system_defaults() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let user = dir.path().join("user/config.toml");
        let defaults = system(
            dir.path(),
            r#"
            mic = false
            fps = 15
            command_corner = "top-right"
            [wake_word]
            start_phrases = ["hello"]
        "#,
        )?;
        let first = defaults.load(None)?;
        assert_eq!(first.command_corner, Some(CommandCorner::TopRight));
        fs::create_dir_all(user.parent().unwrap())?;
        fs::write(&user, "mic = false\n[wake_word]\nenabled = false\n")?;
        let mut edited = defaults.load(Some(&user))?;
        assert_eq!(edited.mic, Some(false));
        assert_eq!(edited.resolved_wake_config().start_phrases, ["hello"]);
        edited.wake_word.chimes = Some(false);
        let saved = defaults.save(&edited, Some(&user), &user)?;
        assert_eq!(saved, edited);
        assert_eq!(defaults.load(Some(&user))?, edited);
        let text = fs::read_to_string(&user)?;
        assert!(!text.contains("command_corner"));
        let next = system(dir.path(), "mic = true\nfps = 20\n")?;
        let updated = next.load(Some(&user))?;
        assert_eq!(updated.fps, Some(20.0));
        assert_eq!(updated.mic, Some(false));
        assert_eq!(updated.wake_word.chimes, Some(false));
        Ok(())
    }

    #[test]
    fn nested_edits_save_only_the_fields_that_changed() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let defaults = system(dir.path(), "[wake_word]\nthreshold = 0.45")?;
        let user = dir.path().join("user.toml");
        fs::write(&user, "wake_word.enabled = true")?;
        let mut edited = defaults.load(Some(&user))?;
        assert_eq!(edited.wake_word.threshold, Some(0.45));
        edited.wake_word.chimes = Some(false);
        defaults.save(&edited, Some(&user), &user)?;
        let patch = ConfigFile::load_from_path(&user)?;
        assert_eq!(patch.wake_word.enabled, Some(true));
        assert_eq!(patch.wake_word.threshold, None);
        assert_eq!(patch.wake_word.chimes, Some(false));
        Ok(())
    }

    #[test]
    fn first_system_file_wins_and_invalid_files_fail_closed() -> Result<()> {
        let a = tempfile::tempdir()?;
        let b = tempfile::tempdir()?;
        let load = || {
            Defaults::from_dirs([
                PathBuf::from("relative"),
                a.path().to_owned(),
                b.path().to_owned(),
            ])
        };
        system(b.path(), "fps = 12")?;
        assert_eq!(load()?.load(None)?.fps, Some(12.0));
        system(a.path(), "fps = 5")?;
        assert_eq!(load()?.load(None)?.fps, Some(5.0));
        assert!(system(a.path(), "fps = 999").is_err());
        assert!(load().is_err());
        Ok(())
    }
}
