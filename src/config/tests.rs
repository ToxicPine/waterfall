use super::*;
use crate::options::{BarTheme, Monitors, PortalInputMode};

#[test]
fn toml_round_trips_all_settings() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut cfg = ConfigFile {
        command_shortcut: None,
        command_corner: Some(CommandCorner::TopLeft),
        bar_theme: Some(BarTheme::Dark),
        mic: Some(true),
        mic_device: Some("alsa_input.usb-Blue_Yeti-00.mono-fallback".into()),
        system_audio: Some(true),
        overlay: Some(false),
        ink_text_scale: Some(125),
        typewriter: Some(true),
        portal_input: Some(PortalInputMode::Dbus),
        monitors: Some(Monitors::All),
        auto_connect: Some(true),
        play_audio: Some(true),
        speaker_device: Some("alsa_output.pci-0000_00_1f.3.analog-stereo".into()),
        model: Some("test-model:2".into()),
        reasoning_effort: Some(ReasoningEffort::Medium),
        fps: Some(15.0),
        timeout: Some(120.0),
        context: Some("Be brief.".into()),
        wake_word: Default::default(),
    };
    cfg.wake_word = crate::config::WakeWordTable {
        enabled: Some(true),
        start_phrases: Some(vec!["hey waterfall".into(), "ok waterfall".into()]),
        stop_phrases: Some(vec!["stop waterfall".into()]),
        threshold: Some(0.35),
        chimes: Some(false),
    };
    let toml_path = dir.path().join("config.toml");
    cfg.save_to_path(&toml_path)?;
    let raw_toml = std::fs::read_to_string(&toml_path)?;
    assert!(raw_toml.contains("bar_theme = \"dark\""));
    assert!(raw_toml.contains("mic_device = \"alsa_input.usb-Blue_Yeti-00.mono-fallback\""));
    assert!(raw_toml.contains("speaker_device = \"alsa_output.pci-0000_00_1f.3.analog-stereo\""));
    assert!(raw_toml.contains("portal_input = \"dbus\""));
    assert!(raw_toml.contains("monitors = \"all\""));
    assert!(raw_toml.contains("threshold = 0.35"));
    let loaded_toml = ConfigFile::load_from_path(&toml_path)?;
    assert_eq!(loaded_toml, cfg);

    Ok(())
}

#[test]
fn invalid_config_values_are_rejected() {
    assert!(
        ConfigFile::parse_str("reasoning_effort = 'extreme'", Path::new("config.toml")).is_err()
    );

    let bad_fps = ConfigFile {
        fps: Some(0.0),
        ..Default::default()
    };
    assert!(bad_fps.validate().is_err());

    let bad_timeout = ConfigFile {
        timeout: Some(-5.0),
        ..Default::default()
    };
    assert!(bad_timeout.validate().is_err());

    let bad_mic_device = ConfigFile {
        mic_device: Some("bad\ndevice".into()),
        ..Default::default()
    };
    assert!(bad_mic_device.validate().is_err());

    let bad_speaker_device = ConfigFile {
        speaker_device: Some("bad\0speaker".into()),
        ..Default::default()
    };
    assert!(bad_speaker_device.validate().is_err());
}

#[test]
fn settings_accept_only_the_toml_schema() {
    for text in [r#"{"mic":false}"#, "unknown = true"] {
        assert!(ConfigFile::parse_str(text, Path::new("profile")).is_err());
    }
}

#[test]
fn malformed_tables_report_the_offending_field_and_source_location() {
    for (text, key) in [
        ("[wake_word]\nchime = true", "chime"),
        ("[wake_word]\nthreshold = 'quiet'", "threshold"),
    ] {
        let err = ConfigFile::parse_str(text, Path::new("config.toml")).unwrap_err();
        let parse = err.downcast_ref::<toml::de::Error>().unwrap();
        assert!(parse.span().is_some(), "{parse}");
        assert!(parse.to_string().contains(key), "{parse}");
    }
}

#[test]
fn semantic_validation_runs_before_replacing_the_profile() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("config.toml");
    std::fs::write(&file, "fps = 15")?;
    let mut profile = ConfigFile::load_from_path(&file)?;
    profile.fps = Some(0.0);
    assert!(profile.save_to_path(&file).is_err());
    assert_eq!(std::fs::read_to_string(file)?, "fps = 15");
    Ok(())
}

#[test]
fn semantic_errors_identify_a_static_key_without_including_profile_text() {
    for (source, key) in [
        ("fps = nan", "fps"),
        ("timeout = inf", "timeout"),
        ("wake_word.threshold = 0.95000000001", "wake_word.threshold"),
        (r#"speaker_device = "bad\nname""#, "speaker_device"),
    ] {
        let source = format!("context = 'private instructions'\n{source}");
        let error = ConfigFile::parse_str(&source, Path::new("config.toml")).unwrap_err();
        assert_eq!(
            error.downcast_ref::<InvalidField>().map(|f| f.0),
            Some(key),
            "{error:#}"
        );
        assert!(!format!("{error:#}").contains("private instructions"));
    }
}

#[test]
fn model_accepts_only_bounded_ids_or_an_empty_override() {
    for (id, valid) in [
        ("", true),
        ("a.b_c-d:1", true),
        ("-bad", false),
        ("a b", false),
        ("a/b", false),
        (&"a".repeat(256), true),
        (&"a".repeat(257), false),
    ] {
        let cfg = ConfigFile {
            model: Some(id.into()),
            ..Default::default()
        };
        assert_eq!(cfg.validate().is_ok(), valid);
    }
}

#[test]
fn ink_text_scale_is_a_bounded_percentage() {
    for percent in [0, 49, 50, 100, 200, 201] {
        let cfg = ConfigFile {
            ink_text_scale: Some(percent),
            ..Default::default()
        };
        assert_eq!(cfg.validate().is_ok(), (50..=200).contains(&percent));
    }
}
