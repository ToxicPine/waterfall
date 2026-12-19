use super::*;

#[test]
fn ink_text_animates_unless_explicitly_disabled() -> Result<()> {
    let mut opts = Options::default();
    assert!(opts.typewriter_enabled());
    opts.loaded_config = toml::from_str("typewriter = false")?;
    assert!(!opts.typewriter_enabled());
    Ok(())
}

#[test]
fn explicit_profile_is_required_and_session_overrides_stay_private() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("settings.toml");
    let mut opts = Options {
        config: Some(path.clone()),
        ..Default::default()
    };
    assert!(opts.load_config().is_err());
    std::fs::write(
        &path,
        "context='permanent'\nmic=false\nmonitors='DP-1'\ntimeout=60\n",
    )?;
    opts.load_config()?;
    opts.session_context = Some(" temporary ".into());
    opts.idle_timeout = Some(10);
    assert_eq!(opts.context(), Some("permanent"));
    assert_eq!(opts.session_context(), Some("temporary"));
    assert_eq!(opts.limit(), Some(Duration::from_secs(60)));
    assert_eq!(opts.monitors(), Monitors::Select("DP-1".into()));
    let mut edited = opts.loaded_config.clone();
    edited.fps = Some(20.0);
    opts.save_preferences(&edited)?;
    assert_eq!(ConfigFile::load_from_path(&path)?, edited);
    assert!(!opts.mic());
    Ok(())
}

#[test]
fn monitor_names_and_keywords_round_trip() -> Result<()> {
    for name in ["primary", "focused", "all", "HDMI-A-1", "Laptop display"] {
        assert_eq!(name.parse::<Monitors>()?.to_string(), name);
    }
    for invalid in ["  ", "DP\n1", &"a".repeat(129)] {
        assert!(invalid.parse::<Monitors>().is_err());
    }
    Ok(())
}
