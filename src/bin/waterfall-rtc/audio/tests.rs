use super::*;
use crate::rtc_api;
use anyhow::ensure;
use webrtc::api::setting_engine::SettingEngine;

#[test]
fn idle_timeout_filters_short_bursts_and_throttles_continuous_speech() {
    let mut activity = VoiceActivity::default();
    for voiced in [true, true, true, false, true, true, true] {
        assert!(!activity.push(voiced));
    }
    assert!(activity.push(true));
    for _ in 0..24 {
        assert!(!activity.push(true));
    }
    assert!(activity.push(true));
    for _ in 0..100 {
        assert!(!activity.push(false));
    }
}

async fn gather(
    pc: &RTCPeerConnection,
    sdp: RTCSessionDescription,
) -> Result<RTCSessionDescription> {
    let mut done = pc.gathering_complete_promise().await;
    pc.set_local_description(sdp).await?;
    done.recv().await;
    pc.local_description().await.context("missing loopback SDP")
}

#[tokio::test]
async fn isolates_microphone_and_output_monitor_over_webrtc() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    // Run with a private PATH so the test can never open the host microphone.
    if std::env::var_os("WATERFALL_FAKE_PACAT").is_none() {
        let dir = tempfile::tempdir()?;
        let pacat = dir.path().join("pacat");
        std::fs::write(
            &pacat,
            r#"#!/bin/sh
case "$*" in
    *--playback*)
        if test -e "stop-playback"; then exit 1; fi
        if test -e "fail-once-playback"; then
            "$RM" -f "fail-once-playback"
            exit 1
        fi
        exec "$CAT" > playback.raw
        ;;
    *--device=@DEFAULT_MONITOR@*) source=speaker ;;
    *--record*) source=mic ;;
    *) exit 1 ;;
esac
if test -e "stop-$source"; then exit 1; fi
if test -e "fail-once-$source"; then
    "$RM" -f "fail-once-$source"
    exit 1
fi
if test -e "idle-$source"; then exec "$SLEEP" 10; fi
# Each chunk is 100 ms. Keep the bounded capture queue fed under load.
while "$CAT" "$source.pcm"; do "$SLEEP" 0.060; done
"#,
        )?;
        std::fs::set_permissions(pacat, std::fs::Permissions::from_mode(0o700))?;
        // Use whole cycles per Opus frame so scheduler jitter cannot shift phase.
        for (name, hz) in [("mic.pcm", 450.0), ("speaker.pcm", 1350.0)] {
            let samples: Vec<u8> = (0..4_800)
                .flat_map(|i| {
                    let phase = std::f64::consts::TAU * hz * f64::from(i) / 48_000.0;
                    ((phase.sin() * 12_000.0) as i16).to_le_bytes()
                })
                .collect();
            std::fs::write(dir.path().join(name), samples)?;
        }
        let status = Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "audio::tests::isolates_microphone_and_output_monitor_over_webrtc",
            ])
            .env_clear()
            .env("WATERFALL_FAKE_PACAT", dir.path())
            .env("PATH", dir.path())
            .env(
                "CAT",
                waterfall::options::executable("cat").context("missing cat")?,
            )
            .env(
                "RM",
                waterfall::options::executable("rm").context("missing rm")?,
            )
            .env(
                "SLEEP",
                waterfall::options::executable("sleep").context("missing sleep")?,
            )
            .current_dir(dir.path())
            .status()
            .await?;
        ensure!(status.success(), "isolated audio test failed");
        return Ok(());
    }
    assert_eq!(
        std::env::var("PATH")?,
        std::env::var("WATERFALL_FAKE_PACAT")?
    );
    for (mic, system) in [(false, false), (true, false), (false, true)] {
        let opts: Options = serde_json::from_value(json!({"mic":mic, "system_audio":system}))?;
        let mut sources = Source::select(&opts);
        assert_eq!(sources.len(), 1);
        let pcm = time::timeout(Duration::from_secs(8), round_trip(sources.remove(0))).await??;
        check_tones(&pcm, mic, system);
    }
    time::timeout(Duration::from_secs(8), simultaneous_inputs()).await??;
    std::fs::write("idle-mic", "")?;
    let pcm = time::timeout(Duration::from_secs(3), round_trip(Source::MicPriority)).await??;
    assert!(peak(&pcm) > 5000, "idle microphone blocked playback");
    std::fs::write("idle-speaker", "")?;
    let pcm = time::timeout(Duration::from_secs(3), round_trip(Source::Monitor)).await??;
    assert!(peak(&pcm) < 100, "idle monitor should send silence");
    let _ = std::fs::remove_file("idle-speaker");

    // Transient capture disconnect: emits silence while reconnecting, then recovers.
    let fast_policy = BackoffPolicy {
        initial_delay: Duration::from_millis(30),
        max_delay: Duration::from_millis(60),
        max_retries: 3,
        stable_reset: Duration::from_secs(5),
    };
    std::fs::write("fail-once-speaker", "")?;
    {
        let cancel = CancellationToken::new();
        let mut readers = JoinSet::new();
        let mut capture = PulseCapture::start(
            PulseStream::Monitor,
            None,
            fast_policy,
            cancel.clone(),
            &mut readers,
        )
        .await?;
        // During reconnect backoff, frame() returns silence instead of failing.
        let initial = capture.frame()?;
        assert_eq!(initial, [0; FRAME]);
        let mut recovered_peak = 0u64;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            let pcm = capture.frame()?;
            recovered_peak = recovered_peak.max(peak(&pcm));
            if recovered_peak > 5000 {
                break;
            }
            time::sleep(PERIOD).await;
        }
        assert!(
            recovered_peak > 5000,
            "expected monitor capture to recover after transient exit (peak={recovered_peak})"
        );
        cancel.cancel();
        readers.shutdown().await;
    }

    // Permanent capture failure: sends silence during retries, then exhausts with error.
    std::fs::write("stop-speaker", "")?;
    let (sender, receiver, opus) = loopback_peers().await?;
    let track = add_track(&sender, opus, "audio", RTCRtpTransceiverDirection::Sendrecv).await?;
    connect(&sender, &receiver).await?;
    let stats = Arc::new(Stats::default());
    let cancel = CancellationToken::new();
    let error = time::timeout(
        Duration::from_secs(3),
        Source::Monitor.transmit_with_policy(
            track,
            stats.clone(),
            Arc::default(),
            None,
            cancel,
            fast_policy,
        ),
    )
    .await?
    .unwrap_err();
    assert!(
        error.to_string().contains("Monitor capture stopped"),
        "{error}"
    );
    assert!(
        stats.sent.load(Relaxed) > 0,
        "expected silence frames to be sent while retrying before failing"
    );
    assert_eq!(
        stats.outgoing_peak.load(Relaxed),
        0,
        "expected only silence during reconnect backoff"
    );
    sender.close().await?;
    receiver.close().await?;

    // Immediate cancellation mid-backoff must not hang waiting for a long retry delay.
    {
        let slow_policy = BackoffPolicy {
            initial_delay: Duration::from_secs(30),
            max_delay: Duration::from_secs(60),
            max_retries: 4,
            stable_reset: Duration::from_secs(5),
        };
        let cancel = CancellationToken::new();
        let mut readers = JoinSet::new();
        let _capture = PulseCapture::start(
            PulseStream::Monitor,
            None,
            slow_policy,
            cancel.clone(),
            &mut readers,
        )
        .await?;
        time::sleep(Duration::from_millis(40)).await;
        let started = Instant::now();
        cancel.cancel();
        time::timeout(Duration::from_secs(1), readers.shutdown()).await?;
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "capture cancellation hung in backoff"
        );
    }

    // Playback recovery: survives transient broken pipe and resumes writing audio,
    // then fails cleanly once retries are permanently exhausted.
    {
        let cancel = CancellationToken::new();
        let mut speaker = PulseSpeaker::new(None, fast_policy, cancel.clone());
        let tone = [2_000i16; FRAME];
        std::fs::write("fail-once-playback", "")?;
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut recovered = false;
        while Instant::now() < deadline {
            speaker.write(&tone).await?;
            if std::fs::metadata("playback.raw").is_ok_and(|m| m.len() >= (FRAME * 2) as u64) {
                recovered = true;
                break;
            }
            time::sleep(Duration::from_millis(15)).await;
        }
        assert!(
            recovered,
            "expected playback to recover after transient exit"
        );
        speaker.finish().await?;

        // Permanent playback failure exhausts bounded retries.
        std::fs::write("stop-playback", "")?;
        let mut broken = PulseSpeaker::new(None, fast_policy, cancel);
        let mut playback_err = None;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if let Err(err) = broken.write(&tone).await {
                playback_err = Some(err);
                break;
            }
            time::sleep(Duration::from_millis(15)).await;
        }
        let err = playback_err.context("expected permanent playback failure to exhaust retries")?;
        assert!(
            err.to_string()
                .contains("Audio playback failed after 3 reconnect attempts"),
            "{err}"
        );
    }

    Ok(())
}

// The sender starts before the test capture processes. Allow eight Opus
// frames for startup, then measure 20 complete frames of steady-state tone.
// Always check the entire recording for leakage from the other input.
const STARTUP: usize = 8 * FRAME;
const RECORDING: usize = STARTUP + 20 * FRAME;

fn check_tones(pcm: &[i16], mic: bool, system: bool) {
    for (hz, present) in [(450.0, mic), (1350.0, system)] {
        let pcm = if present {
            &pcm[STARTUP..RECORDING]
        } else {
            pcm
        };
        let (mut x, mut y) = (0.0, 0.0);
        for (i, &v) in pcm.iter().enumerate() {
            let angle = std::f64::consts::TAU * hz * i as f64 / 48_000.0;
            x += f64::from(v) * angle.cos();
            y += f64::from(v) * angle.sin();
        }
        let amplitude = 2.0 * x.hypot(y) / pcm.len() as f64;
        let expected = if present { 8500.0..15000.0 } else { 0.0..500.0 };
        assert!(
            expected.contains(&amplitude),
            "{hz} Hz amplitude {amplitude}, mic={mic}, system={system}"
        );
    }
}

async fn simultaneous_inputs() -> Result<()> {
    let mut sound = Audio::new(&Options {
        mic: true,
        system_audio: true,
        ..Default::default()
    });
    let (sender, receiver, opus) = loopback_peers().await?;
    let (tx, mut rx) = tokio::sync::mpsc::channel(2);
    receiver.on_track(Box::new(move |track, _, _| {
        let tx = tx.clone();
        Box::pin(async move {
            let _ = tx.send(track).await;
        })
    }));
    let tracks = sound.add_tracks(&sender, opus).await?;
    let answer = connect(&sender, &receiver).await?;
    let tracks = sound.negotiate(tracks, &answer)?;
    assert_eq!(tracks.len(), 2);
    let mut tasks = JoinSet::new();
    let cancel = CancellationToken::new();
    for (source, track) in sound.sources.drain(..).zip(tracks) {
        tasks.spawn(source.transmit(track, Arc::default(), Arc::default(), None, cancel.clone()));
    }
    let mut received = std::collections::HashSet::new();
    for _ in 0..2 {
        let track = rx.recv().await.context("Missing audio track")?;
        let id = track.id();
        assert!(received.insert(id.clone()));
        let mut decoder = Decoder::new(48_000, Channels::Mono)?;
        let mut pcm = Vec::new();
        while pcm.len() < RECORDING {
            let (packet, _) = track.read_rtp().await?;
            let mut frame = [0; FRAME];
            let len = decoder.decode(&packet.payload, &mut frame, false)?;
            pcm.extend_from_slice(&frame[..len]);
        }
        check_tones(&pcm, id == "audio", id == "system-audio");
    }
    tasks.shutdown().await;
    sender.close().await?;
    receiver.close().await?;
    Ok(())
}

#[test]
fn priority_preserves_onset_and_pauses_then_restores_playback() {
    let mut selector = MicPriority::default();
    let desktop = [1234; FRAME];
    for _ in 0..10 {
        assert_eq!(selector.select([0; FRAME], desktop, false), desktop);
    }
    let mic = [-456; FRAME];
    for _ in 0..MicPriority::PREROLL_FRAMES {
        assert_eq!(selector.route(false, mic, desktop), desktop);
    }
    assert_eq!(selector.route(true, mic, desktop), mic);
    for _ in 0..10 {
        assert_eq!(selector.route(false, mic, desktop), mic);
    }
    assert_eq!(selector.route(true, mic, desktop), mic);
    for _ in 0..MicPriority::HOLD_FRAMES {
        assert_eq!(selector.route(false, mic, desktop), mic);
    }
    assert_eq!(selector.route(false, mic, desktop), desktop);
}

#[tokio::test]
async fn remote_audio_directions_choose_separate_tracks_or_mic_priority() -> Result<()> {
    use webrtc::track::track_local::TrackLocal;
    let (api, opus, _) = rtc_api(SettingEngine::default())?;
    let pc = api.new_peer_connection(Default::default()).await?;
    let mut audio = Audio::new(&Options {
        mic: true,
        system_audio: true,
        ..Default::default()
    });
    let tracks = audio.add_tracks(&pc, opus).await?;
    assert_eq!(tracks[0].id(), "audio");
    assert_eq!(tracks[1].id(), "system-audio");
    let answer = |session: &str, first: &str, second: &str| {
        RTCSessionDescription::answer(format!(
            "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n{session}m=audio {first}\r\nm=audio {second}\r\n"
        ))
    };
    let default = "9 UDP/TLS/RTP/SAVPF 111";
    let receive = "9 UDP/TLS/RTP/SAVPF 111\r\na=recvonly";
    let disabled = "0 UDP/TLS/RTP/SAVPF 111\r\na=sendrecv";
    for both in [
        answer("", default, default)?,
        answer("a=recvonly\r\n", default, default)?,
        answer("a=inactive\r\n", receive, receive)?,
    ] {
        assert_eq!(audio.negotiate(tracks.clone(), &both)?.len(), 2);
    }
    assert!(matches!(
        audio.sources.as_slice(),
        [Source::Mic, Source::Monitor]
    ));
    let neither = answer("a=sendonly\r\n", default, disabled)?;
    assert!(audio.negotiate(tracks.clone(), &neither).is_err());
    let mut monitor = Audio::new(&Options {
        system_audio: true,
        ..Default::default()
    });
    assert!(
        monitor
            .negotiate(vec![tracks[0].clone()], &neither)
            .is_err()
    );
    assert!(matches!(monitor.sources.as_slice(), [Source::Monitor]));
    let second = answer("", disabled, receive)?;
    let selected = audio.negotiate(tracks.clone(), &second)?;
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0].id(), "system-audio");
    assert!(matches!(audio.sources.as_slice(), [Source::MicPriority]));
    let one = answer("", receive, "9 UDP/TLS/RTP/SAVPF 111\r\na=inactive")?;
    let selected = audio.negotiate(tracks, &one)?;
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0].id(), "audio");
    assert!(matches!(audio.sources.as_slice(), [Source::MicPriority]));
    pc.close().await?;
    Ok(())
}

async fn loopback_peers() -> Result<(RTCPeerConnection, RTCPeerConnection, RTCRtpCodecCapability)> {
    let mut settings = SettingEngine::default();
    settings.set_include_loopback_candidate(true);
    settings.set_ip_filter(Box::new(|ip| ip.is_loopback()));
    let (api, opus, _) = rtc_api(settings)?;
    let sender = api.new_peer_connection(Default::default()).await?;
    let receiver = api.new_peer_connection(Default::default()).await?;
    Ok((sender, receiver, opus))
}

async fn connect(
    sender: &RTCPeerConnection,
    receiver: &RTCPeerConnection,
) -> Result<RTCSessionDescription> {
    let offer = gather(sender, sender.create_offer(None).await?).await?;
    receiver.set_remote_description(offer).await?;
    let answer = gather(receiver, receiver.create_answer(None).await?).await?;
    sender.set_remote_description(answer.clone()).await?;
    while sender.connection_state()
        != webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState::Connected
    {
        time::sleep(PERIOD).await;
    }
    Ok(answer)
}

async fn round_trip(source: Source) -> Result<Vec<i16>> {
    let mut sound = Audio::new(&Options::default());
    let (sender, receiver, opus) = loopback_peers().await?;
    sound.receive(&receiver);
    let track = add_track(&sender, opus, "audio", RTCRtpTransceiverDirection::Sendrecv).await?;
    connect(&sender, &receiver).await?;
    let cancel = CancellationToken::new();
    let tx =
        tokio::spawn(source.transmit(track, Arc::default(), Arc::default(), None, cancel.clone()));
    while sound.stats.rx_samples.load(Relaxed) < RECORDING as u64 {
        if tx.is_finished() {
            tx.await??;
            anyhow::bail!("Audio sender ended before the test received enough packets");
        }
        time::sleep(PERIOD).await;
    }
    cancel.cancel();
    let _ = time::timeout(Duration::from_secs(1), tx).await;
    sender.close().await?;
    receiver.close().await?;
    sound.finish().await?;
    Ok(std::mem::take(&mut *sound.stats.decoded.lock().unwrap()))
}

#[test]
fn source_selection_handles_standalone_and_combined_system_audio() {
    assert!(matches!(
        Source::select(&Options::default()).as_slice(),
        [Source::Silent]
    ));
    assert!(matches!(
        Source::select(&Options {
            mic: true,
            ..Default::default()
        })
        .as_slice(),
        [Source::Mic]
    ));
    assert!(matches!(
        Source::select(&Options {
            system_audio: true,
            ..Default::default()
        })
        .as_slice(),
        [Source::Monitor]
    ));
    assert!(matches!(
        Source::select(&Options {
            mic: true,
            system_audio: true,
            ..Default::default()
        })
        .as_slice(),
        [Source::Mic, Source::Monitor]
    ));
}

#[test]
fn mic_meter_throttles_suppresses_silence_and_zeros_immediately_on_mute() {
    let mut meter = MicMeter::new();
    let silent = [0i16; FRAME];
    let noise_floor = [60i16; FRAME];
    let soft = [800i16; FRAME];
    let loud = [10_000i16; FRAME];

    for _ in 0..16 {
        assert_eq!(meter.push(&silent, false), None);
        assert_eq!(meter.push(&noise_floor, false), None);
    }

    for _ in 0..3 {
        assert_eq!(meter.push(&soft, false), None);
    }
    let soft_level = meter.push(&soft, false).expect("window flush emits speech");
    assert!(soft_level > 0.2 && soft_level < 0.7, "soft={soft_level}");

    for _ in 0..8 {
        assert_eq!(meter.push(&soft, false), None);
    }

    for _ in 0..3 {
        assert_eq!(meter.push(&loud, false), None);
    }
    let loud_level = meter.push(&loud, false).expect("louder speech emits");
    assert!(
        loud_level > soft_level && loud_level <= 1.0,
        "loud={loud_level}"
    );

    for _ in 0..3 {
        assert_eq!(meter.push(&silent, false), None);
    }
    assert_eq!(meter.push(&silent, false), Some(0.0));
    for _ in 0..12 {
        assert_eq!(meter.push(&silent, false), None);
    }

    for _ in 0..4 {
        let _ = meter.push(&loud, false);
    }
    assert_eq!(meter.push(&loud, true), Some(0.0));
    for _ in 0..12 {
        assert_eq!(meter.push(&loud, true), None);
    }
}

#[tokio::test]
async fn linux_pacat_uses_selected_devices_and_falls_back_when_unplugged() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    if std::env::var_os("WATERFALL_FAKE_AUDIO_DEVICES").is_none() {
        let dir = tempfile::tempdir()?;
        let pactl = dir.path().join("pactl");
        std::fs::write(
            &pactl,
            r#"#!/bin/sh
case "$*" in
    "--format=json list sources")
        printf '%s' '[{"name":"alsa_input.usb-Yeti"},{"name":"alsa_output.usb-DAC.monitor","monitor_source":"alsa_output.usb-DAC"}]'
        ;;
    "--format=json list sinks")
        printf '%s' '[{"name":"alsa_output.usb-DAC"}]'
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
printf '%s\n' "$*" >> pacat.args
case "$*" in
    *--playback*)
        "$CAT" > /dev/null
        exit 0
        ;;
    *--record*)
        "$CAT" silence.pcm
        exit 0
        ;;
    *) exit 1 ;;
esac
"#,
        )?;
        std::fs::set_permissions(&pacat, std::fs::Permissions::from_mode(0o700))?;
        std::fs::write(dir.path().join("silence.pcm"), vec![0u8; FRAME * 4])?;

        let status = Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "audio::tests::linux_pacat_uses_selected_devices_and_falls_back_when_unplugged",
            ])
            .env_clear()
            .env("WATERFALL_FAKE_AUDIO_DEVICES", dir.path())
            .env("PATH", dir.path())
            .env(
                "CAT",
                waterfall::options::executable("cat").context("missing cat")?,
            )
            .current_dir(dir.path())
            .status()
            .await?;
        ensure!(status.success(), "isolated device selection test failed");
        return Ok(());
    }

    let mut mic_ok = pulse(PulseStream::Microphone, Some("alsa_input.usb-Yeti")).await?;
    assert!(mic_ok.wait().await?.success());
    let mut spk_ok = pulse(PulseStream::Playback, Some("alsa_output.usb-DAC")).await?;
    drop(spk_ok.stdin.take());
    assert!(spk_ok.wait().await?.success());

    let mut mic_fallback = pulse(PulseStream::Microphone, Some("alsa_input.unplugged")).await?;
    assert!(mic_fallback.wait().await?.success());
    let mut spk_fallback = pulse(PulseStream::Playback, Some("alsa_output.unplugged")).await?;
    drop(spk_fallback.stdin.take());
    assert!(spk_fallback.wait().await?.success());

    let logged = std::fs::read_to_string("pacat.args")?;
    let lines: Vec<&str> = logged.lines().collect();
    assert_eq!(lines.len(), 4);
    assert!(lines[0].contains("--device=alsa_input.usb-Yeti"));
    assert!(lines[1].contains("--device=alsa_output.usb-DAC"));
    assert!(!lines[2].contains("--device="));
    assert!(!lines[3].contains("--device="));
    Ok(())
}
