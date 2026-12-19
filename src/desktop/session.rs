//! A session owns its channels. A cancelled connection cannot publish into a later one.
use super::*;
use crate::{backend::Backend, protocol::Trace};
use tokio::sync::mpsc;
use tracing::Instrument;

#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum SessionPhase {
    Connecting,
    Live,
    Stopping,
}

pub(super) struct ActiveSession {
    pub phase: SessionPhase,
    pub mic: Option<bool>,
    pub level: f64,
    pub ink: Option<bool>,
    pub id: u64,
    pub cancel: CancellationToken,
    pub control: mpsc::Sender<ControlCommand>,
    pub abort: tokio::task::AbortHandle,
}

pub(super) fn requires_sign_in(error: &anyhow::Error) -> bool {
    error.is::<auth::SignInRequired>()
        || error
            .downcast_ref::<crate::protocol::OfferRejected>()
            .is_some_and(|e| e.0 == reqwest::StatusCode::UNAUTHORIZED)
}

pub(super) async fn check_support() -> Result<()> {
    #[cfg(test)]
    if offline::MOCK.get().is_some() {
        return Ok(());
    }
    crate::process::sibling("waterfall-rtc")?;
    Backend::check_support().await
}

async fn drive(
    opts: Options,
    commands: mpsc::Receiver<ControlCommand>,
    events: mpsc::UnboundedSender<SessionEvent>,
    cancel: CancellationToken,
) -> Result<()> {
    #[cfg(test)]
    if offline::MOCK.get().is_some() {
        return offline::drive(opts, commands, events, cancel).await;
    }
    // Catch deletion, expiry or a changed account before requesting desktop access.
    tokio::select! {
        biased;
        _ = cancel.cancelled() => return Ok(()),
        result = opts.accounts.check_access() => result?,
    }
    crate::process::sibling("waterfall-rtc").context(crate::backend::ControlUnavailable::Input)?;
    let trace = Trace::open(opts.trace.as_deref()).context(tr("Opening protocol trace"))?;
    if opts.mic() || opts.system_audio() || opts.play_audio() {
        ensure!(
            crate::options::executable("pacat").is_some(),
            tr("Install pacat or turn off audio in Preferences")
        );
    }
    let backend = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Ok(()),
        backend = Backend::open(&opts) => backend,
    }
    .context(tr("Opening desktop capture and input"))?;
    crate::media::run(&opts, backend, trace, commands, events, cancel)
        .await
        .context(tr("Running Skydive"))
}

impl ActiveSession {
    pub fn launch(opts: Options, id: u64, sender: &ComponentSender<Desktop>) -> Self {
        let (control, commands) = mpsc::channel(32);
        let (events, mut rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let mic = opts.mic().then_some(true);
        let mut task = relm4::spawn(
            drive(opts, commands, events, cancel.clone())
                .instrument(tracing::info_span!("session", session = id)),
        );
        let abort = task.abort_handle();
        sender.command(move |input, shutdown| {
            shutdown
                .register(async move {
                    // A detached observer must not hold the app in Stopping after the task exits.
                    let outcome = loop {
                        tokio::select! {
                            result = &mut task => break result,
                            event = rx.recv() => {
                                let Some(event) = event else { break task.await };
                                if input.send(Msg::Event(id, event)).is_err() { return; }
                            }
                        }
                    };
                    rx.close();
                    while let Ok(event) = rx.try_recv() {
                        let _ = input.send(Msg::Event(id, event));
                    }
                    let result = outcome
                        .context(tr("Session task terminated"))
                        .and_then(|v| v);
                    let _ = input.send(Msg::Finished(id, result));
                })
                .drop_on_shutdown()
        });
        tracing::info!(session = id, microphone = mic.is_some(), "starting");
        Self {
            phase: SessionPhase::Connecting,
            mic,
            level: 0.,
            ink: None,
            id,
            cancel,
            control,
            abort,
        }
    }
    pub fn stop(&mut self, force: bool) {
        // Normal disconnect goes through the session loop. Emergency stop
        // bypasses queued commands, including a pending confirmation.
        let graceful = !force
            && self.phase == SessionPhase::Live
            && self.control.try_send(ControlCommand::Disconnect).is_ok();
        self.phase = SessionPhase::Stopping;
        let cancel = self.cancel.clone();
        if !graceful {
            cancel.cancel();
        }
        let id = self.id;
        tracing::info!(session = id, force, "stop requested");
        let abort = self.abort.clone();
        relm4::spawn(async move {
            if graceful {
                tokio::time::sleep(Duration::from_secs(2)).await;
                cancel.cancel();
            }
            // Allow the backend to release held input and shut down the peer.
            tokio::time::sleep(Duration::from_secs(4)).await;
            if !abort.is_finished() {
                tracing::error!(session = id, "cleanup deadline exceeded");
                abort.abort();
            }
        });
    }
    pub fn send(&self, cmd: ControlCommand) -> Result<()> {
        ensure!(
            matches!(self.phase, SessionPhase::Live),
            tr("Wait for the session to be ready")
        );
        // Retain the channel error without carrying the user's command in it.
        self.control
            .try_reserve()
            .context(tr("Could not queue the command"))?
            .send(cmd);
        Ok(())
    }
}

impl Desktop {
    pub(super) fn start(
        &mut self,
        prompt: Option<Submission>,
        sender: &ComponentSender<Self>,
    ) -> Result<()> {
        ensure!(
            matches!(self.state, AppState::Ready(_)),
            tr("Sign in and wait for the previous session to finish")
        );
        let mut opts = self.opts.clone();
        opts.session_mic = Some(self.mic);
        opts.session_context = self.context.clone();
        self.serial += 1;
        self.pending_draft = prompt;
        self.state
            .start(|| ActiveSession::launch(opts, self.serial, sender))?;
        self.remote.begin();
        self.app.withdraw_notification("failure");
        self.set_wake_phase();
        self.window.present();
        Ok(())
    }
    pub(super) fn stop(&mut self, force: bool) {
        self.remote.stop_capture();
        if let Some(run) = self.state.run_mut() {
            run.stop(force);
        }
        self.close_confirmation();
    }
    pub(super) fn send(&self, cmd: ControlCommand) -> Result<()> {
        self.state.run().context(tr("Connect first"))?.send(cmd)
    }
    pub(super) fn finished(&mut self, result: Result<()>) {
        use crate::control::SessionFailure;
        let failure = result.as_ref().err().map(SessionFailure::from);
        self.remote.changed(&self.state, failure);
        self.remote.reset();
        self.close_confirmation();
        self.set_wake_phase();
        self.clear_escape();
        if self.clear_context {
            self.context = None;
            self.settings.emit(Settings::ClearContext);
        }
        let lost = matches!(self.state, AppState::RequiresSignIn);
        if lost {
            self.account.emit(Login::Invalidate { stopping: false });
        }
        if let Some(draft) = self.pending_draft.take()
            && !lost
        {
            self.composer.emit(Edit::Restore(draft.text));
        }
        if let Err(error) = result {
            if lost {
                crate::failure::report(
                    "session ended after account loss",
                    Some(self.serial),
                    &error,
                );
            } else if error.is::<auth::AccountUnavailable>() && self.state.signed_in() {
                self.account.emit(Login::Unavailable(error));
            } else {
                let stage = match failure {
                    Some(SessionFailure::DesktopInput | SessionFailure::DesktopPermission) => {
                        tr("Desktop control unavailable")
                    }
                    Some(SessionFailure::TaskRevision)
                        if crate::failure::cleanup_failed(&error) =>
                    {
                        tr("Could not reset task history. Check the state directory.")
                    }
                    Some(SessionFailure::TaskRevision) => {
                        tr("Task history could not be restored. Start a new session.")
                    }
                    _ => tr("Session failed"),
                };
                self.fail(stage, error);
            }
        }
        tracing::info!(session = self.serial, "session closed");
        if matches!(self.state, AppState::Exiting) {
            self.app.quit();
        }
    }
    pub(super) fn event(&mut self, event: SessionEvent, sender: &ComponentSender<Self>) {
        let Some(run) = self.state.run_mut() else {
            return;
        };
        if run.phase == SessionPhase::Stopping {
            return;
        }
        match event {
            SessionEvent::Snapshots(requests) => self.remote.snapshots = Some(requests),
            SessionEvent::Observed(event) => self.remote.publish(event),
            SessionEvent::Tasks {
                revision,
                tasks,
                changed,
            } => self.remote.tasks(revision, tasks, changed),
            SessionEvent::Failure(error) => self.fail(tr("Session error"), error),
            SessionEvent::Connected if run.phase == SessionPhase::Connecting => {
                run.phase = SessionPhase::Live;
                if let Some(input) = self.pending_draft.take()
                    && let Err(error) = run.send(ControlCommand::Submit(input.clone()))
                {
                    self.composer.emit(Edit::Restore(input.text));
                    self.fail(tr("Session error"), error);
                    return;
                }
                tracing::info!(session = run.id, "ready");
                if self.wake.is_some() {
                    self.chime(crate::wake::Chime::Ready);
                }
            }
            SessionEvent::Connected => {}
            SessionEvent::MicLevel(level) => run.level = f64::from(level.clamp(0., 1.)),
            SessionEvent::OverlayVisible(visible) => {
                run.ink = Some(visible);
            }
            SessionEvent::ConfirmPrompt(request) => self.confirm(request, sender),
            SessionEvent::Status {
                text,
                tone: crate::ink::Tone::Error,
            } => self.fail(tr("Session error"), anyhow::anyhow!(text)),
            SessionEvent::Status { text, tone } => {
                if matches!(tone, crate::ink::Tone::Warning) {
                    self.post(
                        "status",
                        tr("Session warning"),
                        Some(tr("Open Waterfall to review activity")),
                        "app.details",
                    );
                }
                self.record(text);
            }
            SessionEvent::Reply(text) => {
                self.remote
                    .publish(crate::control::Event::Reply { text: text.clone() });
                let ink_hidden = run.ink != Some(true);
                self.record(text);
                // The ink layer already displays the reply. Keep Stop accessible.
                if ink_hidden {
                    self.post("status", tr("Reply in Activity"), None, "app.details");
                }
            }
            SessionEvent::Log(text) => self.record(text),
            SessionEvent::Cleared => self.record(tr("Ink cleared").into()),
        }
    }
}
