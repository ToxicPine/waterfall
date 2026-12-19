//! Exercise the real executable boundaries with no host credentials or display.
use std::{
    io::Write,
    process::{Command, Stdio},
};

#[test]
fn every_binary_validates_environment_before_starting_workers() {
    for binary in [
        env!("CARGO_BIN_EXE_waterfall"),
        env!("CARGO_BIN_EXE_waterfall-rtc"),
        env!("CARGO_BIN_EXE_waterfall-wayland"),
    ] {
        let result = Command::new(binary)
            .env_clear()
            .env("WATERFALL_ACCESS_TOKEN", "private_value\ninvalid")
            .arg("--probe")
            .output()
            .unwrap();
        let stderr = String::from_utf8(result.stderr).unwrap();
        assert!(!result.status.success());
        assert!(stderr.contains("WATERFALL_ACCESS_TOKEN"), "{binary}");
        assert!(!stderr.contains("private_value"));
        assert!(result.stdout.is_empty());
    }
}

#[test]
fn malformed_media_config_returns_one_fatal_event() -> anyhow::Result<()> {
    let mut worker = Command::new(env!("CARGO_BIN_EXE_waterfall-rtc"))
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    worker.stdin.take().unwrap().write_all(b"\0\0\0\x01{")?;
    let output = worker.wait_with_output()?;
    assert!(!output.status.success());
    let event: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(event["kind"], "fatal");
    assert!(
        event["message"]
            .as_str()
            .unwrap()
            .contains("media configuration")
    );
    assert!(output.stderr.is_empty());
    Ok(())
}

#[test]
fn incomplete_wake_setup_never_opens_the_microphone_or_connects() -> anyhow::Result<()> {
    use std::{fs, os::unix::fs::PermissionsExt};
    let home = tempfile::tempdir()?;
    let mic = home.path().join("pacat");
    fs::write(&mic, "#!/bin/sh\n: > \"$HOME/opened\"\nexit 1\n")?;
    fs::set_permissions(&mic, fs::Permissions::from_mode(0o755))?;
    if std::env::var_os("WATERFALL_TEST_WAKE").is_some() {
        waterfall::environment::initialize()?;
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let config = waterfall::options::WakeConfig {
            enabled: true,
            ..Default::default()
        };
        let result = waterfall::wake::WakeHandle::start(
            config,
            None,
            waterfall::wake::WakePhase::Standby,
            tx,
        );
        let message = result.err().expect("missing decoder").to_string();
        assert!(message.contains("WATERFALL_WAKE_DECODER"), "{message}");
        assert!(!message.contains("private-name"));
        return Ok(());
    }
    let status = Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "incomplete_wake_setup_never_opens_the_microphone_or_connects",
        ])
        .env_clear()
        .env("WATERFALL_TEST_WAKE", "1")
        .env("HOME", home.path())
        .env("PATH", home.path())
        .env("WATERFALL_WAKE_ENCODER", home.path().join("private-name"))
        .status()?;
    assert!(status.success());
    assert!(!home.path().join("opened").exists());
    assert!(!home.path().join(".local").exists());
    Ok(())
}

#[test]
fn check_config_uses_the_application_model_without_desktop_or_account_access() -> anyhow::Result<()>
{
    let home = tempfile::tempdir()?;
    let file = home.path().join("settings.toml");
    let check = |content: &str| -> anyhow::Result<_> {
        std::fs::write(&file, content)?;
        Ok(Command::new(env!("CARGO_BIN_EXE_waterfall"))
            .env_clear()
            .env("HOME", home.path())
            .arg("--check-config")
            .arg(&file)
            .output()?)
    };
    assert!(
        check("fps = 15\nwake_word.enabled = true")?
            .status
            .success()
    );
    for (source, key) in [
        ("hyprland_bindings = true", "hyprland_bindings"),
        ("wake_word.chime = true", "chime"),
        ("reasoning_effort = 'extreme'", "reasoning_effort"),
    ] {
        let result = check(source)?;
        assert!(!result.status.success());
        let error = String::from_utf8(result.stderr)?;
        assert!(
            error.contains(key) && error.contains("settings.toml"),
            "{error}"
        );
    }
    assert!(!home.path().join(".local").exists());
    Ok(())
}

#[test]
fn configuration_validation_is_offline_and_exclusive() -> anyhow::Result<()> {
    let mut check = Command::new(env!("CARGO_BIN_EXE_waterfall"));
    check
        .env_clear()
        .args(["--check-config", "examples/hyprland.toml"]);
    let output = check.output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stdout.is_empty());
    let conflict = check.arg("--probe").output()?;
    assert_eq!(conflict.status.code(), Some(2));
    Ok(())
}

#[test]
fn missing_wayland_display_reports_a_single_worker_failure() -> anyhow::Result<()> {
    let result = Command::new(env!("CARGO_BIN_EXE_waterfall-wayland"))
        .env_clear()
        .output()?;
    assert!(!result.status.success());
    assert!(result.stderr.is_empty());
    let reply: waterfall::backend::wayland::InputReply = serde_json::from_slice(&result.stdout)?;
    assert!(
        matches!(reply, waterfall::backend::wayland::InputReply::Failed(message) if message.contains("Wayland display"))
    );
    Ok(())
}
