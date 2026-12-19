//! Outbound Skydive events. Failure diagnostics stay on the client.
use crate::control::SubmissionId;
use serde::{Deserialize, Serialize};
use std::time::Instant;
use uuid::Uuid;

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", deny_unknown_fields)]
pub enum ClientEvent {
    #[serde(rename = "input.text.append")]
    Text {
        event_id: String,
        text: String,
        source: Source,
        submission_id: SubmissionId,
    },
    #[serde(rename = "memory.updated")]
    Committed {
        event_id: String,
        update_id: String,
        revision: u64,
        outcome: CommitOutcome,
    },
    #[serde(rename = "computer.command.results")]
    Results {
        event_id: String,
        results: Vec<CommandResult>,
        held_modifiers: Vec<String>,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommitOutcome {
    Committed,
}

impl ClientEvent {
    pub(crate) fn committed(update_id: String, revision: u64) -> Self {
        Self::Committed {
            event_id: event_id(),
            update_id,
            revision,
            outcome: CommitOutcome::Committed,
        }
    }

    pub fn id(&self) -> &str {
        match self {
            Self::Committed { event_id, .. }
            | Self::Text { event_id, .. }
            | Self::Results { event_id, .. } => event_id,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Typed,
}

#[derive(Serialize, Deserialize)]
pub struct CommandResult {
    command_id: String,
    timestamp: u64,
    #[serde(flatten)]
    outcome: Outcome,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Outcome {
    Succeeded,
    Failed { code: FailureCode },
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum FailureCode {
    ExecutionFailed,
}

fn event_id() -> String {
    format!("evt_{}", Uuid::new_v4().simple())
}

pub fn text_event(text: &str, submission_id: SubmissionId) -> ClientEvent {
    ClientEvent::Text {
        event_id: event_id(),
        text: text.into(),
        source: Source::Typed,
        submission_id,
    }
}

pub fn result(id: &str, start: Instant, succeeded: bool) -> CommandResult {
    CommandResult {
        command_id: id.into(),
        timestamp: start.elapsed().as_micros() as u64,
        outcome: if succeeded {
            Outcome::Succeeded
        } else {
            Outcome::Failed {
                code: FailureCode::ExecutionFailed,
            }
        },
    }
}

pub fn acknowledgment(results: Vec<CommandResult>, modifiers: &[String]) -> ClientEvent {
    ClientEvent::Results {
        event_id: event_id(),
        results,
        held_modifiers: modifiers.to_vec(),
    }
}
