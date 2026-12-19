//! 16 kHz mono microphone stream and local earcon chimes for wake-word mode.
use std::f32::consts::PI;

use anyhow::{Context, Result};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::audio::recovery::BackoffPolicy;

use super::fbank::SAMPLE_RATE;

/// 1600 samples = 100 ms of 16 kHz mono audio.
pub const MIC_CHUNK_SAMPLES: usize = 1_600;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Chime {
    /// Short rising two-tone cue when the wake word triggers.
    Wake,
    /// Brief high confirmation ping when Skydive connects (`session.created`).
    Ready,
    /// Short falling two-tone cue when the stop phrase ends the session.
    Stop,
}

fn synthesize_chime(chime: Chime, rate: u32) -> Vec<i16> {
    let notes: &[(f32, u32)] = match chime {
        Chime::Wake => &[(587.33, 85), (880.0, 115)], // D5 -> A5
        Chime::Ready => &[(1046.5, 90)],              // C6
        Chime::Stop => &[(659.25, 85), (440.0, 130)], // E5 -> A4
    };
    let mut out = Vec::new();
    let amplitude = 0.16f32;
    for &(freq, ms) in notes {
        let len = (rate as usize * ms as usize) / 1000;
        let fade = (len / 5).max(1);
        for i in 0..len {
            let env = if i < fade {
                i as f32 / fade as f32
            } else if i + fade >= len {
                (len - 1 - i) as f32 / fade as f32
            } else {
                1.0
            };
            let phase = 2.0 * PI * freq * i as f32 / rate as f32;
            let sample = (phase.sin() * amplitude * env * f32::from(i16::MAX))
                .round()
                .clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16;
            out.push(sample);
        }
    }
    out
}

/// Play a brief non-blocking local chime. Errors are logged and ignored so
/// audio output issues never disrupt wake-word detection or session control.
pub fn play_chime(chime: Chime, speaker_device: Option<String>) {
    tokio::spawn(async move {
        if let Err(e) = play_chime_inner(chime, speaker_device).await {
            tracing::warn!(io_kind=?crate::failure::io_kind(&e),causes=e.chain().count(),"Chime playback skipped");
        }
    });
}

async fn play_chime_inner(chime: Chime, speaker_device: Option<String>) -> Result<()> {
    let rate = 24_000u32;
    let samples = synthesize_chime(chime, rate);
    let mut bytes = Vec::with_capacity(samples.len() * 2);
    for s in samples {
        bytes.extend_from_slice(&s.to_le_bytes());
    }

    tokio::time::timeout(
        std::time::Duration::from_secs(3),
        crate::audio::play_pcm(
            &bytes,
            speaker_device.as_deref(),
            rate,
            60,
            "waterfall-wake-chime",
        ),
    )
    .await
    .context("Wake chime timed out")?
}

/// Events emitted by [`MicStream`] to drive wake-word inference and non-fatal reconnect UI.
#[derive(Debug)]
pub enum MicEvent {
    /// 16 kHz mono PCM chunk in `[-1.0, 1.0]`.
    Samples(Vec<f32>),
    /// Non-fatal status update while reconnecting after device hot-plug or audio server restart.
    Reconnecting(String),
    /// Microphone stream is live (initial open or recovered after reconnect).
    Ready { recovered: bool },
    /// Terminal error after bounded retries are exhausted or on permanent unavailability.
    Failed(anyhow::Error),
}

fn is_permanent_spawn_error(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io_err| io_err.kind() == std::io::ErrorKind::NotFound)
    })
}

/// 16 kHz mono microphone capture stream with automatic bounded reconnection and
/// immediate cancellation on drop or token cancel.
pub struct MicStream {
    events_rx: mpsc::Receiver<MicEvent>,

    cancel: CancellationToken,

    task: Option<tokio::task::JoinHandle<()>>,
}

impl MicStream {
    pub async fn open(mic_device: Option<&str>, cancel: CancellationToken) -> Result<Self> {
        let device = mic_device.map(str::to_owned);
        Self::open_with_spawner(cancel, BackoffPolicy::WAKE, move || {
            let device = device.clone();
            async move {
                crate::audio::PulseStream::Microphone
                    .open(device.as_deref(), SAMPLE_RATE, 80, "waterfall-wake")
                    .await
            }
        })
        .await
    }

    async fn open_with_spawner<F, Fut>(
        cancel: CancellationToken,
        policy: BackoffPolicy,
        mut spawner: F,
    ) -> Result<Self>
    where
        F: FnMut() -> Fut + Send + 'static,
        Fut: Future<Output = Result<tokio::process::Child>> + Send,
    {
        use crate::audio::recovery::{RetryDecision, RetryState};
        use std::time::Instant;
        use tokio::io::AsyncReadExt;

        let (initial_child, initial_err) = match spawner().await {
            Ok(child) => (Some(child), None),
            Err(err) if is_permanent_spawn_error(&err) => return Err(err),
            Err(err) => (None, Some(err)),
        };

        let (events_tx, events_rx) = mpsc::channel::<MicEvent>(16);
        let cancel_bg = cancel.clone();

        let task = tokio::spawn(async move {
            let mut retry = RetryState::new(policy);
            let mut recovering = false;
            let mut announced_ready = false;
            let mut pending_child = initial_child;
            let mut pending_err = initial_err;
            let mut raw = vec![0u8; MIC_CHUNK_SAMPLES * 2];

            loop {
                if cancel_bg.is_cancelled() || events_tx.is_closed() {
                    break;
                }

                let child = if let Some(err) = pending_err.take() {
                    Err(err)
                } else if let Some(child) = pending_child.take() {
                    Ok(child)
                } else {
                    spawner().await
                };

                let mut child = match child {
                    Ok(child) => child,
                    Err(err) => {
                        if is_permanent_spawn_error(&err) {
                            let _ = events_tx
                                .send(MicEvent::Failed(
                                    err.context("Wake-word microphone unavailable"),
                                ))
                                .await;
                            break;
                        }
                        match retry.on_failure(Instant::now()) {
                            RetryDecision::Retry {
                                attempt,
                                max_retries,
                                delay,
                            } => {
                                recovering = true;
                                announced_ready = false;
                                tracing::warn!(attempt,max_retries,delay_ms=delay.as_millis(),io_kind=?crate::failure::io_kind(&err),"Retrying wake microphone open");
                                let _ = events_tx.send(MicEvent::Reconnecting(format!(
                                    "Microphone unavailable — reconnecting ({attempt}/{max_retries})…"
                                ))).await;
                                tokio::select! {
                                    biased;
                                    _ = cancel_bg.cancelled() => break,
                                    _ = tokio::time::sleep(delay) => {}
                                }
                                continue;
                            }
                            RetryDecision::Exhausted { attempts } => {
                                let _ = events_tx.send(MicEvent::Failed(err.context(format!("Wake-word microphone unavailable after {attempts} reconnect attempts")))).await;
                                break;
                            }
                        }
                    }
                };

                let Some(mut stdout) = child.stdout.take() else {
                    crate::audio::PulseStream::stop(child).await;
                    let _ = events_tx
                        .send(MicEvent::Failed(anyhow::anyhow!(
                            "Missing pacat stdout for wake-word microphone"
                        )))
                        .await;
                    break;
                };

                retry.mark_connected(Instant::now());

                let read_err = loop {
                    let read_res = tokio::select! {
                        biased;
                        _ = cancel_bg.cancelled() => {
                            drop(stdout);
                            crate::audio::PulseStream::stop(child).await;
                            return;
                        }
                        res = stdout.read_exact(&mut raw) => res,
                    };
                    match read_res {
                        Ok(_) => {
                            retry.mark_activity(Instant::now());
                            if !announced_ready {
                                announced_ready = true;
                                let was_recovering = recovering;
                                recovering = false;
                                if was_recovering {
                                    tracing::info!("Wake microphone recovered");
                                }
                                let _ = events_tx
                                    .send(MicEvent::Ready {
                                        recovered: was_recovering,
                                    })
                                    .await;
                            }
                            let samples: Vec<f32> = raw
                                .as_chunks::<2>()
                                .0
                                .iter()
                                .map(|pair| f32::from(i16::from_le_bytes(*pair)) / 32768.0)
                                .collect();
                            tokio::select! {
                                biased;
                                _ = cancel_bg.cancelled() => {
                                    drop(stdout);
                                    crate::audio::PulseStream::stop(child).await;
                                    return;
                                }
                                res = events_tx.send(MicEvent::Samples(samples)) => {
                                    if res.is_err() {
                                        drop(stdout);
                                        crate::audio::PulseStream::stop(child).await;
                                        return;
                                    }
                                }
                            }
                        }
                        Err(e) => break e,
                    }
                };

                drop(stdout);
                crate::audio::PulseStream::stop(child).await;

                if cancel_bg.is_cancelled() || events_tx.is_closed() {
                    break;
                }

                match retry.on_failure(Instant::now()) {
                    RetryDecision::Retry {
                        attempt,
                        max_retries,
                        delay,
                    } => {
                        recovering = true;
                        announced_ready = false;
                        tracing::warn!(attempt,max_retries,delay_ms=delay.as_millis(),io_kind=?read_err.kind(),"Reconnecting wake microphone");
                        let _ = events_tx
                            .send(MicEvent::Reconnecting(format!(
                                "Microphone disconnected — reconnecting ({attempt}/{max_retries})…"
                            )))
                            .await;
                        tokio::select! {
                            biased;
                            _ = cancel_bg.cancelled() => break,
                            _ = tokio::time::sleep(delay) => {}
                        }
                    }
                    RetryDecision::Exhausted { attempts } => {
                        let _ = events_tx.send(MicEvent::Failed(anyhow::Error::new(read_err).context(format!("Wake-word microphone stream failed after {attempts} reconnect attempts")))).await;
                        break;
                    }
                }
            }
        });

        Ok(Self {
            events_rx,
            cancel,
            task: Some(task),
        })
    }

    pub async fn next_event(&mut self) -> Option<MicEvent> {
        self.events_rx.recv().await
    }
}

impl Drop for MicStream {
    fn drop(&mut self) {
        self.cancel.cancel();
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

#[cfg(test)]
mod tests;
