//! One pending approval at a time, including cancellation while a batch is queued.
use super::{Backend, Session, SessionEvent, Tone};
use anyhow::{Result, bail};
use serde_json::{Value, json};
use std::{collections::HashSet, sync::Mutex, time::Duration};
use tokio::{
    sync::{mpsc, oneshot},
    time::timeout,
};
pub const DEFAULT_CONFIRM_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfirmRequest {
    pub command_id: String,
    pub title: String,
    pub detail: Option<String>,
}

fn clean_single_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn clean_detail_text(text: &str) -> String {
    text.lines()
        .map(clean_single_line)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn confirm_title(cmd: &Value) -> String {
    const TITLE_KEYS: &[&str] = &[
        "title",
        "prompt",
        "text",
        "message",
        "description",
        "action",
    ];
    TITLE_KEYS
        .iter()
        .find_map(|key| cmd[*key].as_str().map(clean_single_line))
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "Action confirmation requested".to_owned())
}

fn confirm_detail(cmd: &Value, title: &str) -> Option<String> {
    const DETAIL_KEYS: &[&str] = &[
        "description",
        "message",
        "body",
        "detail",
        "reason",
        "text",
        "action",
    ];
    DETAIL_KEYS
        .iter()
        .find_map(|key| cmd[*key].as_str().map(clean_detail_text))
        .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case(title))
}

impl ConfirmRequest {
    pub fn from_command(command_id: &str, cmd: &Value) -> Self {
        let title = confirm_title(cmd);
        let detail = confirm_detail(cmd, &title);
        Self {
            command_id: command_id.to_owned(),
            title,
            detail,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ConfirmOutcome {
    Approved,
    Denied,
    Canceled,
    TimedOut,
}

impl ConfirmOutcome {
    fn as_str(self) -> &'static str {
        match self {
            Self::Approved => "approved",
            Self::Denied => "denied",
            Self::Canceled => "canceled",
            Self::TimedOut => "timed_out",
        }
    }
}

struct PendingConfirm {
    command_id: String,
    seq: (u64, usize),
    responder: oneshot::Sender<ConfirmOutcome>,
}

#[derive(Default)]
struct ConfirmHubState {
    latest_cancel_seq: (u64, usize),
    canceled_ids: HashSet<String>,
    pending: Option<PendingConfirm>,
}

#[derive(Default)]
pub(super) struct ConfirmHub {
    state: Mutex<ConfirmHubState>,
}

impl ConfirmHub {
    pub(super) fn register(
        &self,
        command_id: &str,
        seq: (u64, usize),
    ) -> Result<oneshot::Receiver<ConfirmOutcome>, ConfirmOutcome> {
        let mut state = self.state.lock().unwrap();
        if seq < state.latest_cancel_seq || state.canceled_ids.remove(command_id) {
            return Err(ConfirmOutcome::Canceled);
        }
        let (tx, rx) = oneshot::channel();
        if let Some(prev) = state.pending.replace(PendingConfirm {
            command_id: command_id.to_owned(),
            seq,
            responder: tx,
        }) {
            let _ = prev.responder.send(ConfirmOutcome::Canceled);
        }
        Ok(rx)
    }

    pub(super) fn resolve(&self, command_id: Option<&str>, approved: bool) {
        let mut state = self.state.lock().unwrap();
        if let Some(pending) = state
            .pending
            .take_if(|p| command_id.is_none_or(|id| p.command_id == id))
        {
            let outcome = if approved {
                ConfirmOutcome::Approved
            } else {
                ConfirmOutcome::Denied
            };
            let _ = pending.responder.send(outcome);
        }
    }

    pub(super) fn cancel(&self, seq: (u64, usize), target_id: Option<&str>) {
        let mut state = self.state.lock().unwrap();
        if let Some(target_id) = target_id {
            if state
                .pending
                .as_ref()
                .is_some_and(|pending| pending.command_id == target_id && pending.seq < seq)
            {
                if let Some(pending) = state.pending.take() {
                    let _ = pending.responder.send(ConfirmOutcome::Canceled);
                }
            } else {
                state.canceled_ids.insert(target_id.to_owned());
            }
            return;
        }
        if seq > state.latest_cancel_seq {
            state.latest_cancel_seq = seq;
        }
        if state
            .pending
            .as_ref()
            .is_some_and(|pending| pending.seq < seq)
            && let Some(pending) = state.pending.take()
        {
            let _ = pending.responder.send(ConfirmOutcome::Canceled);
        }
    }

    fn clear(&self, command_id: &str) {
        let mut state = self.state.lock().unwrap();
        if state
            .pending
            .as_ref()
            .is_some_and(|pending| pending.command_id == command_id)
        {
            state.pending = None;
        }
    }
}

struct ConfirmGuard<'a> {
    confirm: &'a ConfirmHub,
    command_id: String,
    observer: Option<&'a mpsc::UnboundedSender<SessionEvent>>,
}

impl Drop for ConfirmGuard<'_> {
    fn drop(&mut self) {
        self.confirm.clear(&self.command_id);
        if let Some(observer) = self.observer {
            let _ = observer.send(SessionEvent::ConfirmPrompt(None));
        }
    }
}

impl Session<'_> {
    pub(super) async fn confirm_command(
        &self,
        backend: &mut Backend,
        id: &str,
        seq: (u64, usize),
        cmd: &Value,
    ) -> Result<()> {
        let request = ConfirmRequest::from_command(id, cmd);
        let rx = match self.confirm.register(id, seq) {
            Ok(rx) => rx,
            Err(_) => {
                self.trace.record(
                    "confirm_result",
                    &json!({"command_id": id, "outcome": ConfirmOutcome::Canceled.as_str()}),
                );
                bail!("Confirmation canceled");
            }
        };
        let guard = ConfirmGuard {
            confirm: &self.confirm,
            command_id: id.to_owned(),
            observer: self.observer.as_ref(),
        };
        self.trace.record(
            "confirm_prompt",
            &json!({"command_id": id, "title": request.title, "detail": request.detail}),
        );
        backend
            .status(&format!("Confirm: {}", request.title), Tone::Warning)
            .await;
        self.notify(SessionEvent::ConfirmPrompt(Some(request.clone())));
        let outcome = match timeout(self.confirm_timeout, rx).await {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(_)) => ConfirmOutcome::Canceled,
            Err(_) => ConfirmOutcome::TimedOut,
        };
        drop(guard);
        backend.status("", Tone::Info).await;
        self.trace.record(
            "confirm_result",
            &json!({"command_id": id, "outcome": outcome.as_str()}),
        );
        match outcome {
            ConfirmOutcome::Approved => {
                let summary = format!("Allowed: {}", request.title);
                self.notify(SessionEvent::Log(summary));
                Ok(())
            }
            ConfirmOutcome::Denied => bail!("Confirmation denied by user"),
            ConfirmOutcome::Canceled => bail!("Confirmation canceled"),
            ConfirmOutcome::TimedOut => bail!("Confirmation timed out"),
        }
    }
}
