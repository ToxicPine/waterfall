//! Explicit, opt-in wire trace. This may contain private conversation content.
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    fs::{File, OpenOptions},
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::Path,
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};
#[derive(Clone, Default)]
pub struct Trace(Option<Arc<Mutex<TraceWriter>>>);

enum TraceWriter {
    Open(File),
    Failed,
}

impl Trace {
    pub fn open(path: Option<&Path>) -> Result<Self> {
        let Some(path) = path else {
            return Ok(Self::default());
        };
        let mut open = OpenOptions::new();
        open.append(true).create(true);

        open.mode(0o600);
        let file = open
            .open(path)
            .with_context(|| format!("Opening trace {}", path.display()))?;
        let metadata = file.metadata().context("Inspecting trace permissions")?;
        ensure!(
            !metadata.is_file() || metadata.permissions().mode() & 0o077 == 0,
            "The trace is readable by other users. Use a private file with mode 0600"
        );
        Ok(Self(Some(Arc::new(Mutex::new(TraceWriter::Open(file))))))
    }

    pub(crate) fn record_incoming(&self, raw: &str) {
        if self.0.is_some()
            && let Ok(event) = serde_json::from_str::<Value>(raw)
        {
            self.record("in", &event);
        }
    }

    pub fn record(&self, direction: &str, event: &impl serde::Serialize) {
        let Some(file) = &self.0 else { return };
        let mut writer = file.lock().unwrap();
        let TraceWriter::Open(file) = &mut *writer else {
            return;
        };
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs_f64();
        let entry = json!({"ts":ts,"dir":direction,"event":event});
        if let Err(error) = writeln!(file, "{entry}") {
            *writer = TraceWriter::Failed;
            tracing::warn!(io_kind = ?error.kind(), "wire trace disabled after a write failure");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_to_append_to_a_shared_trace() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("shared");
        let file = File::create(&path)?;
        file.set_permissions(std::fs::Permissions::from_mode(0o644))?;
        assert!(Trace::open(Some(&path)).is_err());
        assert_eq!(file.metadata()?.len(), 0);
        Ok(())
    }

    #[test]
    fn failed_trace_is_disabled_for_every_producer() -> Result<()> {
        let trace = Trace::open(Some(Path::new("/dev/full")))?;
        trace.clone().record("start", &Value::Null);
        assert!(matches!(
            *trace.0.as_ref().unwrap().lock().unwrap(),
            TraceWriter::Failed
        ));
        Ok(())
    }
}
