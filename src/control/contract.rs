//! Version 1 of the local protocol. GTK, D-Bus and stdio share these messages.
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

macro_rules! uuid_id {
    ($name:ident) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
        #[serde(transparent)]
        pub struct $name(Uuid);
        impl $name {
            pub(crate) fn new() -> Self {
                Self(Uuid::new_v4())
            }
        }
    };
}
uuid_id!(LeaseId);
uuid_id!(StopId);
uuid_id!(SessionId);

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(transparent)]
pub struct SubmissionId(pub(crate) String);
impl SubmissionId {
    pub(crate) fn new() -> Self {
        Self(Uuid::new_v4().to_string())
    }
}

#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, Ord, PartialOrd, Serialize, Deserialize, JsonSchema,
)]
#[serde(transparent)]
pub struct TaskId(pub(crate) std::num::NonZeroU64);

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum RequestId {
    Number(i64),
    Text(String),
    Null,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub enum Version {
    #[serde(rename = "2.0")]
    V2,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[schemars(extend("unevaluatedProperties" = false))]
pub struct Request {
    pub jsonrpc: Version,
    pub id: RequestId,
    #[serde(flatten)]
    pub call: Call,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(tag = "method", content = "params", deny_unknown_fields)]
pub enum Call {
    #[serde(rename = "capabilities")]
    Capabilities,
    #[serde(rename = "state.get")]
    State,
    #[serde(rename = "events.subscribe")]
    Subscribe,
    #[serde(rename = "screen.snapshot")]
    Snapshot,
    #[serde(rename = "control.acquire")]
    Acquire,
    #[serde(rename = "control.status")]
    Status(Lease),
    #[serde(rename = "session.start")]
    Start(Lease),
    #[serde(rename = "session.stop")]
    Stop(Lease),
    #[serde(rename = "session.submit")]
    Submit(Text),
    #[serde(rename = "session.context")]
    Context(Text),
    #[serde(rename = "session.mute")]
    Mute(Mute),
    #[serde(other)]
    #[schemars(skip)]
    Unknown,
}
#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Lease {
    pub lease_id: LeaseId,
}
#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Text {
    pub lease_id: LeaseId,
    pub text: String,
}
#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Mute {
    pub lease_id: LeaseId,
    pub muted: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    LocalTakeover,
    ControllerLost,
    PermissionWithdrawn,
    ForceStop,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ForceStop {
    pub event_id: StopId,
    pub timestamp_ms: u64,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Revocation {
    pub lease_id: LeaseId,
    pub reason: Reason,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event_id: Option<StopId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Idle,
    Blocked,
    Connecting,
    Live,
    Stopping,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TaskPhase {
    Queued,
    Active,
    Completed,
    Stopped,
    Removed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Task {
    pub task_id: TaskId,
    pub submission_id: Option<SubmissionId>,
    pub phase: TaskPhase,
    pub hidden: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
pub struct State {
    pub session_id: Option<SessionId>,
    pub phase: Phase,
    pub muted: Option<bool>,
    pub tasks: Vec<Task>,
    pub revision: Option<u64>,
    pub last_force_stop: Option<ForceStop>,
}

/// Safe terminal categories. No backend messages or account details cross the bus.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SessionFailure {
    DesktopPermission,
    DesktopInput,
    TaskRevision,
    Protocol,
    Service,
    Media,
    Other,
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
#[serde(tag = "method", content = "params")]
pub enum Event {
    #[serde(rename = "control.revoked")]
    Revoked(Revocation),
    #[serde(rename = "control.force_stopped")]
    ForceStopped(ForceStop),
    #[serde(rename = "session.changed")]
    Session {
        session_id: Option<SessionId>,
        phase: Phase,
        muted: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        failure: Option<SessionFailure>,
    },
    #[serde(rename = "input.accepted")]
    Accepted { submission_id: SubmissionId },
    #[serde(rename = "task.changed")]
    Task {
        session_id: SessionId,
        revision: u64,
        task: Task,
    },
    #[serde(rename = "command.result")]
    Command { command_id: String, succeeded: bool },
    #[serde(rename = "session.reply")]
    Reply { text: String },
}

#[derive(Serialize, JsonSchema)]
pub struct Notification {
    pub jsonrpc: Version,
    #[serde(flatten)]
    pub event: Event,
}

#[derive(Serialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Reply {
    Capabilities {
        version: u8,
        observation: bool,
        screenshots: bool,
        control: bool,
        task_operations: Vec<String>,
    },
    State(State),
    Lease {
        lease_id: LeaseId,
        last_force_stop: Option<ForceStop>,
    },
    Status {
        revoked: Option<Revocation>,
        last_force_stop: Option<ForceStop>,
    },
    Receipt {
        submission_id: SubmissionId,
    },
    Snapshot {
        jpeg_base64: String,
    },
    Ok,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Failure {
    ParseError,
    InvalidRequest,
    InvalidParams,
    MethodNotFound,
    PermissionDenied,
    Busy,
    InvalidLease,
    NotReady,
    Unavailable,
    #[serde(untagged)]
    Revoked(Reason),
}

#[derive(Serialize, JsonSchema)]
pub struct RpcError {
    pub code: i32,
    pub message: &'static str,
    pub data: ErrorData,
}
#[derive(Serialize, JsonSchema)]
pub struct ErrorData {
    pub reason: Failure,
}

impl From<Failure> for RpcError {
    fn from(reason: Failure) -> Self {
        use Failure::*;
        let (code, message) = match reason {
            ParseError => (-32700, "Parse error"),
            InvalidRequest => (-32600, "Invalid request"),
            MethodNotFound => (-32601, "Method not found"),
            InvalidParams => (-32602, "Invalid params"),
            PermissionDenied => (-32001, "Permission denied"),
            Busy => (-32002, "Busy"),
            InvalidLease => (-32003, "Invalid lease"),
            NotReady => (-32004, "Session unavailable"),
            Unavailable => (-32005, "Service unavailable"),
            Revoked(_) => (-32006, "Control revoked"),
        };
        Self {
            code,
            message,
            data: ErrorData { reason },
        }
    }
}

#[derive(Serialize, JsonSchema)]
#[serde(untagged)]
pub enum Response {
    Success {
        jsonrpc: Version,
        id: RequestId,
        result: Reply,
    },
    Error {
        jsonrpc: Version,
        id: RequestId,
        error: RpcError,
    },
}

pub fn schema() -> serde_json::Value {
    serde_json::json!({
        "request":schemars::schema_for!(Request),
        "response":schemars::schema_for!(Response),
        "notification":schemars::schema_for!(Notification),
    })
}

#[test]
fn schema_matches_the_checked_in_contract() {
    let committed = include_str!("../../schemas/control-v1.json");
    assert_eq!(
        committed.trim(),
        serde_json::to_string_pretty(&schema()).unwrap(),
        "Regenerate with cargo run --offline --locked --example schema > schemas/control-v1.json"
    );
}
