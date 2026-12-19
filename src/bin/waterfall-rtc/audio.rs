//! Opus transport. Silence is the default. Capture and playback are opt-in.

use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
};
use std::time::Duration;
use std::time::Instant;
use waterfall::audio::PulseStream;

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use waterfall::audio::recovery::{BackoffPolicy, RetryDecision, RetryState};
pub use waterfall::protocol::rtc::MediaConfig as Options;
use waterfall::protocol::rtc::WorkerEvent;

use opus::{Application, Channels, Decoder, Encoder};
#[cfg(test)]
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Child;
#[cfg(test)]
use tokio::process::Command;
use tokio::sync::Mutex;
use tokio::task::JoinSet;
use tokio::time::{self, MissedTickBehavior};
use tokio_util::sync::CancellationToken;
use webrtc::data_channel::{RTCDataChannel, data_channel_state::RTCDataChannelState};
use webrtc::media::Sample;
use webrtc::peer_connection::RTCPeerConnection;

use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::rtp_transceiver::rtp_codec::{RTCRtpCodecCapability, RTPCodecType};
use webrtc::rtp_transceiver::rtp_transceiver_direction::RTCRtpTransceiverDirection;
use webrtc::track::track_local::track_local_static_sample::TrackLocalStaticSample;

use crate::{add_track, log, send};

const PERIOD: Duration = Duration::from_millis(20);
const FRAME: usize = 960;

#[derive(Default)]
pub struct Stats {
    report_voice: bool,
    sent: AtomicU64,
    received: AtomicU64,
    outgoing_peak: AtomicU64,
    incoming_peak: AtomicU64,
    rx_samples: AtomicU64,
    #[cfg(test)]
    decoded: std::sync::Mutex<Vec<i16>>,
}

impl Stats {
    pub fn snapshot(&self, done: bool) -> WorkerEvent {
        WorkerEvent::Stats {
            done,
            audio_tx: self.sent.load(Relaxed),
            audio_rx: self.received.load(Relaxed),
            tx_peak: self.outgoing_peak.load(Relaxed),
            rx_peak: self.incoming_peak.load(Relaxed),
            rx_samples: self.rx_samples.load(Relaxed),
        }
    }
}

fn peak(pcm: &[i16]) -> u64 {
    pcm.iter()
        .map(|v| u64::from(v.unsigned_abs()))
        .max()
        .unwrap_or_default()
}

/// Throttled speech-level meter emitting normalized `0.0..=1.0` levels at ~12.5 Hz
/// while suppressing silence, mute, and negligible changes.
struct MicMeter {
    frames_per_emit: usize,
    frames: usize,
    window_max: f32,
    last_emitted: f32,
}

impl MicMeter {
    /// 4 x 20 ms Opus frames = 80 ms (~12.5 Hz).
    const FRAMES_PER_EMIT: usize = 4;
    const MIN_DB: f32 = -50.0;
    const MAX_DB: f32 = -6.0;
    const MIN_DELTA: f32 = 0.03;

    fn new() -> Self {
        Self {
            frames_per_emit: Self::FRAMES_PER_EMIT,
            frames: 0,
            window_max: 0.0,
            last_emitted: 0.0,
        }
    }

    fn normalized_rms(pcm: &[i16]) -> f32 {
        if pcm.is_empty() {
            return 0.0;
        }
        let sum_sq: f64 = pcm
            .iter()
            .map(|&s| {
                let v = f64::from(s) / 32768.0;
                v * v
            })
            .sum();
        let rms = (sum_sq / pcm.len() as f64).sqrt() as f32;
        if !rms.is_finite() || rms <= 0.0 {
            return 0.0;
        }
        let db = 20.0 * rms.log10();
        if db <= Self::MIN_DB {
            return 0.0;
        }
        let raw = ((db - Self::MIN_DB) / (Self::MAX_DB - Self::MIN_DB)).clamp(0.0, 1.0);
        (raw * 100.0).round() / 100.0
    }

    fn json_level(level: f32) -> f64 {
        (f64::from(level) * 100.0).round() / 100.0
    }

    fn push(&mut self, pcm: &[i16], muted: bool) -> Option<f32> {
        if muted {
            self.frames = 0;
            self.window_max = 0.0;
            if self.last_emitted > 0.0 {
                self.last_emitted = 0.0;
                return Some(0.0);
            }
            return None;
        }
        self.window_max = self.window_max.max(Self::normalized_rms(pcm));
        self.frames += 1;
        if self.frames < self.frames_per_emit {
            return None;
        }
        let emit_level = self.window_max;
        self.frames = 0;
        self.window_max = 0.0;
        if emit_level == 0.0 {
            if self.last_emitted > 0.0 {
                self.last_emitted = 0.0;
                return Some(0.0);
            }
            return None;
        }
        if self.last_emitted == 0.0 || (emit_level - self.last_emitted).abs() >= Self::MIN_DELTA {
            self.last_emitted = emit_level;
            return Some(emit_level);
        }
        None
    }
}

async fn pulse(stream: PulseStream, device: Option<&str>) -> Result<Child> {
    stream.open(device, 48_000, 60, "waterfall").await
}

fn is_permanent_spawn_error(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io_err| io_err.kind() == std::io::ErrorKind::NotFound)
    })
}

struct PulseCapture(tokio::sync::broadcast::Receiver<Result<[i16; FRAME], String>>);

impl PulseCapture {
    async fn start(
        stream: PulseStream,
        device: Option<String>,
        policy: BackoffPolicy,
        cancel: CancellationToken,
        readers: &mut JoinSet<()>,
    ) -> Result<Self> {
        let (initial_child, initial_err) = match pulse(stream, device.as_deref()).await {
            Ok(child) => (Some(child), None),
            Err(err) if is_permanent_spawn_error(&err) => {
                return Err(err).with_context(|| format!("Opening {stream:?}"));
            }
            Err(err) => (None, Some(err)),
        };

        // Pulse sources have independent clocks. Keep up to 160 ms per source
        // and drop the oldest frames when capture runs ahead of the Opus clock.
        let (tx, rx) = tokio::sync::broadcast::channel(8);
        readers.spawn(async move {

            let allow_idle_stability = matches!(stream, PulseStream::Monitor);

            let mut retry = RetryState::new(policy).with_idle_stability(allow_idle_stability);
            let mut recovering = false;
            let mut pending_child = initial_child;
            let mut pending_err = initial_err;
            let mut raw = [0; FRAME * 2];

            loop {
                if cancel.is_cancelled() || tx.receiver_count() == 0 {
                    break;
                }

                let child = if let Some(err) = pending_err.take() {
                    Err(err)
                } else if let Some(child) = pending_child.take() {
                    Ok(child)
                } else {
                    pulse(stream, device.as_deref()).await
                };

                let mut child = match child {
                    Ok(child) => child,
                    Err(err) => {
                        if is_permanent_spawn_error(&err) {
                            let _ = tx.send(Err(format!(
                                "pacat {stream:?} capture unavailable: {err:#}"
                            )));
                            break;
                        }
                        match retry.on_failure(Instant::now()) {
                            RetryDecision::Retry {
                                attempt,
                                max_retries,
                                delay,
                            } => {
                                recovering = true;
                                log(format!(
                                    "[AUDIO] pacat {stream:?} open failed ({err:#}); reconnecting in {} ms (attempt {attempt}/{max_retries})",
                                    delay.as_millis()
                                ));
                                tokio::select! {
                                    biased;
                                    _ = cancel.cancelled() => break,
                                    _ = time::sleep(delay) => {}
                                }
                                continue;
                            }
                            RetryDecision::Exhausted { attempts } => {
                                log(format!(
                                    "[AUDIO] pacat {stream:?} capture recovery exhausted after {attempts} attempts: {err:#}"
                                ));
                                let _ = tx.send(Err(format!(
                                    "pacat {stream:?} capture stopped after {attempts} reconnect attempts: {err:#}"
                                )));
                                break;
                            }
                        }
                    }
                };

                let Some(mut stdout) = child.stdout.take() else {
                    PulseStream::stop(child).await;
                    let _ = tx.send(Err(format!(
                        "pacat {stream:?} capture stopped: missing stdout pipe"
                    )));
                    break;
                };

                retry.mark_connected(Instant::now());

                let read_err = loop {
                    let read_res = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {
                            drop(stdout);
                            PulseStream::stop(child).await;
                            return;
                        }
                        res = stdout.read_exact(&mut raw) => res,
                    };
                    match read_res {
                        Ok(_) => {
                            retry.mark_activity(Instant::now());
                            if recovering {
                                recovering = false;
                                log(format!("[AUDIO] pacat {stream:?} capture recovered"));
                            }
                            let mut pcm = [0; FRAME];
                            for (sample, pair) in pcm.iter_mut().zip(raw.as_chunks::<2>().0) {
                                *sample = i16::from_le_bytes(*pair);
                            }
                            if tx.send(Ok(pcm)).is_err() {
                                drop(stdout);
                                PulseStream::stop(child).await;
                                return;
                            }
                        }
                        Err(e) => break e,
                    }
                };

                drop(stdout);
                PulseStream::stop(child).await;

                if cancel.is_cancelled() || tx.receiver_count() == 0 {
                    break;
                }

                match retry.on_failure(Instant::now()) {
                    RetryDecision::Retry {
                        attempt,
                        max_retries,
                        delay,
                    } => {
                        recovering = true;
                        log(format!(
                            "[AUDIO] pacat {stream:?} capture stopped ({read_err}); reconnecting in {} ms (attempt {attempt}/{max_retries})",
                            delay.as_millis()
                        ));
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => break,
                            _ = time::sleep(delay) => {}
                        }
                    }
                    RetryDecision::Exhausted { attempts } => {
                        log(format!(
                            "[AUDIO] pacat {stream:?} capture recovery exhausted after {attempts} attempts: {read_err}"
                        ));
                        let _ = tx.send(Err(format!(
                            "pacat {stream:?} capture stopped after {attempts} reconnect attempts: {read_err}"
                        )));
                        break;
                    }
                }
            }
        });
        Ok(Self(rx))
    }

    fn frame(&mut self) -> Result<[i16; FRAME]> {
        use tokio::sync::broadcast::error::TryRecvError;
        loop {
            match self.0.try_recv() {
                Ok(frame) => return frame.map_err(anyhow::Error::msg),
                Err(TryRecvError::Lagged(_)) => continue,
                // A suspended output monitor or a stream in reconnect backoff emits silence.
                Err(TryRecvError::Empty) => return Ok([0; FRAME]),
                Err(TryRecvError::Closed) => bail!("Audio capture reader stopped"),
            }
        }
    }
}

#[derive(Default)]
struct SpeechDetector {
    detector: earshot::Detector,
    activity: VoiceActivity,
    samples: Vec<i16>,
}

impl SpeechDetector {
    fn detect(&mut self, pcm: &[i16], report: bool) -> bool {
        // The detector takes 16 ms at 16 kHz. Keep the remainder between 20 ms Opus frames.
        self.samples.extend(
            pcm.as_chunks::<3>()
                .0
                .iter()
                .map(|&[a, b, c]| ((i32::from(a) + i32::from(b) + i32::from(c)) / 3) as i16),
        );
        let mut speech = false;
        while self.samples.len() >= earshot::FRAME_SIZE {
            let voiced = self
                .detector
                .predict(&self.samples[..earshot::FRAME_SIZE])
                .is_voice();
            speech |= voiced;
            if self.activity.push(report && voiced) {
                send(WorkerEvent::VoiceActivity);
            }
            self.samples.drain(..earshot::FRAME_SIZE);
        }
        speech
    }
}

// Require four consecutive 16 ms voiced frames. Only notify the parent
// process once every 400 ms during continuous speech.

#[derive(Default)]
struct VoiceActivity {
    voiced: u8,
    cooldown: u8,
}

impl VoiceActivity {
    fn push(&mut self, voiced: bool) -> bool {
        self.cooldown = self.cooldown.saturating_sub(1);
        self.voiced = if voiced {
            self.voiced.saturating_add(1)
        } else {
            0
        };
        if self.voiced >= 4 && self.cooldown == 0 {
            self.cooldown = 25;
            return true;
        }
        false
    }
}

#[derive(Default)]
struct MicPriority {
    voice: SpeechDetector,
    preroll: std::collections::VecDeque<[i16; FRAME]>,
    hold: usize,
}

impl MicPriority {
    // Each outgoing packet spans 20 ms. Delay only the microphone to preserve
    // the first syllable and hold it through brief pauses between words.
    const PREROLL_FRAMES: usize = 5;
    const HOLD_FRAMES: usize = 20;

    fn select(&mut self, mic: [i16; FRAME], desktop: [i16; FRAME], report: bool) -> [i16; FRAME] {
        let speech = self.voice.detect(&mic, report);
        self.route(speech, mic, desktop)
    }

    fn route(&mut self, speech: bool, mic: [i16; FRAME], desktop: [i16; FRAME]) -> [i16; FRAME] {
        self.preroll.push_back(mic);
        let delayed = if self.preroll.len() > Self::PREROLL_FRAMES {
            self.preroll.pop_front().unwrap()
        } else {
            [0; FRAME]
        };
        if speech {
            self.hold = Self::HOLD_FRAMES;
            delayed
        } else if self.hold > 0 {
            self.hold -= 1;
            delayed
        } else {
            desktop
        }
    }
}

enum Source {
    Silent,
    Mic,
    Monitor,
    MicPriority,
}

impl Source {
    fn select(options: &Options) -> Vec<Self> {
        match (options.mic, options.system_audio) {
            (false, false) => vec![Self::Silent],
            (true, false) => vec![Self::Mic],
            (false, true) => vec![Self::Monitor],
            (true, true) => vec![Self::Mic, Self::Monitor],
        }
    }

    async fn transmit(
        self,
        track: Arc<TrackLocalStaticSample>,
        stats: Arc<Stats>,
        mic_muted: Arc<AtomicBool>,
        mic_device: Option<String>,
        cancel: CancellationToken,
    ) -> Result<()> {
        self.transmit_with_policy(
            track,
            stats,
            mic_muted,
            mic_device,
            cancel,
            BackoffPolicy::RTC,
        )
        .await
    }

    async fn transmit_with_policy(
        self,
        track: Arc<TrackLocalStaticSample>,
        stats: Arc<Stats>,
        mic_muted: Arc<AtomicBool>,
        mic_device: Option<String>,
        cancel: CancellationToken,
        policy: BackoffPolicy,
    ) -> Result<()> {
        let mut readers = JoinSet::new();

        let source = match self {
            Self::Mic | Self::MicPriority => Some((PulseStream::Microphone, mic_device)),
            Self::Monitor => Some((PulseStream::Monitor, None)),
            _ => None,
        };
        let mut input = if let Some((stream, device)) = source {
            Some(PulseCapture::start(stream, device, policy, cancel.clone(), &mut readers).await?)
        } else {
            None
        };

        let mut priority = if matches!(self, Self::MicPriority) {
            Some((
                PulseCapture::start(
                    PulseStream::Monitor,
                    None,
                    policy,
                    cancel.clone(),
                    &mut readers,
                )
                .await?,
                MicPriority::default(),
            ))
        } else {
            None
        };

        let mut codec = Encoder::new(48_000, Channels::Mono, Application::Voip)?;
        let mut clock = time::interval(PERIOD);
        clock.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut pcm = [0i16; FRAME];

        let mic_source = matches!(self, Self::Mic | Self::MicPriority);

        let mut mic_meter = MicMeter::new();
        // MicPriority already runs the detector before mixing in desktop audio.

        let mut voice =
            (matches!(self, Self::Mic) && stats.report_voice).then(Box::<SpeechDetector>::default);
        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                _ = clock.tick() => {}
            }
            let muted = mic_source && mic_muted.load(Relaxed);
            match self {
                Self::Silent => pcm.fill(0),
                _ => {
                    let capture = input.as_mut().context("Missing audio capture stream")?;
                    pcm = capture.frame()?;
                    if muted {
                        pcm.fill(0);
                    }
                    if mic_source && let Some(level) = mic_meter.push(&pcm, muted) {
                        send(WorkerEvent::MicLevel {
                            level: MicMeter::json_level(level),
                        });
                    }

                    if let Some((monitor, selector)) = &mut priority {
                        pcm = selector.select(pcm, monitor.frame()?, stats.report_voice && !muted);
                    } else if let Some(voice) = &mut voice {
                        voice.detect(&pcm, !muted);
                    }
                }
            }
            let data = Bytes::from(codec.encode_vec(&pcm, 4000)?);
            let sample = Sample {
                data,
                duration: PERIOD,
                ..Default::default()
            };
            tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                res = track.write_sample(&sample) => res?,
            }
            stats.outgoing_peak.fetch_max(peak(&pcm), Relaxed);
            let count = stats.sent.fetch_add(1, Relaxed) + 1;
            if count == 50 || count.is_multiple_of(250) {
                send(stats.snapshot(false));
            }
        }

        readers.shutdown().await;
        Ok(())
    }
}

struct PulseSpeaker {
    device: Option<String>,
    child: Option<Child>,
    retry: RetryState,
    next_retry_at: Option<Instant>,
    recovering: bool,
    writes_since_open: usize,
    cancel: CancellationToken,
}

impl PulseSpeaker {
    fn new(device: Option<String>, policy: BackoffPolicy, cancel: CancellationToken) -> Self {
        Self {
            device,
            child: None,
            retry: RetryState::new(policy),
            next_retry_at: None,
            recovering: false,
            writes_since_open: 0,
            cancel,
        }
    }

    async fn write(&mut self, pcm: &[i16]) -> Result<()> {
        if self.cancel.is_cancelled() {
            return Ok(());
        }
        let now = Instant::now();
        if self.next_retry_at.is_some_and(|at| now < at) {
            return Ok(());
        }

        if self.child.is_none() {
            match pulse(PulseStream::Playback, self.device.as_deref()).await {
                Ok(child) => {
                    self.child = Some(child);
                    self.next_retry_at = None;
                    self.writes_since_open = 0;
                    self.retry.mark_connected(now);
                }
                Err(err) if is_permanent_spawn_error(&err) => return Err(err),
                Err(err) => return self.handle_failure(now, format!("{err:#}")),
            }
        }

        if let Some(child) = self.child.as_mut()
            && let Some(status) = child.try_wait().context("Checking pacat playback")?
        {
            self.drop_child().await;
            return self.handle_failure(
                Instant::now(),
                format!("pacat playback exited with {status}"),
            );
        }

        let Some(output) = self.child.as_mut().and_then(|c| c.stdin.as_mut()) else {
            self.drop_child().await;
            return self.handle_failure(Instant::now(), "speaker pipe closed".into());
        };
        let bytes: Vec<_> = pcm.iter().flat_map(|s| s.to_le_bytes()).collect();
        let write_res = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => return Ok(()),
            res = time::timeout(Duration::from_secs(1), output.write_all(&bytes)) => res,
        };
        match write_res {
            Ok(Ok(())) => {
                self.writes_since_open = self.writes_since_open.saturating_add(1);
                if self.writes_since_open >= 3 {
                    self.retry.mark_activity(Instant::now());
                    if self.recovering {
                        self.recovering = false;
                        log("[AUDIO] pacat Playback recovered");
                    }
                }
                Ok(())
            }
            Ok(Err(e)) => {
                self.drop_child().await;
                if self.cancel.is_cancelled() {
                    return Ok(());
                }
                self.handle_failure(Instant::now(), e.to_string())
            }
            Err(_) => {
                self.drop_child().await;
                if self.cancel.is_cancelled() {
                    return Ok(());
                }
                self.handle_failure(Instant::now(), "playback write timed out".into())
            }
        }
    }

    async fn drop_child(&mut self) {
        if let Some(child) = self.child.take() {
            PulseStream::stop(child).await;
        }
    }

    fn handle_failure(&mut self, now: Instant, reason: String) -> Result<()> {
        match self.retry.on_failure(now) {
            RetryDecision::Retry {
                attempt,
                max_retries,
                delay,
            } => {
                self.recovering = true;
                self.next_retry_at = Some(now + delay);
                log(format!(
                    "[AUDIO] pacat Playback failed ({reason}); reconnecting in {} ms (attempt {attempt}/{max_retries})",
                    delay.as_millis()
                ));
                Ok(())
            }
            RetryDecision::Exhausted { attempts } => {
                log(format!(
                    "[AUDIO] pacat Playback recovery exhausted after {attempts} attempts: {reason}"
                ));
                bail!("Audio playback failed after {attempts} reconnect attempts: {reason}")
            }
        }
    }

    async fn finish(&mut self) -> Result<()> {
        if let Some(mut speaker) = self.child.take() {
            drop(speaker.stdin.take());
            let status = time::timeout(Duration::from_millis(750), speaker.wait())
                .await
                .context("Timed out draining pacat playback")?
                .context("Waiting for pacat playback")?;
            if !status.success() && !self.recovering {
                bail!("Audio playback exited with {status}");
            }
        }
        Ok(())
    }
}

pub struct Audio {
    sources: Vec<Source>,
    mic_device: Option<String>,
    speaker: Option<Arc<Mutex<PulseSpeaker>>>,
    stats: Arc<Stats>,
    mic_muted: Arc<AtomicBool>,
    cancel: CancellationToken,
    tx: JoinSet<()>,
}

impl Audio {
    pub fn new(options: &Options) -> Self {
        let cancel = CancellationToken::new();
        Self {
            sources: Source::select(options),
            mic_device: options.mic_device.clone(),
            speaker: options.play.then(|| {
                Arc::new(Mutex::new(PulseSpeaker::new(
                    options.speaker_device.clone(),
                    BackoffPolicy::RTC,
                    cancel.clone(),
                )))
            }),
            stats: Arc::new(Stats {
                report_voice: options.report_voice,
                ..Default::default()
            }),
            mic_muted: Arc::default(),
            cancel,
            tx: JoinSet::new(),
        }
    }

    pub fn set_mic(&self, enabled: bool) {
        if self.mic_muted.swap(!enabled, Relaxed) == enabled {
            log(if enabled {
                "[AUDIO] Microphone unmuted"
            } else {
                "[AUDIO] Microphone muted"
            });
        }
    }

    pub fn receive(&self, pc: &RTCPeerConnection) {
        let speaker = self.speaker.clone();
        let stats = self.stats.clone();
        let cancel = self.cancel.clone();
        pc.on_track(Box::new(move |track, _, _| {
            let speaker = speaker.clone();
            let stats = stats.clone();
            let cancel = cancel.clone();
            Box::pin(async move {
                if track.kind() != RTPCodecType::Audio {
                    return;
                }
                let result: Result<()> = async {
                    let mut decoder = Decoder::new(48000, Channels::Mono)?;
                    let mut pcm = [0i16; 5760];

                    let mut voice = stats.report_voice.then(Box::<SpeechDetector>::default);
                    loop {
                        let packet = tokio::select! {
                            biased;
                            _ = cancel.cancelled() => break,
                            res = track.read_rtp() => match res {
                                Ok((packet, _)) => packet,
                                Err(_) => break,
                            },
                        };
                        stats.received.fetch_add(1, Relaxed);
                        let samples = decoder.decode(&packet.payload, &mut pcm, false)?;

                        if let Some(voice) = &mut voice {
                            voice.detect(&pcm[..samples], true);
                        }
                        stats
                            .incoming_peak
                            .fetch_max(peak(&pcm[..samples]), Relaxed);
                        stats.rx_samples.fetch_add(samples as u64, Relaxed);
                        #[cfg(test)]
                        stats
                            .decoded
                            .lock()
                            .unwrap()
                            .extend_from_slice(&pcm[..samples]);
                        if let Some(speaker) = &speaker {
                            speaker.lock().await.write(&pcm[..samples]).await?;
                        }
                    }
                    Ok(())
                }
                .await;
                if let Err(e) = result
                    && !cancel.is_cancelled()
                {
                    send(WorkerEvent::Fatal {
                        message: format!("Audio receive failed: {e:#}"),
                    });
                }
            })
        }));
    }

    pub async fn add_tracks(
        &self,
        pc: &RTCPeerConnection,
        opus: RTCRtpCodecCapability,
    ) -> Result<Vec<Arc<TrackLocalStaticSample>>> {
        let mut tracks = vec![
            add_track(
                pc,
                opus.clone(),
                "audio",
                RTCRtpTransceiverDirection::Sendrecv,
            )
            .await?,
        ];
        if self.sources.len() == 2 {
            tracks.push(
                add_track(
                    pc,
                    opus,
                    "system-audio",
                    RTCRtpTransceiverDirection::Sendonly,
                )
                .await?,
            );
        }
        Ok(tracks)
    }

    pub fn negotiate(
        &mut self,
        mut tracks: Vec<Arc<TrackLocalStaticSample>>,
        answer: &RTCSessionDescription,
    ) -> Result<Vec<Arc<TrackLocalStaticSample>>> {
        if tracks.len() == 2 || matches!(self.sources.as_slice(), [Source::Monitor]) {
            let sdp = answer.unmarshal()?;
            let directions = ["sendrecv", "recvonly", "sendonly", "inactive"];
            let session_direction = directions.iter().find(|d| sdp.has_attribute(d));
            let accepted: Vec<_> = sdp
                .media_descriptions
                .iter()
                .filter(|m| m.media_name.media == "audio")
                .take(tracks.len())
                .enumerate()
                .filter(|(_, m)| {
                    let direction = directions
                        .iter()
                        .find(|d| m.has_attribute(d))
                        .or(session_direction)
                        .copied()
                        .unwrap_or("sendrecv");
                    m.media_name.port.value != 0 && matches!(direction, "sendrecv" | "recvonly")
                })
                .map(|(index, _)| index)
                .collect();
            match accepted.as_slice() {
                [] => bail!("Server declined all offered audio inputs"),
                [_] if tracks.len() == 1 => return Ok(tracks),
                [index] => {
                    log("[AUDIO] One track accepted. Speech takes priority over system audio.");
                    self.sources = vec![Source::MicPriority];
                    return Ok(vec![tracks.remove(*index)]);
                }
                _ => log("[AUDIO] Sending microphone and system audio on separate tracks."),
            }
        }
        Ok(tracks)
    }

    pub fn start(&mut self, tracks: Vec<Arc<TrackLocalStaticSample>>, dc: Arc<RTCDataChannel>) {
        assert_eq!(tracks.len(), self.sources.len());
        for (source, track) in self.sources.drain(..).zip(tracks) {
            let stats = self.stats.clone();
            let mic_muted = self.mic_muted.clone();
            let mic_device = self.mic_device.clone();
            let cancel = self.cancel.clone();
            let dc = dc.clone();
            self.tx.spawn(async move {
                while dc.ready_state() != RTCDataChannelState::Open {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return,
                        _ = time::sleep(PERIOD) => {}
                    }
                }
                if let Err(e) = source
                    .transmit(track, stats, mic_muted, mic_device, cancel.clone())
                    .await
                    && !cancel.is_cancelled()
                {
                    send(WorkerEvent::Fatal {
                        message: format!("Audio input failed: {e:#}"),
                    });
                }
            });
        }
    }

    pub async fn finish(&mut self) -> Result<()> {
        self.cancel.cancel();
        self.tx.shutdown().await;
        if let Some(speaker) = self.speaker.take() {
            speaker.lock().await.finish().await?;
        }
        send(self.stats.snapshot(true));
        Ok(())
    }
}

#[cfg(test)]
mod tests;
