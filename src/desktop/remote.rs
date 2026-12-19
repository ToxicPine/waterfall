//! External requests enter the same Relm component as keyboard and pill input.
//! No session, credential or confirmation handle crosses the bus.
use super::*;
use crate::control::{
    authority::{Authority, Permission},
    bus::{Answer, Input, Server},
    *,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use tokio::sync::mpsc::error::TrySendError;

fn queue_failure(error: &TrySendError<()>) -> Failure {
    match error {
        TrySendError::Full(()) => Failure::Busy,
        TrySendError::Closed(()) => Failure::Unavailable,
    }
}

pub(super) fn command_failure(error: anyhow::Error) -> Failure {
    if let Some(cause) = error.downcast_ref::<TrySendError<()>>() {
        return queue_failure(cause);
    }
    crate::failure::report("dispatching external command", None, &error);
    Failure::Unavailable
}

#[derive(Default)]
pub(super) struct Remote {
    bus: Option<Server>,
    access: Authority,
    session_id: Option<SessionId>,
    muted_by_controller: bool,
    tasks: Vec<Task>,
    revision: Option<u64>,
    previous: Option<(Phase, Option<bool>)>,
    pub snapshots: Option<crate::session::Snapshots>,
    pending: Option<(String, Answer)>,
    generation: u64,
}

impl Remote {
    pub fn open(app: &gtk::Application, sender: &ComponentSender<Desktop>) -> Result<Self> {
        let path = crate::config::default_state_dir()
            .context("Missing state directory")?
            .join("control.toml");
        let access = Authority::open(path)?;
        let conn = app.dbus_connection().context("Session bus unavailable")?;
        let input = sender.input_sender().clone();
        let bus = Server::register(conn, move |request| {
            let _ = input.send(Msg::Remote(request));
        })?;
        Ok(Self {
            access,
            bus: Some(bus),
            ..Self::default()
        })
    }
    pub fn shutdown(&mut self) {
        if self.bus.take().is_some()
            && let Err(e) = self.access.shutdown()
        {
            crate::failure::report("closing external access", None, &e);
        }
    }
    pub fn settings(&self) -> Settings {
        Settings::Access(self.bus.as_ref().map(|_| self.access.permissions()))
    }
    pub fn attached(&self) -> bool {
        self.access.attached()
    }
    pub fn controlled(&self) -> bool {
        self.access.holder().is_some()
    }
    pub fn publish(&self, event: Event) {
        if let Some(bus) = &self.bus {
            for peer in &self.access.observers {
                bus.emit(peer, &event);
            }
        }
    }
    pub fn begin(&mut self) {
        self.session_id = Some(SessionId::new());
    }
    pub fn clear_account(&mut self) {
        self.reset();
        self.access.observers.clear();
        self.access.viewers.clear();
    }
    pub fn tasks(&mut self, revision: u64, tasks: Vec<Task>, changed: Vec<Task>) {
        self.tasks = tasks;
        self.revision = Some(revision);
        for task in changed {
            if let Some(session_id) = self.session_id {
                self.publish(Event::Task {
                    session_id,
                    revision,
                    task,
                });
            }
        }
    }
    fn cancel_snapshot(&mut self, reason: Failure) {
        if let Some((_, answer)) = self.pending.take() {
            let _ = answer.send(Err(reason));
        }
    }
    pub fn stop_capture(&mut self) {
        self.cancel_snapshot(Failure::NotReady);
        self.snapshots = None;
        self.access.viewers.clear();
    }
    pub fn reset(&mut self) {
        self.stop_capture();
        self.session_id = None;
        self.muted_by_controller = false;
        self.tasks.clear();
        self.revision = None;
    }
    fn status(state: &AppState) -> (Phase, Option<bool>) {
        (
            state.phase(),
            state.run().and_then(|run| run.mic).map(|on| !on),
        )
    }
    pub fn changed(&mut self, state: &AppState, failure: Option<SessionFailure>) {
        let current = Self::status(state);
        if self.previous.replace(current) != Some(current) {
            self.publish(Event::Session {
                session_id: self.session_id,
                phase: current.0,
                muted: current.1,
                failure,
            });
        }
    }
    pub fn snapshot_ready(&mut self, id: u64, result: Result<String>) {
        if self.generation == id
            && let Some((_, answer)) = self.pending.take()
        {
            let _ = answer.send(
                result
                    .map(|jpeg_base64| Reply::Snapshot { jpeg_base64 })
                    .map_err(|e| {
                        crate::failure::report("capturing external snapshot", None, &e);
                        Failure::Unavailable
                    }),
            );
        }
    }
}
impl Desktop {
    pub(super) fn permission(&mut self, which: Permission, on: bool) -> Result<()> {
        if matches!(which, Permission::Control) && !on {
            return self.interrupt(Reason::PermissionWithdrawn);
        }
        if matches!(which, Permission::Screenshots) && !on {
            self.remote.cancel_snapshot(Failure::PermissionDenied);
        }
        let saved = self.remote.access.set(which, on);
        self.settings.emit(self.remote.settings());
        saved
    }
    pub(super) fn interrupt(&mut self, reason: Reason) -> Result<()> {
        if !self.remote.controlled()
            && matches!(reason, Reason::ControllerLost | Reason::LocalTakeover)
        {
            return Ok(());
        }
        if let Some((peer, _)) = &self.remote.pending
            && self.remote.access.holder() == Some(peer)
        {
            self.remote.cancel_snapshot(Failure::Revoked(reason));
        }
        if self.remote.controlled() || reason == Reason::ForceStop {
            self.stop(true);
        }
        if self.remote.bus.is_none() {
            return Ok(());
        }
        let (revoked, saved) = self.remote.access.interrupt(reason);
        if let Some((peer, record)) = revoked
            && let Some(bus) = &self.remote.bus
        {
            bus.emit(&peer, &Event::Revoked(record));
        }
        if reason == Reason::ForceStop
            && let Some(stop) = self.remote.access.latest()
        {
            self.remote.publish(Event::ForceStopped(stop));
        }
        self.settings.emit(self.remote.settings());
        saved
    }
    pub(super) fn remote_input(
        &mut self,
        input: Input,
        sender: &ComponentSender<Self>,
    ) -> Result<()> {
        match input {
            Input::Lost(peer) => {
                self.remote.access.observers.remove(&peer);
                self.remote.access.viewers.remove(&peer);
                if self
                    .remote
                    .pending
                    .as_ref()
                    .is_some_and(|(who, _)| who == &peer)
                {
                    self.remote.pending = None;
                }
                if self.remote.access.holder() == Some(&peer) {
                    self.interrupt(Reason::ControllerLost)?;
                }
            }
            Input::Call {
                peer,
                connected,
                call,
                answer,
            } => {
                if connected.is_cancelled() {
                    return Ok(());
                }
                if matches!(call, Call::Snapshot) {
                    let r = &mut self.remote;
                    let failure = if !r.access.permissions().screenshots {
                        Failure::PermissionDenied
                    } else if r.pending.is_some() {
                        Failure::Busy
                    } else if let Some(requests) = &r.snapshots
                        && self.state.phase() == Phase::Live
                    {
                        let (request, frame) = tokio::sync::oneshot::channel();
                        match requests.try_reserve() {
                            Ok(slot) => slot.send(request),
                            Err(error) => {
                                let _ = answer.send(Err(queue_failure(&error)));
                                return Ok(());
                            }
                        }
                        #[cfg(test)]
                        eprintln!("snapshot pending");
                        if r.access.viewers.insert(peer.clone()) {
                            self.window.present();
                        }
                        r.generation += 1;
                        let id = r.generation;
                        r.pending = Some((peer, answer));
                        sender.oneshot_command(async move {
                            let result = async {
                                let image = tokio::time::timeout(Duration::from_secs(5), frame)
                                    .await
                                    .context("Snapshot deadline exceeded")?
                                    .context("Shared frame unavailable")?;
                                Ok(STANDARD.encode(image.jpeg()?))
                            }
                            .await;
                            Msg::Snapshot(id, result)
                        });
                        return Ok(());
                    } else {
                        Failure::NotReady
                    };
                    let _ = answer.send(Err(failure));
                } else {
                    let _ = answer.send(self.request(&peer, call, sender));
                }
            }
        }
        Ok(())
    }
    fn request(
        &mut self,
        peer: &str,
        call: Call,
        sender: &ComponentSender<Self>,
    ) -> Result<Reply, Failure> {
        let a = &mut self.remote.access;
        let p = a.permissions();
        match call {
            Call::Capabilities => {
                return Ok(Reply::Capabilities {
                    version: 1,
                    observation: p.observation,
                    screenshots: p.screenshots,
                    control: p.control,
                    task_operations: vec![],
                });
            }
            Call::Status(lease) => {
                return Ok(Reply::Status {
                    revoked: a.status(peer, lease.lease_id)?,
                    last_force_stop: a.latest(),
                });
            }
            Call::State | Call::Subscribe if !p.observation => {
                return Err(Failure::PermissionDenied);
            }
            Call::State => {
                let (phase, muted) = Remote::status(&self.state);
                return Ok(Reply::State(State {
                    session_id: self.remote.session_id,
                    phase,
                    muted,
                    tasks: self.remote.tasks.clone(),
                    revision: self.remote.revision,
                    last_force_stop: a.latest(),
                }));
            }
            Call::Subscribe => {
                if !self.state.signed_in() {
                    return Err(Failure::NotReady);
                }
                if a.observers.insert(peer.to_owned()) {
                    self.window.present();
                }
            }
            Call::Acquire => {
                if (!self.state.signed_in() || self.state.blocked()) && p.control {
                    return Err(Failure::NotReady);
                }
                let lease_id = a.acquire(peer)?;
                self.window.present();
                return Ok(Reply::Lease {
                    lease_id,
                    last_force_stop: a.latest(),
                });
            }
            Call::Start(lease) => {
                a.check(peer, lease.lease_id)?;
                if !matches!(self.state, AppState::Ready(_)) {
                    return Err(Failure::NotReady);
                }
                self.start(None, sender).map_err(command_failure)?;
            }
            Call::Stop(lease) => {
                a.check(peer, lease.lease_id)?;
                self.stop(true);
            }
            Call::Submit(ref text) | Call::Context(ref text) => {
                a.check(peer, text.lease_id)?;
                let input = if matches!(call, Call::Submit(_)) {
                    Submission::text(&text.text)
                } else {
                    Submission::context(&text.text)
                }
                .map_err(|_| Failure::InvalidParams)?;
                let submission_id = input.id.clone();
                let run = self
                    .state
                    .run()
                    .filter(|r| r.phase == SessionPhase::Live)
                    .ok_or(Failure::NotReady)?;
                run.send(ControlCommand::Submit(input))
                    .map_err(command_failure)?;
                return Ok(Reply::Receipt { submission_id });
            }
            Call::Mute(mute) => {
                a.check(peer, mute.lease_id)?;
                let run = self
                    .state
                    .run()
                    .filter(|r| r.phase == SessionPhase::Live)
                    .ok_or(Failure::NotReady)?;
                if run.mic.ok_or(Failure::NotReady)? == mute.muted {
                    if !mute.muted && !self.remote.muted_by_controller {
                        return Err(Failure::PermissionDenied);
                    }
                    self.action(Action::Mute, sender).map_err(command_failure)?;
                    self.remote.muted_by_controller = mute.muted;
                }
            }
            Call::Snapshot | Call::Unknown => return Err(Failure::MethodNotFound),
        }
        Ok(Reply::Ok)
    }
}
