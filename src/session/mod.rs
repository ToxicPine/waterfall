//! Native session exchange. Receiving and frame delivery keep running while
//! a command is executing. Closing the peer drops the command future immediately.
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde_json::json;
use tokio::{
    sync::{mpsc, oneshot, watch},
    time::{sleep, timeout},
};

use crate::{
    backend::{Backend, Capture},
    control::{Event, SubmissionId, Task},
    frame::VideoFrame,
    ink::{self, Tone},
    options::Options,
    protocol::ice::IceTracker,
    protocol::{
        self, Trace,
        rtc::{Control, WorkerEvent},
        server::{Event as RemoteEvent, SafetyOutcome, Update},
    },
    renderer::{Renderer, StatusKind},
    tasks::Journal,
};

mod confirmation;
use confirmation::ConfirmHub;

pub use confirmation::{ConfirmRequest, DEFAULT_CONFIRM_TIMEOUT};

#[derive(Clone, PartialEq, Eq)]
pub struct Submission {
    pub id: SubmissionId,
    pub text: String,
}
impl std::fmt::Debug for Submission {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Submission")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl Submission {
    pub fn text(text: &str) -> Result<Self> {
        let text = text.trim();
        ensure!(
            !text.is_empty() && text.len() <= 8192,
            "Expected 1–8192 bytes of UTF-8 text"
        );
        Ok(Self {
            id: SubmissionId::new(),
            text: text.into(),
        })
    }
    pub fn context(text: &str) -> Result<Self> {
        Self::text(&protocol::format_session_context_update(text))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ControlCommand {
    Submit(Submission),
    ConfirmResponse {
        command_id: String,
        approved: bool,
    },
    Typewriter(bool),
    /// Locally hide or show overlay ink without erasing drawings.
    SetOverlayVisible(bool),
    ClearOverlay,
    /// Mute or unmute a session that started with the microphone.
    Mic(bool),
    Disconnect,
}

pub type Snapshots = mpsc::Sender<oneshot::Sender<VideoFrame>>;

#[derive(Debug)]
pub enum SessionEvent {
    Snapshots(Snapshots),
    Failure(anyhow::Error),
    Connected,
    Observed(Event),
    Tasks {
        revision: u64,
        tasks: Vec<Task>,
        changed: Vec<Task>,
    },
    Status {
        text: String,
        tone: Tone,
    },
    ConfirmPrompt(Option<ConfirmRequest>),
    Reply(String),
    Log(String),
    OverlayVisible(bool),
    MicLevel(f32),
    Cleared,
}

struct Freshness {
    capture: Capture,
    delivered: Mutex<Option<(u64, Instant)>>,
    max_age: Duration,
}

impl Freshness {
    fn is_current(&self, epoch: u64) -> bool {
        self.capture.current_epoch() == Some(epoch)
    }

    fn record_delivery(&self, epoch: u64) {
        let mut delivered = self.delivered.lock().unwrap();
        if self.is_current(epoch) {
            *delivered = Some((epoch, Instant::now()));
        }
    }

    fn fresh_epoch(&self) -> Option<u64> {
        let (epoch, at) = (*self.delivered.lock().unwrap())?;
        (self.is_current(epoch) && at.elapsed() <= self.max_age).then_some(epoch)
    }

    fn authorize(&self, ingress: Option<u64>) -> Result<()> {
        let epoch = ingress.context("Waiting for a fresh screen capture")?;
        ensure!(
            self.is_current(epoch),
            "Display changed after command was received"
        );
        ensure!(
            self.fresh_epoch() == ingress,
            "Waiting for a fresh screen capture"
        );
        Ok(())
    }
}

pub struct Delivery {
    epoch: u64,
    freshness: Arc<Freshness>,
    completed: oneshot::Sender<()>,
}

impl Delivery {
    pub async fn transmit<E>(self, send: impl Future<Output = Result<(), E>>) -> Result<(), E> {
        if self.freshness.is_current(self.epoch) {
            send.await?;
            if self.freshness.is_current(self.epoch) {
                self.freshness.record_delivery(self.epoch);
            }
        }
        let _ = self.completed.send(());
        Ok(())
    }
}

pub struct StampedPacket {
    packet: WorkerEvent,
    ingress: Option<u64>,
}

pub struct Incoming {
    send: mpsc::Sender<StampedPacket>,
    freshness: Arc<Freshness>,
}

impl Incoming {
    pub async fn send(&self, packet: WorkerEvent) -> Result<()> {
        let ingress = self.freshness.fresh_epoch();
        self.send
            .send(StampedPacket { packet, ingress })
            .await
            .context("Session closed")
    }
}

enum Command {
    Status {
        text: String,
        kind: StatusKind,
    },
    RemoteClear {
        ingress: Option<u64>,
    },
    RemoteBatch {
        seq: u64,
        updates: Vec<Update>,
        ingress: Option<u64>,
    },
}

pub enum Packet {
    Frame(VideoFrame, Delivery),
    Control(Control),
}

pub struct Peer {
    pub incoming: Incoming,
    pub outgoing: mpsc::Receiver<Packet>,
    pub ready: watch::Receiver<bool>,
}

pub struct Session<'a> {
    opts: &'a Options,
    // None while the serial command executor is busy.
    last_activity: Mutex<Option<tokio::time::Instant>>,
    trace: &'a Trace,
    start: Instant,
    outgoing: mpsc::Sender<Packet>,
    ready: watch::Sender<bool>,
    freshness: Arc<Freshness>,
    confirm: ConfirmHub,
    confirm_timeout: Duration,
    journal: Journal,
    pending: Mutex<HashMap<String, SubmissionId>>,
    startup_timeout: Duration,
    ice: Arc<Mutex<IceTracker>>,
    observer: Option<mpsc::UnboundedSender<SessionEvent>>,
}

pub fn pair<'a>(
    opts: &'a Options,
    trace: &'a Trace,
    capture: &Capture,
) -> (Session<'a>, mpsc::Receiver<StampedPacket>, Peer) {
    let (send, events) = mpsc::channel(128);
    let (outgoing, receive) = mpsc::channel(8);
    let (ready, connected) = watch::channel(false);
    let freshness = Arc::new(Freshness {
        capture: capture.clone(),
        delivered: Mutex::new(None),
        max_age: Duration::from_secs_f64(1.0 / opts.fps())
            .saturating_mul(2)
            .max(Duration::from_secs(2)),
    });
    let session = Session {
        opts,
        last_activity: Mutex::new(Some(tokio::time::Instant::now())),
        trace,
        start: Instant::now(),
        outgoing,
        ready,
        freshness: freshness.clone(),
        confirm: ConfirmHub::default(),
        confirm_timeout: DEFAULT_CONFIRM_TIMEOUT,
        journal: Journal::default(),
        pending: Mutex::default(),
        startup_timeout: Duration::from_secs(8),
        ice: Arc::new(Mutex::new(IceTracker::default())),
        observer: None,
    };
    (
        session,
        events,
        Peer {
            incoming: Incoming { send, freshness },
            outgoing: receive,
            ready: connected,
        },
    )
}

fn log(trace: &Trace, message: &str) {
    trace.record("activity", &json!({"message": message}));
}

impl Session<'_> {
    fn touch(&self) {
        if self.opts.idle_timeout.is_some()
            && let Some(last) = self.last_activity.lock().unwrap().as_mut()
        {
            *last = tokio::time::Instant::now();
        }
    }

    fn set_working(&self, working: bool) {
        *self.last_activity.lock().unwrap() = (!working).then(tokio::time::Instant::now);
    }

    // This future belongs to just one session. Returning uses the ordinary
    // disconnect path, including release of held input and the desktop overlay.
    async fn idle_disconnect(&self) -> Result<()> {
        let Some(seconds) = self.opts.idle_timeout else {
            return std::future::pending().await;
        };
        self.ready.subscribe().wait_for(|ready| *ready).await?;
        self.touch();
        let limit = Duration::from_secs(u64::from(seconds));
        loop {
            let last = *self.last_activity.lock().unwrap();
            let deadline = last.unwrap_or_else(tokio::time::Instant::now) + limit;
            if deadline <= tokio::time::Instant::now() {
                let reason = format!("Disconnected after {seconds}s of inactivity");
                self.notify(SessionEvent::Status {
                    text: reason,
                    tone: Tone::Info,
                });
                return Ok(());
            }
            tokio::time::sleep_until(deadline).await;
        }
    }

    pub(crate) fn with_journal(mut self, journal: Journal) -> Self {
        self.journal = journal;
        self
    }
    pub fn with_observer(mut self, observer: mpsc::UnboundedSender<SessionEvent>) -> Self {
        self.observer = Some(observer);
        self
    }

    pub(crate) fn with_ice_tracker(mut self, ice: Arc<Mutex<IceTracker>>) -> Self {
        self.ice = ice;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_confirm_timeout(mut self, timeout: Duration) -> Self {
        self.confirm_timeout = timeout;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_startup_timeout(mut self, timeout: Duration) -> Self {
        self.startup_timeout = timeout;
        self
    }

    fn notify(&self, event: SessionEvent) {
        if let Some(observer) = &self.observer {
            let _ = observer.send(event);
        }
    }

    async fn event(&self, event: protocol::ClientEvent) -> Result<()> {
        let permit = self.outgoing.reserve().await.context("Peer closed")?;
        if let protocol::ClientEvent::Text {
            event_id,
            submission_id,
            ..
        } = &event
        {
            let mut pending = self.pending.lock().unwrap();
            ensure!(pending.len() < 1024, "Too many unacknowledged submissions");
            pending.insert(event_id.clone(), submission_id.clone());
            self.touch();
        }
        self.trace.record("out", &event);
        permit.send(Packet::Control(Control::DcSend { event }));
        Ok(())
    }

    async fn frames(&self) -> Result<()> {
        // A still can only come from the running media stream. Never give the
        // control endpoint a desktop capture handle or retain a frame for it.
        let (requests, mut snapshots) = mpsc::channel(1);
        self.notify(SessionEvent::Snapshots(requests));
        let mut capture = self.freshness.capture.clone();
        let period = Duration::from_secs_f64(1.0 / self.opts.fps());

        let mut failures = 0;
        loop {
            let start = Instant::now();
            let target = capture.wait_target().await?;
            let epoch = target.epoch();
            let frame = capture.frame_target(&target).await;
            if !self.freshness.is_current(epoch) {
                continue;
            }
            let frame = match frame {
                Ok(frame) => frame,
                Err(e) => {
                    *self.freshness.delivered.lock().unwrap() = None;
                    failures += 1;
                    if failures >= 3 {
                        return Err(e.context("Screen capture failed three times, disconnecting"));
                    }
                    tracing::warn!(attempt = failures, io_kind = ?crate::failure::io_kind(&e), "retrying screen capture");
                    sleep(Duration::from_millis(150)).await;
                    continue;
                }
            };
            failures = 0;
            let permit = self.outgoing.reserve().await.context("Peer closed")?;
            if !self.freshness.is_current(epoch) {
                continue;
            }
            let (completed, delivered) = oneshot::channel();
            let snapshot = snapshots
                .try_recv()
                .ok()
                .map(|reply| (reply, frame.clone()));
            permit.send(Packet::Frame(
                frame,
                Delivery {
                    epoch,
                    freshness: self.freshness.clone(),
                    completed,
                },
            ));
            // Dropping an obsolete or failed packet also frees the producer.
            let sent = timeout(Duration::from_secs(4), delivered)
                .await
                .context("Frame delivery stalled")?;
            if let Some((reply, image)) = snapshot
                && sent.is_ok()
                && self.freshness.fresh_epoch() == Some(epoch)
            {
                let _ = reply.send(image);
            }
            tokio::select! {
                changed = capture.display_changed() => changed?,
                _ = sleep(period.saturating_sub(start.elapsed())) => {}
            }
        }
    }

    async fn receive(
        &self,
        mut input: mpsc::Receiver<StampedPacket>,
        commands: mpsc::Sender<Command>,
        mut journal: Journal,
    ) -> Result<()> {
        let mut batch_seq: u64 = 0;
        while let Some(StampedPacket { packet, ingress }) = input.recv().await {
            match packet {
                WorkerEvent::VoiceActivity => self.touch(),
                WorkerEvent::IceState { state } => self.ice.lock().unwrap().record_state(state),
                WorkerEvent::Stats { .. } => self.trace.record("stats", &packet),
                WorkerEvent::MicLevel { level } => {
                    self.notify(SessionEvent::MicLevel(if level.is_finite() {
                        (level as f32).clamp(0., 1.)
                    } else {
                        0.
                    }))
                }
                WorkerEvent::Log { message } => {
                    log(self.trace, &message);
                    self.notify(SessionEvent::Log(message));
                }
                WorkerEvent::Fatal { message } => bail!("{message}"),
                WorkerEvent::Offer { .. } => bail!("Unexpected media offer"),
                WorkerEvent::DcOpen => self.trace.record("channel", &json!({"state":"open"})),
                WorkerEvent::DcClosed => {
                    self.trace.record("channel", &json!({"state":"closed"}));
                    break;
                }
                WorkerEvent::DcRecv { raw } => {
                    let event: RemoteEvent =
                        protocol::decode(raw.as_bytes()).context("Invalid Skydive event")?;
                    self.trace.record_incoming(&raw);
                    match &event {
                        RemoteEvent::Other => continue,
                        RemoteEvent::Closed(status) | RemoteEvent::Error(status)
                            if status.authentication_lost() =>
                        {
                            return Err(crate::auth::SignInRequired.into());
                        }
                        RemoteEvent::Error(_) => {
                            return Err(protocol::server::ServiceFailure.into());
                        }
                        RemoteEvent::Closed(status) if status.failed() => {
                            return Err(protocol::server::ServiceFailure)
                                .context("Skydive closed the session");
                        }
                        RemoteEvent::Created { .. } | RemoteEvent::Closed(_) => (),
                        _ => {
                            ensure!(
                                *self.ready.borrow(),
                                "Received a command before session.created"
                            );
                            if !matches!(event, RemoteEvent::Commands { .. }) {
                                self.touch();
                            }
                        }
                    }
                    let command = match event {
                        RemoteEvent::Created { session } => {
                            ensure!(!*self.ready.borrow(), "Duplicate session.created");
                            journal.verify(session.as_ref())?;
                            self.notify(SessionEvent::Tasks {
                                revision: journal.snapshot.revision(),
                                tasks: journal.snapshot.tasks(),
                                changed: vec![],
                            });
                            self.ready.send_replace(true);
                            self.notify(SessionEvent::Connected);
                            self.notify(SessionEvent::Log("Connected to Skydive".into()));
                            continue;
                        }
                        RemoteEvent::Closed(status) => {
                            let reason = status.reason.as_deref().unwrap_or_default();
                            if !reason.is_empty() {
                                self.notify(SessionEvent::Log(format!("Session closed: {reason}")));
                            }
                            break;
                        }
                        RemoteEvent::Accepted {
                            client_event_id,
                            submission_id,
                            delivery: protocol::server::Delivery::InferenceTransport,
                        } => {
                            if let Some(expected) = self
                                .pending
                                .lock()
                                .unwrap()
                                .remove(client_event_id.as_str())
                            {
                                ensure!(
                                    submission_id.as_ref().is_none_or(|id| id == &expected),
                                    "Mismatched submission acknowledgment"
                                );
                                self.notify(SessionEvent::Observed(Event::Accepted {
                                    submission_id: expected,
                                }));
                            }
                            continue;
                        }
                        RemoteEvent::Accepted {
                            delivery: protocol::server::Delivery::Other,
                            ..
                        } => continue,
                        RemoteEvent::Memory(update) => {
                            let Some(commit) = journal.apply(*update)? else {
                                continue;
                            };
                            self.notify(SessionEvent::Tasks {
                                revision: commit.revision,
                                tasks: journal.snapshot.tasks(),
                                changed: commit.changed,
                            });
                            self.event(protocol::ClientEvent::committed(
                                commit.update_id,
                                commit.revision,
                            ))
                            .await?;
                            continue;
                        }
                        RemoteEvent::Commands { updates } => {
                            batch_seq += 1;
                            tracing::debug!(
                                batch_seq,
                                updates = updates.len(),
                                "received Skydive commands"
                            );
                            for (idx, update) in updates.iter().enumerate() {
                                if let Update::Ready { command, .. } = update
                                    && let Some(cancel) = &command.cancel
                                {
                                    self.confirm.cancel((batch_seq, idx), cancel.target());
                                }
                            }
                            Command::RemoteBatch {
                                seq: batch_seq,
                                updates,
                                ingress,
                            }
                        }
                        RemoteEvent::Cancel(cancel) => {
                            batch_seq += 1;
                            self.confirm.cancel((batch_seq, 0), cancel.target());
                            Command::Status {
                                text: String::new(),
                                kind: StatusKind::Message(Tone::Info),
                            }
                        }
                        RemoteEvent::Clear => Command::RemoteClear { ingress },
                        RemoteEvent::Label { title, text, label } => {
                            let text = title.or(text).or(label).unwrap_or_default();
                            Command::Status {
                                text,
                                kind: StatusKind::Message(Tone::Info),
                            }
                        }
                        RemoteEvent::SafetyStarted => Command::Status {
                            text: "Safety check…".into(),
                            kind: StatusKind::SafetyCheck,
                        },
                        RemoteEvent::SafetyFinished {
                            outcome,
                            explanation,
                        } => {
                            let blocked = matches!(outcome, SafetyOutcome::Blocked);
                            if blocked {
                                self.confirm.resolve(None, false);
                            }
                            if blocked {
                                let why = explanation.as_deref().unwrap_or("Action blocked");
                                Command::Status {
                                    text: format!("Blocked: {why}"),
                                    kind: StatusKind::SafetyBlocked,
                                }
                            } else {
                                Command::Status {
                                    text: String::new(),
                                    kind: StatusKind::SafetyFinished,
                                }
                            }
                        }
                        RemoteEvent::Other | RemoteEvent::Error(_) => continue,
                    };
                    commands
                        .try_send(command)
                        .context("Command backlog exceeded")?;
                }
            }
        }
        Ok(())
    }

    async fn commands(
        &self,
        backend: &mut Backend,
        mut queue: mpsc::Receiver<Command>,
    ) -> Result<()> {
        let mut executed = HashSet::new();
        let mut streaming = HashMap::new();
        while let Some(command) = queue.recv().await {
            match command {
                Command::Status { text, kind } => {
                    let tone = kind.tone();
                    backend.display_status(&text, kind).await;
                    self.notify(SessionEvent::Status { text, tone });
                }
                Command::RemoteClear { ingress } => {
                    if !self.freshness.is_current(0)
                        && let Err(error) = self.freshness.authorize(ingress)
                    {
                        let message = format!("Ignored annotations.clear: {error}");
                        log(self.trace, &message);
                        self.notify(SessionEvent::Log(message));
                        continue;
                    }
                    if backend.screen.ink {
                        backend
                            .execute(&json!({"type":"annotations.clear"}))
                            .await?;
                        self.notify(SessionEvent::Cleared);
                    }
                }
                Command::RemoteBatch {
                    seq,
                    updates,
                    ingress,
                } => {
                    let mut results = Vec::new();
                    let mut input_status = Ok(());
                    let mut stop = false;
                    let mut batch_denied = false;
                    for (idx, update) in updates.iter().enumerate() {
                        let Update::Ready {
                            command_id,
                            command,
                        } = update
                        else {
                            if self.opts.idle_timeout.is_some()
                                && let Update::Begin {
                                    command_id: Some(id),
                                    command_type,
                                    command,
                                } = update
                                && !executed.contains(id.as_str())
                            {
                                let active =
                                    streaming.entry(id.as_str().to_owned()).or_insert(false);
                                if let Some(kind) = command
                                    .as_ref()
                                    .and_then(|c| c.kind.as_deref())
                                    .or(command_type.as_deref())
                                {
                                    *active = !matches!(kind, "computer.wait" | "computer.sleep");
                                }
                                if *active {
                                    self.touch();
                                }
                            }
                            continue;
                        };
                        let id = command_id.as_str();
                        if !executed.insert(id.to_owned()) {
                            continue;
                        }
                        streaming.remove(id);
                        let cmd = &command.payload;
                        let kind = command.kind.as_str();
                        let working = self.opts.idle_timeout.is_some()
                            && !matches!(kind, "computer.wait" | "computer.sleep");
                        if working {
                            self.set_working(true);
                        }
                        stop |= matches!(kind, "computer.stop" | "computer.hangup");
                        let reply = ink::is_reply(cmd);
                        let authorized = self.freshness.authorize(ingress);
                        let always_allowed = matches!(
                            kind,
                            "computer.release"
                                | "computer.hangup"
                                | "computer.stop"
                                | "computer.confirm.cancel"
                        );
                        let result = if batch_denied && !always_allowed {
                            Err(anyhow!("Skipped after unapproved confirmation"))
                        } else if kind == "computer.confirm" {
                            let res = if authorized.is_ok() {
                                self.confirm_command(backend, id, (seq, idx), cmd).await
                            } else {
                                authorized
                            };
                            if res.is_err() {
                                batch_denied = true;
                            }
                            res
                        } else if authorized.is_ok() || always_allowed {
                            backend.execute(cmd).await
                        } else {
                            authorized
                        };
                        if working {
                            self.set_working(false);
                        }
                        self.notify(SessionEvent::Observed(Event::Command {
                            command_id: id.into(),
                            succeeded: result.is_ok(),
                        }));
                        results.push(protocol::result(id, self.start, result.is_ok()));
                        let reply_text = if reply {
                            // Keep X11 placement instructions out of replies.
                            let strip_x11 = backend.capture.is_x11();
                            cmd["text"].as_str().map(|text| {
                                if strip_x11 {
                                    crate::backend::x11::caption_text(text)
                                } else {
                                    text
                                }
                            })
                        } else {
                            None
                        };
                        match result {
                            Err(e) if e.is::<crate::backend::ControlUnavailable>() => {
                                return Err(e);
                            }
                            Err(e) => {
                                tracing::warn!(batch=seq,index=idx,io_kind=?crate::failure::io_kind(&e),causes=e.chain().count(),"Desktop command failed");
                                let message = format!("{kind}: {e:#}");
                                self.trace
                                    .record("failure", &json!({"command_id":id,"message":message}));
                                self.notify(SessionEvent::Log(format!(
                                    "Command failed: {message}"
                                )));
                                // Report the failed command and any held modifiers before
                                // exiting. Never attempt the rest of an unsafe batch.
                                if let Err(unavailable) = backend.check_input() {
                                    input_status = Err(e
                                        .context(crate::backend::ControlUnavailable::Input)
                                        .context(unavailable));
                                    break;
                                }
                            }
                            Ok(()) if reply => {
                                let text = reply_text.unwrap_or_default();
                                if !text.trim().is_empty() {
                                    self.notify(SessionEvent::Reply(text.to_owned()));
                                }
                            }
                            Ok(()) => {}
                        }
                    }
                    if !results.is_empty() {
                        let sent = self
                            .event(protocol::acknowledgment(results, backend.modifiers()))
                            .await;
                        crate::failure::with_cleanup(
                            input_status,
                            sent,
                            "Reporting command results",
                        )?;
                    }
                    backend.check_input()?;
                    ensure!(
                        backend.capture.current_epoch().is_some(),
                        "Display unavailable"
                    );
                    if stop {
                        sleep(Duration::from_millis(250)).await;
                        break;
                    }
                }
            }
        }
        Ok(())
    }

    async fn clear_overlay(&self, renderer: Option<&Renderer>) -> Result<()> {
        if let Some(renderer) = renderer {
            renderer
                .apply(&json!({"type":"annotations.clear"}))
                .await
                .context("Clearing annotations")?;
            renderer
                .status("", Tone::Info)
                .await
                .context("Clearing overlay status")?;
        }
        Ok(())
    }

    async fn control(
        &self,
        mut commands: mpsc::Receiver<ControlCommand>,
        renderer: Option<Renderer>,
    ) -> Result<()> {
        let mut ready = self.ready.subscribe();
        while let Some(command) = commands.recv().await {
            self.touch();
            match command {
                ControlCommand::Disconnect => break,
                ControlCommand::Mic(enabled) => {
                    self.outgoing
                        .send(Packet::Control(Control::Mic { enabled }))
                        .await
                        .context("Peer closed")?;
                }
                ControlCommand::SetOverlayVisible(visible) => {
                    let result = match &renderer {
                        Some(renderer) => renderer.set_visible(visible).await,
                        None => Err(anyhow!("No desktop overlay available")),
                    };
                    match result {
                        Ok(()) => {
                            self.notify(SessionEvent::OverlayVisible(visible));
                            self.notify(SessionEvent::Status {
                                text: if visible {
                                    "Overlay ink shown".into()
                                } else {
                                    "Overlay ink hidden".into()
                                },
                                tone: Tone::Info,
                            });
                        }
                        Err(error) => {
                            self.notify(SessionEvent::OverlayVisible(!visible));
                            self.notify(SessionEvent::Failure(
                                error.context("Changing overlay visibility"),
                            ));
                        }
                    }
                }
                ControlCommand::ClearOverlay => match self.clear_overlay(renderer.as_ref()).await {
                    Ok(()) => self.notify(SessionEvent::Cleared),
                    Err(error) => self.notify(SessionEvent::Failure(error)),
                },
                ControlCommand::Typewriter(enabled) => {
                    if let Some(renderer) = &renderer
                        && let Err(error) = renderer.set_typewriter(enabled).await
                    {
                        self.notify(SessionEvent::Failure(
                            error.context("Updating reply animation"),
                        ));
                    }
                }
                ControlCommand::Submit(Submission { text, id }) => {
                    if !*ready.borrow() && ready.wait_for(|r| *r).await.is_err() {
                        break;
                    }
                    self.event(protocol::text_event(&text, id)).await?;
                }
                ControlCommand::ConfirmResponse {
                    command_id,
                    approved,
                } => {
                    self.confirm.resolve(Some(&command_id), approved);
                }
            }
        }
        Ok(())
    }

    async fn startup(&self) -> Result<()> {
        let mut ready = self.ready.subscribe();
        timeout(self.startup_timeout, ready.wait_for(|r| *r))
            .await
            .map_err(|_| {
                let base = "No session.created message within 8 seconds";
                anyhow!("{}", self.ice.lock().unwrap().format_startup_error(base))
            })??;
        std::future::pending().await
    }

    #[cfg(test)]
    pub(crate) fn test_delivery(&self, epoch: u64) -> (Delivery, oneshot::Receiver<()>) {
        let (completed, wait) = oneshot::channel();
        (
            Delivery {
                epoch,
                freshness: self.freshness.clone(),
                completed,
            },
            wait,
        )
    }

    pub async fn run(
        mut self,
        backend: &mut Backend,
        input: mpsc::Receiver<StampedPacket>,
        control: mpsc::Receiver<ControlCommand>,
    ) -> Result<()> {
        let journal = std::mem::take(&mut self.journal);
        let (send, commands) = mpsc::channel(256);
        let renderer = backend.renderer.clone();
        if renderer.is_some() {
            self.notify(SessionEvent::OverlayVisible(true));
        }
        tokio::select! {
            result = self.receive(input, send,journal) => result,
            result = self.commands(backend, commands) => result,
            result = self.freshness.capture.x11_layout_changed() => result,
            result = self.frames() => result,
            result = self.startup() => result,
            result = self.idle_disconnect(), if self.opts.idle_timeout.is_some() => result,
            result = self.control(control, renderer) => result,
        }
    }
}

#[cfg(test)]
mod tests;
