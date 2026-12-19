//! Decode complete Skydive envelopes before changing session or input state.
//! Protocol additions are ignored. A malformed known event is never a no-op.
use serde::Deserialize;
use serde_json::Value;

#[derive(Deserialize)]
#[serde(tag = "type")]
pub(crate) enum Event {
    #[serde(rename = "session.created")]
    Created {
        session: Option<crate::tasks::Created>,
    },
    #[serde(rename = "memory.update")]
    Memory(Box<crate::tasks::Update>),
    #[serde(rename = "session.closed")]
    Closed(ServiceStatus),
    #[serde(rename = "session.error", alias = "error")]
    Error(ServiceStatus),
    #[serde(rename = "input.accepted")]
    Accepted {
        client_event_id: Identifier,
        submission_id: Option<crate::control::SubmissionId>,
        delivery: Delivery,
    },
    #[serde(rename = "computer.commands")]
    Commands { updates: Vec<Update> },
    #[serde(rename = "computer.confirm.cancel")]
    Cancel(Cancel),
    #[serde(rename = "annotations.clear")]
    Clear,
    #[serde(rename = "computer.label.updated")]
    Label {
        title: Option<String>,
        text: Option<String>,
        label: Option<String>,
    },
    #[serde(rename = "computer.safety.started")]
    SafetyStarted,
    #[serde(rename = "computer.safety.finished")]
    SafetyFinished {
        outcome: SafetyOutcome,
        explanation: Option<String>,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Delivery {
    InferenceTransport,
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SafetyOutcome {
    Allowed,
    Blocked,
}

#[derive(Deserialize)]
pub(crate) struct ServiceStatus {
    pub reason: Option<String>,
    code: Option<String>,
    error: Option<ServiceError>,
}

#[derive(Deserialize)]
struct ServiceError {
    code: Option<String>,
}

// The private protocol trace holds the original event. Error reports never
// retain free-form server text, which can include the contents of a request.
#[derive(Debug)]
pub(crate) struct ServiceFailure;
impl std::fmt::Display for ServiceFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Skydive reported a session error")
    }
}
impl std::error::Error for ServiceFailure {}

impl ServiceStatus {
    fn codes(&self) -> impl Iterator<Item = &str> {
        [
            self.reason.as_deref(),
            self.code.as_deref(),
            self.error.as_ref().and_then(|e| e.code.as_deref()),
        ]
        .into_iter()
        .flatten()
    }

    pub fn failed(&self) -> bool {
        self.error
            .as_ref()
            .and_then(|error| error.code.as_deref())
            .is_some_and(|code| !code.is_empty())
            || self.codes().any(|code| code.ends_with("_error"))
    }

    // A message, label or reply containing one of these words has no authority.
    pub fn authentication_lost(&self) -> bool {
        self.codes().any(|code| {
            matches!(
                code,
                "unauthorized"
                    | "authentication_error"
                    | "invalid_token"
                    | "token_expired"
                    | "token_revoked"
            )
        })
    }
}

#[derive(Deserialize)]
pub(crate) struct Cancel {
    target_command_id: Option<String>,
    confirm_id: Option<String>,
    command_id: Option<String>,
}

impl Cancel {
    pub fn target(&self) -> Option<&str> {
        self.target_command_id
            .as_deref()
            .or(self.confirm_id.as_deref())
            .or(self.command_id.as_deref())
            .map(str::trim)
            .filter(|target| !target.is_empty())
    }
}

#[derive(Deserialize)]
#[serde(try_from = "String")]
pub(crate) struct Identifier(String);

impl TryFrom<String> for Identifier {
    type Error = &'static str;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value.is_empty()
            || value.len() > 256
            || value.contains(char::is_whitespace)
            || value.contains(char::is_control)
        {
            return Err("Invalid protocol identifier");
        }
        Ok(Self(value))
    }
}

impl Identifier {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub(crate) enum Update {
    Ready {
        command_id: Identifier,
        command: DesktopCommand,
    },
    #[serde(alias = "delta")]
    Begin {
        command_id: Option<Identifier>,
        command_type: Option<String>,
        command: Option<PartialCommand>,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
pub(crate) struct PartialCommand {
    #[serde(rename = "type")]
    pub kind: Option<String>,
}

// The input backends own coordinate, key, drawing and extension semantics.
// Preserve their payload and reject ambiguous or missing discriminators here.
#[derive(Deserialize)]
#[serde(try_from = "CommandFields")]
pub(crate) struct DesktopCommand {
    pub kind: String,
    pub payload: Value,
    pub cancel: Option<Cancel>,
}

#[derive(Deserialize)]
struct CommandFields {
    #[serde(rename = "type")]
    kind: Identifier,
    #[serde(flatten)]
    fields: serde_json::Map<String, Value>,
}

impl TryFrom<CommandFields> for DesktopCommand {
    type Error = &'static str;
    fn try_from(mut fields: CommandFields) -> Result<Self, Self::Error> {
        let kind = fields.kind.0;
        fields
            .fields
            .insert("type".into(), Value::String(kind.clone()));
        let payload = Value::Object(fields.fields);
        let cancel = if kind == "computer.confirm.cancel" {
            Some(Cancel::deserialize(&payload).map_err(|_| "Invalid cancellation target")?)
        } else {
            None
        };
        Ok(Self {
            kind,
            payload,
            cancel,
        })
    }
}
