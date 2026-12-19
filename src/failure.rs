//! Preserve the primary cause across cleanup and keep untrusted text out of logs.
use anyhow::{Context, Result};
use std::fmt;

/// A second failure is context on the original, never its replacement. This
/// keeps the signaling status downcastable even if releasing input also failed.
#[derive(Debug)]
struct CleanupFailure {
    operation: &'static str,
    error: anyhow::Error,
}

impl fmt::Display for CleanupFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} also failed: {:#}", self.operation, self.error)
    }
}

pub fn with_cleanup<T>(
    result: Result<T>,
    cleanup: Result<()>,
    operation: &'static str,
) -> Result<T> {
    match (result, cleanup) {
        (primary, Ok(())) => primary,
        (Ok(_), Err(error)) => Err(error).context(operation),
        (Err(primary), Err(error)) => Err(primary).context(CleanupFailure { operation, error }),
    }
}

pub(crate) fn cleanup_failed(error: &anyhow::Error) -> bool {
    error.is::<CleanupFailure>()
}

pub(crate) fn io_kind(error: &anyhow::Error) -> Option<std::io::ErrorKind> {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<std::io::Error>().map(|e| e.kind()))
}

pub(crate) fn status(error: &anyhow::Error) -> Option<u16> {
    error
        .downcast_ref::<crate::protocol::OfferRejected>()
        .map(|e| e.0)
        .or_else(|| {
            error
                .downcast_ref::<reqwest::Error>()
                .and_then(|e| e.status())
        })
        .map(|s| s.as_u16())
}

impl From<&anyhow::Error> for crate::control::SessionFailure {
    fn from(error: &anyhow::Error) -> Self {
        use crate::backend::ControlUnavailable;
        match error.downcast_ref::<ControlUnavailable>() {
            Some(ControlUnavailable::Permission) => Self::DesktopPermission,
            Some(ControlUnavailable::Input) => Self::DesktopInput,
            None if error.is::<crate::tasks::RevisionMismatch>() => Self::TaskRevision,
            None if error.is::<crate::protocol::InvalidPayload>() => Self::Protocol,
            None if error.is::<crate::protocol::server::ServiceFailure>()
                || error.is::<crate::protocol::OfferRejected>() =>
            {
                Self::Service
            }
            None if error.is::<crate::media::MediaFailure>() => Self::Media,
            None => Self::Other,
        }
    }
}

// Neither error Display nor Debug is safe here. Parser diagnostics include
// source lines, HTTP errors can include URLs, and a child can print user text.
pub(crate) fn report(stage: &'static str, session: Option<u64>, error: &anyhow::Error) {
    let cleanup = error.downcast_ref::<CleanupFailure>();
    let config_byte = error
        .downcast_ref::<toml::de::Error>()
        .and_then(|parse| parse.span())
        .map(|span| span.start);
    let field = error.downcast_ref::<crate::config::InvalidField>();
    let invalid = error.downcast_ref::<crate::environment::InvalidSetting>();
    let network = error.downcast_ref::<reqwest::Error>();
    let payload = error.downcast_ref::<crate::protocol::InvalidPayload>();
    use crate::backend::ControlUnavailable;
    let control = error
        .downcast_ref::<ControlUnavailable>()
        .map(|cause| match cause {
            ControlUnavailable::Permission => "permission",
            ControlUnavailable::Input => "input",
        });
    let portal = error
        .downcast_ref::<ashpd::Error>()
        .map(crate::backend::wayland::portal::error_kind);
    let kind = if error.is::<crate::tasks::RevisionMismatch>() {
        "task_revision"
    } else if payload.is_some() {
        "protocol"
    } else if invalid.is_some() {
        "environment"
    } else if control.is_some() {
        "desktop_control"
    } else if error.is::<crate::wake::model::MissingAssets>() {
        "wake_assets"
    } else if error.is::<crate::auth::AccountUnavailable>() {
        "account_unavailable"
    } else if error.is::<crate::auth::SignInRequired>() {
        "authentication"
    } else if error.is::<crate::protocol::OfferRejected>() {
        "signaling"
    } else if error.is::<crate::protocol::server::ServiceFailure>() {
        "skydive"
    } else if error.is::<crate::media::MediaFailure>() {
        "media"
    } else if field.is_some() || error.is::<toml::de::Error>() {
        "configuration"
    } else if let Some(kind) = portal {
        kind
    } else if network.is_some() {
        "network"
    } else if io_kind(error).is_some() {
        "io"
    } else if error.is::<tokio::task::JoinError>() {
        "task"
    } else {
        "operation"
    };
    tracing::error!(
        stage, session, kind, portal, control, causes = error.chain().count(), config_byte,
        config_field = field.map(|f| f.0),
        environment_key = invalid.map(|e| e.key),
        protocol_path=payload.map(|e|e.path.as_str()), protocol_line=payload.map(|e|e.line),
        protocol_column=payload.map(|e|e.column),
        io_kind = ?io_kind(error), http_status = status(error),
        timeout = error.is::<tokio::time::error::Elapsed>() || network.is_some_and(|e| e.is_timeout()),
        cleanup_stage = cleanup.map(|e| e.operation),
        cleanup_io_kind = ?cleanup.and_then(|e| io_kind(&e.error)),
        "operation failed"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::ErrorKind;

    #[test]
    fn shutdown_retains_independent_causes() {
        let primary: Result<()> = Err(crate::auth::SignInRequired.into());
        let reset = Err(std::io::Error::from(ErrorKind::BrokenPipe).into());
        let error = with_cleanup(primary, reset, "Releasing input").unwrap_err();
        assert!(error.is::<crate::auth::SignInRequired>());
        let cleanup = error.downcast_ref::<CleanupFailure>().unwrap();
        assert_eq!(io_kind(&cleanup.error), Some(ErrorKind::BrokenPipe));
        assert_eq!(io_kind(&error), None);
    }

    #[test]
    fn a_cleanup_failure_alone_still_fails_the_operation() {
        let error = with_cleanup(
            Ok(()),
            Err(std::io::Error::from(ErrorKind::TimedOut).into()),
            "Closing",
        )
        .unwrap_err();
        assert_eq!(io_kind(&error), Some(ErrorKind::TimedOut));
    }
}
