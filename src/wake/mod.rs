//! Local always-listening wake-word and stop-word controller for hands-free control.
mod audio;
mod bpe;
mod fbank;
mod kws;
pub(crate) mod model;

use std::{
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::options::WakeConfig;

pub use audio::{Chime, play_chime};
use kws::KeywordSpotter;
pub use kws::{Detection, WakeKind, WakePhase};

const TRIGGER_COOLDOWN: Duration = Duration::from_millis(1_500);

#[derive(Debug)]
pub enum WakeEvent {
    Status(String),
    Listening,
    Triggered(Detection),
    Error(anyhow::Error),
}

pub struct WakeHandle {
    phase: Arc<AtomicU8>,
    cancel: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

fn encode_phase(phase: WakePhase) -> u8 {
    match phase {
        WakePhase::Standby => 0,
        WakePhase::Active => 1,
    }
}

fn decode_phase(value: u8) -> WakePhase {
    if value == 0 {
        WakePhase::Standby
    } else {
        WakePhase::Active
    }
}

impl WakeHandle {
    pub fn start(
        config: WakeConfig,
        mic_device: Option<String>,
        initial_phase: WakePhase,
        events: mpsc::UnboundedSender<WakeEvent>,
    ) -> Result<Self> {
        anyhow::ensure!(config.enabled, "Wake detection is disabled");
        config.validate()?;
        let files = crate::environment::get()
            .wake_model
            .as_ref()
            .map_err(Clone::clone)?;
        let phase = Arc::new(AtomicU8::new(encode_phase(initial_phase)));
        let cancel = CancellationToken::new();
        let phase_bg = phase.clone();
        let cancel_bg = cancel.clone();

        let task = tokio::spawn(async move {
            if let Err(e) = run_listener(
                files,
                config,
                mic_device,
                phase_bg,
                cancel_bg,
                events.clone(),
            )
            .await
            {
                let _ = events.send(WakeEvent::Error(e));
            }
        });

        Ok(Self {
            phase,
            cancel,
            task,
        })
    }

    pub fn set_phase(&self, phase: WakePhase) {
        self.phase.store(encode_phase(phase), Ordering::Relaxed);
    }

    pub async fn stop(self) {
        self.cancel.cancel();
        let mut task = self.task;
        match tokio::time::timeout(Duration::from_secs(3), &mut task).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => crate::failure::report("stopping wake listener", None, &error.into()),
            Err(error) => {
                task.abort();
                crate::failure::report("stopping wake listener", None, &error.into());
            }
        }
    }
}

async fn run_listener(
    files: &'static model::ModelFiles,
    config: WakeConfig,
    mic_device: Option<String>,
    phase: Arc<AtomicU8>,
    cancel: CancellationToken,
    events: mpsc::UnboundedSender<WakeEvent>,
) -> Result<()> {
    let _ = events.send(WakeEvent::Status(
        "Loading offline wake-word engine…".into(),
    ));
    let spotter = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Ok(()),
        res = tokio::task::spawn_blocking(move || {
            files.check()?;
            anyhow::ensure!(crate::options::executable("pacat").is_some(), "Install pacat for wake-word microphone access");
            KeywordSpotter::load(files, &config.start_phrases, &config.stop_phrases, config.threshold)
        }) => res.context("Wake-word loader panicked")??,
    };

    if cancel.is_cancelled() {
        return Ok(());
    }

    let mut mic = audio::MicStream::open(mic_device.as_deref(), cancel.clone()).await?;
    enum InferenceInput {
        Samples(Vec<f32>),
        Reset,
    }
    let (pcm_tx, mut pcm_rx) = mpsc::channel::<InferenceInput>(16);

    let events_det = events.clone();
    let phase_det = phase.clone();
    let cancel_det = cancel.clone();
    let inference_task = tokio::task::spawn_blocking(move || -> Result<()> {
        let mut spotter = spotter;
        let mut last_trigger: Option<Instant> = None;
        while let Some(input) = pcm_rx.blocking_recv() {
            if cancel_det.is_cancelled() {
                break;
            }
            match input {
                InferenceInput::Reset => {
                    spotter.reset_all()?;
                }
                InferenceInput::Samples(chunk) => {
                    spotter.set_phase(decode_phase(phase_det.load(Ordering::Relaxed)));
                    if let Some(det) = spotter.accept_samples(&chunk)? {
                        let now = Instant::now();
                        let cooled_down = last_trigger.is_none_or(|prev| {
                            now.saturating_duration_since(prev) >= TRIGGER_COOLDOWN
                        });
                        if cooled_down {
                            last_trigger = Some(now);
                            let _ = events_det.send(WakeEvent::Triggered(det));
                        }
                    }
                }
            }
        }
        Ok(())
    });

    let mut capture = Ok(());
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            _ = pcm_tx.closed() => break,
            ev = mic.next_event() => {
                let Some(ev) = ev else {
                    if !cancel.is_cancelled() {
                        capture = Err(anyhow::anyhow!("Wake-word microphone stream closed unexpectedly"));
                    }
                    break;
                };
                match ev {
                    audio::MicEvent::Samples(chunk) => {
                        // Drop overflow rather than blocking the capture task.
                        let _ = pcm_tx.try_send(InferenceInput::Samples(chunk));
                    }
                    audio::MicEvent::Reconnecting(msg) => {
                        let _ = events.send(WakeEvent::Status(msg));
                    }
                    audio::MicEvent::Ready { recovered } => {
                        if recovered {
                            tokio::select! {
                                biased;
                                _ = cancel.cancelled() => break,
                                _ = pcm_tx.send(InferenceInput::Reset) => {}
                            }
                        }
                        let _ = events.send(WakeEvent::Listening);
                    }
                    audio::MicEvent::Failed(err) => {
                        capture = Err(err);
                        break;
                    }
                }
            }
        }
    }

    drop(pcm_tx);
    drop(mic);
    let inference = inference_task
        .await
        .context("Wake-word inference task terminated")
        .and_then(|result| result);
    crate::failure::with_cleanup(capture, inference, "Finishing wake-word inference")
}
