//! Server-owned Skydive task state. History is data, never command input.
use crate::{
    config,
    control::{SubmissionId, Task, TaskId, TaskPhase},
    protocol,
};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashSet},
    path::{Path, PathBuf},
};

const LIMIT: usize = 7 * 1024 * 1024;

#[derive(Deserialize)]
pub(crate) struct Created {
    pub id: String,
    state_revision: Option<u64>,
}

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum State {
    Queued,
    Active,
    Done,
}
#[derive(Clone, Serialize, Deserialize)]
struct Record {
    id: TaskId,
    state: State,
    hidden: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    submission_id: Option<SubmissionId>,
    #[serde(flatten)]
    attributes: BTreeMap<String, serde_json::Value>,
}

impl Record {
    fn task(&self) -> Task {
        Task {
            task_id: self.id,
            hidden: self.hidden,
            submission_id: self.submission_id.clone(),
            phase: match self.state {
                State::Done if self.reason.as_deref() == Some("success") => TaskPhase::Completed,
                State::Done => TaskPhase::Stopped,
                State::Active => TaskPhase::Active,
                State::Queued => TaskPhase::Queued,
            },
        }
    }
}

// Files and history retain upstream metadata. Only revisioned records are
// stored. Waterfall neither interprets encrypted contents nor runs history.
#[derive(Clone, Serialize, Deserialize)]
struct Item {
    id: String,
    revision: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    expires_at: Option<f64>,
    #[serde(flatten)]
    body: BTreeMap<String, serde_json::Value>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Snapshot {
    version: u8,
    revision: u64,
    next_task_id: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_update_id: Option<String>,
    tasks: Vec<Record>,
    files: Vec<Item>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    items: Vec<Item>,
}
impl Default for Snapshot {
    fn default() -> Self {
        Self {
            version: 1,
            revision: 0,
            next_task_id: 1,
            last_update_id: None,
            tasks: vec![],
            files: vec![],
            items: vec![],
        }
    }
}
impl Snapshot {
    // Keep an allocation counter across interruptions. Never send a partial
    // revision, an active queue, or expired history to a new connection.
    fn empty_after(&self) -> Self {
        Self {
            next_task_id: self.next_task_id,
            ..Self::default()
        }
    }
    fn restorable(&self) -> bool {
        let now = std::time::SystemTime::UNIX_EPOCH
            .elapsed()
            .map_or(f64::INFINITY, |d| d.as_secs_f64());
        self.tasks.iter().all(|r| r.state == State::Done)
            && self.items.iter().all(|r| {
                r.expires_at
                    .is_none_or(|expiry| expiry > now && expiry < 1e11)
            })
    }
    fn validate(&self) -> Result<()> {
        ensure!(
            self.version == 1 && self.next_task_id > 0 && self.next_task_id <= i64::MAX as u64,
            "Invalid task snapshot version or allocation"
        );
        for items in [&self.files, &self.items] {
            let mut ids = HashSet::new();
            ensure!(
                items
                    .iter()
                    .all(|item| !item.id.is_empty() && item.revision > 0 && ids.insert(&item.id)),
                "Invalid file or history item"
            );
        }
        let mut ids = HashSet::new();
        let mut submissions = HashSet::new();
        for row in &self.tasks {
            ensure!(
                row.id.0.get() < self.next_task_id && ids.insert(row.id),
                "Invalid or duplicate task ID"
            );
            if let Some(id) = &row.submission_id {
                ensure!(
                    !id.0.is_empty() && submissions.insert(id),
                    "Duplicate task submission"
                );
            }
        }
        ensure!(
            serde_json::to_vec(self)?.len() <= LIMIT,
            "Task snapshot too large"
        );
        Ok(())
    }
    pub(crate) fn tasks(&self) -> Vec<Task> {
        self.tasks.iter().map(Record::task).collect()
    }
    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Mutation {
    update_id: String,
    base_revision: u64,
    next_task_id: u64,
    origin_event_id: Option<String>,
    upsert_tasks: Vec<Record>,
    delete_task_ids: Vec<TaskId>,
    upsert_files: Vec<Item>,
    delete_file_ids: Vec<String>,
    #[serde(default)]
    upsert_items: Vec<Item>,
    #[serde(default)]
    delete_item_ids: Vec<String>,
}
#[derive(Deserialize)]
pub(crate) struct Chunk {
    update_id: String,
    index: usize,
    count: usize,
    data: String,
}
#[derive(Deserialize)]
pub(crate) struct Update {
    update: Option<Mutation>,
    chunk: Option<Chunk>,
}
struct Assembly {
    id: String,
    next: usize,
    count: usize,
    bytes: Vec<u8>,
}

#[derive(Deserialize, Serialize)]
struct Checkpoint<T> {
    snapshot: T,
    digest: Option<[u8; 32]>,
}

#[derive(Default)]
pub(crate) struct Journal {
    pub(crate) snapshot: Snapshot,
    path: Option<PathBuf>,
    expected_session: Option<String>,
    partial: Option<Assembly>,
    digest: Option<[u8; 32]>,
}

fn apply_items(rows: &mut Vec<Item>, add: Vec<Item>, remove: Vec<String>) -> Result<()> {
    let mut touched = HashSet::new();
    ensure!(
        remove
            .iter()
            .chain(add.iter().map(|item| &item.id))
            .all(|id| !id.is_empty() && touched.insert(id)),
        "Duplicate or empty file or history ID"
    );
    let deleted: HashSet<_> = remove.into_iter().collect();
    let mut map: BTreeMap<_, _> = rows.drain(..).map(|r| (r.id.clone(), r)).collect();
    map.retain(|id, _| !deleted.contains(id));
    for item in add {
        ensure!(
            item.revision > 0 && map.get(&item.id).is_none_or(|r| r.revision < item.revision),
            "Invalid file or history revision"
        );
        map.insert(item.id.clone(), item);
    }
    rows.extend(map.into_values());
    Ok(())
}

pub(crate) struct Commit {
    pub update_id: String,
    pub changed: Vec<Task>,
    pub revision: u64,
}

fn checkpoint_path(dir: &Path, account: &str) -> PathBuf {
    dir.join("tasks")
        .join(format!("{:x}.json", Sha256::digest(account.as_bytes())))
}

pub(crate) fn clear(dir: &Path, account: &str) -> Result<()> {
    match std::fs::remove_file(checkpoint_path(dir, account)) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).context("Removing private task history"),
    }
}

fn persist(path: &Path, snapshot: &Snapshot, digest: Option<[u8; 32]>) -> Result<()> {
    config::write_atomic(
        path,
        &serde_json::to_string(&Checkpoint { snapshot, digest })?,
    )
    .context("Saving Skydive task state")
}

#[derive(Debug)]
pub(crate) struct RevisionMismatch;
impl std::fmt::Display for RevisionMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Skydive did not restore the offered task revision")
    }
}
impl std::error::Error for RevisionMismatch {}

impl Journal {
    pub(crate) fn open(dir: Option<&Path>, account: Option<&str>) -> Result<Self> {
        let mut journal = Self::default();
        if let (Some(dir), Some(account)) = (dir, account.filter(|a| !a.is_empty())) {
            let path = checkpoint_path(dir, account);
            if path.try_exists().context("Locating task checkpoint")? {
                ensure!(
                    path.metadata()
                        .context("Checking task checkpoint size")?
                        .len()
                        <= (LIMIT + 512) as u64,
                    "Task snapshot too large"
                );
                let Checkpoint { snapshot, digest }: Checkpoint<Snapshot> =
                    protocol::decode(&std::fs::read(&path).context("Reading task checkpoint")?)
                        .context("Decoding task checkpoint")?;
                snapshot.validate().context("Validating task checkpoint")?;
                ensure!(
                    snapshot.last_update_id.is_some() == digest.is_some(),
                    "Incomplete task checkpoint"
                );
                if snapshot.restorable() {
                    journal.snapshot = snapshot;
                    journal.digest = digest;
                } else {
                    journal.snapshot = snapshot.empty_after();
                    persist(&path, &journal.snapshot, None)?;
                }
            }
            journal.path = Some(path);
        }
        Ok(journal)
    }
    pub(crate) fn snapshot_for_offer(&self) -> Option<Snapshot> {
        // Sending a snapshot asks Skydive to restore history. Revision zero
        // has no history, even if we kept the next task ID after a reset.
        (self.snapshot.revision > 0).then(|| self.snapshot.clone())
    }
    pub(crate) fn expect(&mut self, id: String) -> Result<()> {
        ensure!(!id.is_empty(), "Empty session ID in WebRTC answer");
        self.expected_session = Some(id);
        Ok(())
    }
    pub(crate) fn verify(&self, created: Option<&Created>) -> Result<()> {
        if let Some(id) = &self.expected_session {
            let remote = created.context("Missing Skydive session identity")?;
            ensure!(
                remote.id == *id,
                "Skydive session did not match its WebRTC answer"
            );
            // Fresh sessions can omit the revision. Restores must echo it.
            if remote.state_revision.unwrap_or(0) != self.snapshot.revision {
                let mismatch = Err(RevisionMismatch.into());
                if let Some(path) = &self.path
                    && self.snapshot.revision > 0
                {
                    return crate::failure::with_cleanup(
                        mismatch,
                        persist(path, &self.snapshot.empty_after(), None),
                        "Discarding a rejected task checkpoint",
                    );
                }
                return mismatch;
            }
        }
        Ok(())
    }
    fn assemble(&mut self, message: Update) -> Result<Option<Mutation>> {
        let piece = match (message.update, message.chunk) {
            (Some(m), None) if self.partial.is_none() => return Ok(Some(m)),
            (None, Some(c)) => c,
            _ => anyhow::bail!("Ambiguous or interleaved memory update"),
        };
        ensure!(
            !piece.update_id.is_empty()
                && piece.index < piece.count
                && piece.count <= LIMIT
                && piece.data.len() <= LIMIT * 2,
            "Invalid memory chunk"
        );
        let buf = self.partial.get_or_insert_with(|| Assembly {
            id: piece.update_id.clone(),
            next: 0,
            count: piece.count,
            bytes: vec![],
        });
        ensure!(
            buf.next == piece.index && buf.id == piece.update_id && buf.count == piece.count,
            "Unexpected memory chunk"
        );
        let bytes = STANDARD
            .decode(piece.data)
            .context("Decoding memory chunk")?;
        ensure!(
            !bytes.is_empty() && buf.bytes.len() + bytes.len() <= LIMIT,
            "Invalid memory update size"
        );
        buf.bytes.extend(bytes);
        buf.next += 1;
        if buf.next < buf.count {
            return Ok(None);
        }
        let m: Mutation = protocol::decode(&buf.bytes)?;
        ensure!(m.update_id == buf.id, "Mismatched memory update ID");
        self.partial = None;
        Ok(Some(m))
    }

    pub(crate) fn apply(&mut self, message: Update) -> Result<Option<Commit>> {
        let Some(m) = self.assemble(message)? else {
            return Ok(None);
        };
        let digest = Sha256::digest(serde_json::to_vec(&m)?).into();
        let old = &self.snapshot;
        ensure!(
            !m.update_id.is_empty() && m.update_id.len() <= 256,
            "Invalid memory update ID"
        );
        if old.last_update_id.as_ref() == Some(&m.update_id) {
            ensure!(self.digest == Some(digest), "Conflicting memory retry");
            return Ok(Some(Commit {
                update_id: m.update_id,
                revision: old.revision,
                changed: vec![],
            }));
        }
        ensure!(
            // Only an offered revision shares an allocation counter with the server.
            old.revision == m.base_revision
                && (old.revision == 0 || m.next_task_id >= old.next_task_id),
            "Task state revision or allocation conflict"
        );
        let mut next = old.clone();
        next.revision = old
            .revision
            .checked_add(1)
            .context("Task revision exhausted")?;
        next.next_task_id = m.next_task_id;
        next.last_update_id = Some(m.update_id.clone());
        let mut touched = HashSet::new();
        let mut changed = Vec::new();
        let mut rows: BTreeMap<_, _> = next.tasks.drain(..).map(|r| (r.id, r)).collect();
        for id in m.delete_task_ids {
            ensure!(touched.insert(id), "Duplicate task deletion");
            if let Some(row) = rows.remove(&id) {
                changed.push(Task {
                    phase: TaskPhase::Removed,
                    ..row.task()
                });
            }
        }
        for row in m.upsert_tasks {
            ensure!(touched.insert(row.id), "Duplicate task mutation");
            let task = row.task();
            if rows.get(&row.id).is_none_or(|prev| prev.task() != task) {
                changed.push(task);
            }
            rows.insert(row.id, row);
        }
        next.tasks.extend(rows.into_values());
        apply_items(&mut next.files, m.upsert_files, m.delete_file_ids)?;
        apply_items(&mut next.items, m.upsert_items, m.delete_item_ids)?;
        next.validate()?;
        if let Some(path) = &self.path {
            if next.restorable() {
                persist(path, &next, Some(digest))?;
            } else {
                persist(path, &next.empty_after(), None)?;
            }
        }
        let revision = next.revision;
        self.snapshot = next;
        self.digest = Some(digest);
        Ok(Some(Commit {
            update_id: m.update_id,
            changed,
            revision,
        }))
    }
}

#[cfg(test)]
mod tests;
