use super::*;

#[test]
fn chimes_synthesize_nonempty_bounded_pcm() {
    for chime in [Chime::Wake, Chime::Ready, Chime::Stop] {
        let samples = synthesize_chime(chime, 24_000);
        assert!(samples.len() > 1500);
        assert!(samples.iter().any(|&s| s.abs() > 1000));
        assert!(samples.iter().all(|&s| s.abs() <= 10_000));
    }
}
#[tokio::test]
async fn wake_mic_passes_selected_device_and_falls_back_when_unplugged() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    if std::env::var_os("WATERFALL_FAKE_WAKE_AUDIO").is_none() {
        let dir = tempfile::tempdir()?;
        let pactl = dir.path().join("pactl");
        std::fs::write(
            &pactl,
            r#"#!/bin/sh
case "$*" in
    "--format=json list sources")
        printf '%s' '[{"name":"alsa_input.usb-Mic"}]'
        ;;
    *) exit 1 ;;
esac
"#,
        )?;
        std::fs::set_permissions(&pactl, std::fs::Permissions::from_mode(0o700))?;

        let pacat = dir.path().join("pacat");
        std::fs::write(
            &pacat,
            r#"#!/bin/sh
printf '%s\n' "$*" >> wake-pacat.args
"$CAT" chunk.pcm
"#,
        )?;
        std::fs::set_permissions(&pacat, std::fs::Permissions::from_mode(0o700))?;
        std::fs::write(
            dir.path().join("chunk.pcm"),
            vec![0u8; MIC_CHUNK_SAMPLES * 2],
        )?;

        let status = tokio::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "wake::audio::tests::wake_mic_passes_selected_device_and_falls_back_when_unplugged",
            ])
            .env_clear()
            .env("WATERFALL_FAKE_WAKE_AUDIO", dir.path())
            .env("PATH", dir.path())
            .env(
                "CAT",
                crate::options::executable("cat").context("missing cat")?,
            )
            .current_dir(dir.path())
            .status()
            .await?;
        anyhow::ensure!(status.success(), "isolated wake audio test failed");
        return Ok(());
    }

    let mut selected =
        MicStream::open(Some("alsa_input.usb-Mic"), CancellationToken::new()).await?;
    let mut got_selected = None;
    while let Some(ev) = selected.next_event().await {
        if let MicEvent::Samples(c) = ev {
            got_selected = Some(c.len());
            break;
        }
    }
    assert_eq!(got_selected, Some(MIC_CHUNK_SAMPLES));
    drop(selected);

    let mut fallback =
        MicStream::open(Some("alsa_input.unplugged"), CancellationToken::new()).await?;
    let mut got_fallback = None;
    while let Some(ev) = fallback.next_event().await {
        if let MicEvent::Samples(c) = ev {
            got_fallback = Some(c.len());
            break;
        }
    }
    assert_eq!(got_fallback, Some(MIC_CHUNK_SAMPLES));
    drop(fallback);

    let logged = std::fs::read_to_string("wake-pacat.args")?;
    let lines: Vec<&str> = logged.lines().collect();
    assert_eq!(lines.len(), 2);
    assert!(lines[0].contains("--device=alsa_input.usb-Mic"));
    assert!(!lines[1].contains("--device="));
    Ok(())
}

#[tokio::test]
async fn wake_mic_recovers_with_status_updates_and_resumes_samples() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Stdio;
    use std::time::Duration;

    let dir = tempfile::tempdir()?;
    let script = dir.path().join("fake-pacat.sh");
    let pcm_path = dir.path().join("chunk.pcm");
    let marker = dir.path().join("fail-once");
    let samples: Vec<u8> = (0..MIC_CHUNK_SAMPLES)
        .flat_map(|_| 8_192i16.to_le_bytes())
        .collect();
    std::fs::write(&pcm_path, &samples)?;
    std::fs::write(&marker, "")?;
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nif test -e \"{marker}\"; then rm -f \"{marker}\"; exit 1; fi\nwhile cat \"{pcm}\"; do sleep 0.02; done\n",
            marker = marker.display(),
            pcm = pcm_path.display()
        ),
    )?;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700))?;

    let policy = BackoffPolicy {
        initial_delay: Duration::from_millis(20),
        max_delay: Duration::from_millis(60),
        max_retries: 3,
        stable_reset: Duration::from_secs(5),
    };
    let cancel = CancellationToken::new();
    let script_bg = script.clone();
    let mut mic = MicStream::open_with_spawner(cancel.clone(), policy, move || {
        std::future::ready({
            crate::process::command(&script_bg)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .context("spawning fake wake pacat")
        })
    })
    .await?;

    let mut saw_reconnecting = false;
    let mut saw_recovered_ready = false;
    let mut saw_samples = false;

    tokio::time::timeout(Duration::from_secs(3), async {
        while let Some(ev) = mic.next_event().await {
            match ev {
                MicEvent::Reconnecting(msg) => {
                    assert!(msg.contains("reconnecting"), "{msg}");
                    saw_reconnecting = true;
                }
                MicEvent::Ready { recovered } => {
                    if saw_reconnecting {
                        assert!(recovered);
                        saw_recovered_ready = true;
                    }
                }
                MicEvent::Samples(chunk) => {
                    assert_eq!(chunk.len(), MIC_CHUNK_SAMPLES);
                    assert!((chunk[0] - 0.25).abs() < 0.01);
                    saw_samples = true;
                    if saw_recovered_ready {
                        break;
                    }
                }
                MicEvent::Failed(err) => panic!("unexpected failure: {err}"),
            }
        }
    })
    .await?;

    assert!(saw_reconnecting, "expected non-fatal reconnecting status");
    assert!(saw_recovered_ready, "expected Ready {{ recovered: true }}");
    assert!(saw_samples, "expected audio samples after reconnect");

    cancel.cancel();
    drop(mic);
    Ok(())
}

#[tokio::test]
async fn wake_mic_recovers_after_mid_stream_hotplug_disconnect() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Stdio;
    use std::time::Duration;

    let dir = tempfile::tempdir()?;
    let script = dir.path().join("hotplug-pacat.sh");
    let pcm1_path = dir.path().join("mic1.pcm");
    let pcm2_path = dir.path().join("mic2.pcm");
    let marker = dir.path().join("first-device");
    let mic1: Vec<u8> = (0..MIC_CHUNK_SAMPLES)
        .flat_map(|_| 4_096i16.to_le_bytes())
        .collect();
    let mic2: Vec<u8> = (0..MIC_CHUNK_SAMPLES)
        .flat_map(|_| 12_288i16.to_le_bytes())
        .collect();
    std::fs::write(&pcm1_path, &mic1)?;
    std::fs::write(&pcm2_path, &mic2)?;
    std::fs::write(&marker, "")?;
    // First device emits one chunk then disconnects (EOF), simulating headset unplug;
    // second spawn streams from the replacement device.
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nif test -e \"{marker}\"; then rm -f \"{marker}\"; cat \"{pcm1}\"; exit 0; fi\nwhile cat \"{pcm2}\"; do sleep 0.02; done\n",
            marker = marker.display(),
            pcm1 = pcm1_path.display(),
            pcm2 = pcm2_path.display()
        ),
    )?;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700))?;

    let policy = BackoffPolicy {
        initial_delay: Duration::from_millis(20),
        max_delay: Duration::from_millis(60),
        max_retries: 3,
        stable_reset: Duration::from_secs(5),
    };
    let cancel = CancellationToken::new();
    let script_bg = script.clone();
    let mut mic = MicStream::open_with_spawner(cancel.clone(), policy, move || {
        std::future::ready({
            crate::process::command(&script_bg)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .context("spawning hotplug wake pacat")
        })
    })
    .await?;

    let mut stages = Vec::new();
    tokio::time::timeout(Duration::from_secs(3), async {
        while let Some(ev) = mic.next_event().await {
            match ev {
                MicEvent::Ready { recovered: false } => stages.push("initial_ready"),
                MicEvent::Samples(chunk) if (chunk[0] - 0.125).abs() < 0.01 => {
                    if !stages.contains(&"mic1_samples") {
                        stages.push("mic1_samples");
                    }
                }
                MicEvent::Reconnecting(_) => stages.push("reconnecting"),
                MicEvent::Ready { recovered: true } => stages.push("recovered_ready"),
                MicEvent::Samples(chunk) if (chunk[0] - 0.375).abs() < 0.01 => {
                    stages.push("mic2_samples");
                    break;
                }
                MicEvent::Failed(err) => panic!("unexpected failure: {err}"),
                _ => {}
            }
        }
    })
    .await?;

    assert_eq!(
        stages,
        vec![
            "initial_ready",
            "mic1_samples",
            "reconnecting",
            "recovered_ready",
            "mic2_samples"
        ]
    );
    cancel.cancel();
    drop(mic);
    Ok(())
}

#[tokio::test]
async fn wake_mic_exhausts_bounded_retries_on_permanent_failure() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Stdio;
    use std::time::Duration;

    let dir = tempfile::tempdir()?;
    let script = dir.path().join("always-fail.sh");
    std::fs::write(&script, "#!/bin/sh\nexit 1\n")?;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700))?;

    let policy = BackoffPolicy {
        initial_delay: Duration::from_millis(10),
        max_delay: Duration::from_millis(20),
        max_retries: 2,
        stable_reset: Duration::from_secs(5),
    };
    let cancel = CancellationToken::new();
    let script_bg = script.clone();
    let mut mic = MicStream::open_with_spawner(cancel, policy, move || {
        std::future::ready({
            crate::process::command(&script_bg)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .context("spawning failing wake pacat")
        })
    })
    .await?;

    let mut reconnects = 0usize;
    let mut failure = None;
    tokio::time::timeout(Duration::from_secs(3), async {
        while let Some(ev) = mic.next_event().await {
            match ev {
                MicEvent::Reconnecting(_) => reconnects += 1,
                MicEvent::Failed(msg) => {
                    failure = Some(msg);
                    break;
                }
                _ => {}
            }
        }
    })
    .await?;

    assert_eq!(reconnects, 2);
    assert!(
        failure
            .as_ref()
            .is_some_and(|m| m.to_string().contains("after 2 reconnect attempts")
                && m.is::<std::io::Error>()),
        "unexpected failure: {failure:?}"
    );
    Ok(())
}

#[tokio::test]
async fn wake_mic_cancels_immediately_during_backoff() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    let dir = tempfile::tempdir()?;
    let script = dir.path().join("always-fail.sh");
    std::fs::write(&script, "#!/bin/sh\nexit 1\n")?;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700))?;

    let policy = BackoffPolicy {
        initial_delay: Duration::from_secs(30),
        max_delay: Duration::from_secs(60),
        max_retries: 5,
        stable_reset: Duration::from_secs(5),
    };
    let cancel = CancellationToken::new();
    let script_bg = script.clone();
    let mut mic = MicStream::open_with_spawner(cancel.clone(), policy, move || {
        std::future::ready({
            crate::process::command(&script_bg)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .context("spawning failing wake pacat")
        })
    })
    .await?;

    // Wait until the stream enters its long reconnect backoff.
    let ev = tokio::time::timeout(Duration::from_secs(2), mic.next_event()).await?;
    assert!(matches!(ev, Some(MicEvent::Reconnecting(_))), "{ev:?}");

    let started = Instant::now();
    cancel.cancel();
    let end = tokio::time::timeout(Duration::from_secs(1), mic.next_event()).await?;
    assert!(end.is_none(), "expected clean EOF on cancel, got {end:?}");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "cancellation hung in reconnect backoff"
    );
    Ok(())
}

#[tokio::test]
async fn wake_mic_fails_immediately_when_binary_is_missing() {
    let cancel = CancellationToken::new();
    let res = MicStream::open_with_spawner(cancel, BackoffPolicy::WAKE, || {
        std::future::ready({
            crate::process::command("/nonexistent/waterfall-missing-pacat")
                .spawn()
                .context("spawning missing pacat")
        })
    })
    .await;
    assert!(res.is_err());
}
