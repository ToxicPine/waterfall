use super::*;
use serde_json::{Value, json};

fn mutation(revision: u64, state: &str) -> Value {
    json!({"update_id":format!("update-{revision}"),"base_revision":revision,"next_task_id":2,
        "upsert_tasks":[{"id":1,"title":"Example","request":"test","source":"typed","state":state,
            "hidden":false,"submission_id":"submission","created":0.0}],
        "delete_task_ids":[],"upsert_files":[],"delete_file_ids":[]})
}
fn apply(j: &mut Journal, value: &Value) -> Result<Commit> {
    j.apply(serde_json::from_value(json!({"update":value}))?)?
        .context("Incomplete")
}

#[test]
fn fresh_session_allows_an_omitted_revision_but_requires_the_right_identity() -> Result<()> {
    let mut journal = Journal::default();
    assert!(journal.snapshot_for_offer().is_none());
    journal.expect("live".into())?;
    assert!(journal.verify(None).is_err());
    for (id, revision, valid) in [
        ("live", None, true),
        ("live", Some(0), true),
        ("live", Some(1), false),
        ("other", None, false),
    ] {
        let created = Created {
            id: id.into(),
            state_revision: revision,
        };
        assert_eq!(journal.verify(Some(&created)).is_ok(), valid);
    }
    Ok(())
}

#[test]
fn only_a_verified_completed_checkpoint_can_be_restored() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let open = |account: &str| Journal::open(Some(dir.path()), Some(account));
    let mut j = open("first")?;
    for (revision, state, phase) in [
        (0, "queued", TaskPhase::Queued),
        (1, "active", TaskPhase::Active),
        (2, "done", TaskPhase::Stopped),
    ] {
        let m = mutation(revision, state);
        let commit = apply(&mut j, &m)?;
        assert_eq!(commit.changed[0].phase, phase);
        assert_eq!(commit.revision, revision + 1);
        assert!(apply(&mut j, &m)?.changed.is_empty());
        if revision < 2 {
            assert!(open("first")?.snapshot.tasks().is_empty());
        }
    }
    assert!(open("other")?.snapshot.tasks().is_empty());
    let mut restored = open("first")?;
    assert_eq!(restored.snapshot_for_offer().unwrap().revision(), 3);
    restored.expect("live".into())?;
    for (id, revision) in [("other", Some(3)), ("live", None), ("live", Some(2))] {
        assert!(
            restored
                .verify(Some(&Created {
                    id: id.into(),
                    state_revision: revision
                }))
                .is_err()
        );
    }
    restored.verify(Some(&Created {
        id: "live".into(),
        state_revision: Some(3),
    }))?;
    assert!(
        apply(&mut restored, &mutation(2, "done"))?
            .changed
            .is_empty()
    );
    assert!(apply(&mut restored, &mutation(2, "active")).is_err());
    assert_eq!(restored.snapshot.revision(), 3);
    Ok(())
}

#[test]
fn a_partial_or_conflicting_update_cannot_replace_history() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let open = || Journal::open(Some(dir.path()), Some("account"));
    let mut j = open()?;
    let mut done = mutation(0, "done");
    done["upsert_files"] =
        json!([{"id":"notes","revision":1,"owner_task_id":1,"ciphertext":"opaque"}]);
    done["upsert_items"] = json!([{"id":"item","revision":1,"command":{"type":"computer.click"}}]);
    apply(&mut j, &done)?;
    let raw = serde_json::to_vec(&mutation(1, "done"))?;
    let chunk = |index: usize, bytes: &[u8]| {
        serde_json::from_value(json!({"chunk":{"index":index,"count":2,"update_id":"update-1","data":STANDARD.encode(bytes)}})).unwrap()
    };
    assert!(j.apply(chunk(0, &raw[..30]))?.is_none());
    assert!(apply(&mut j, &mutation(1, "done")).is_err());
    assert!(j.apply(chunk(0, &raw[..30])).is_err());
    let previous = open()?;
    assert_eq!(previous.snapshot.revision(), 1);
    assert_eq!(previous.snapshot.items.len(), 1);
    assert_eq!(previous.snapshot.files[0].body["ciphertext"], "opaque");
    assert_eq!(j.apply(chunk(1, &raw[30..]))?.unwrap().revision, 2);
    assert_eq!(open()?.snapshot.revision(), 2);
    Ok(())
}

#[test]
fn deletion_is_not_dismissal_and_storage_errors_do_not_commit() -> Result<()> {
    let mut journal = Journal::default();
    apply(&mut journal, &mutation(0, "active"))?;
    let mut deletion = mutation(1, "done");
    deletion["upsert_tasks"] = json!([]);
    deletion["delete_task_ids"] = json!([1]);
    let file = tempfile::NamedTempFile::new()?;
    journal.path = Some(file.path().join("impossible"));
    assert!(apply(&mut journal, &deletion).is_err());
    assert_eq!(journal.snapshot.revision(), 1);
    journal.path = None;
    assert_eq!(
        apply(&mut journal, &deletion)?.changed[0].phase,
        TaskPhase::Removed
    );
    assert!(journal.snapshot.tasks().is_empty());
    Ok(())
}

#[test]
fn success_requires_explicit_evidence() -> Result<()> {
    for (reason, hidden, phase) in [
        ("paused", false, TaskPhase::Stopped),
        ("success", false, TaskPhase::Completed),
        ("paused", true, TaskPhase::Stopped),
        ("success", true, TaskPhase::Completed),
    ] {
        let mut m = mutation(0, "done");
        m["upsert_tasks"][0]["reason"] = json!(reason);
        m["upsert_tasks"][0]["hidden"] = json!(hidden);
        assert_eq!(apply(&mut Journal::default(), &m)?.changed[0].phase, phase);
    }
    Ok(())
}

#[test]
fn interrupted_work_does_not_constrain_a_fresh_servers_task_ids() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let open = || Journal::open(Some(dir.path()), Some("member"));
    let mut active = mutation(0, "active");
    active["next_task_id"] = json!(3);
    let mut journal = open()?;
    apply(&mut journal, &active)?;
    assert!(apply(&mut journal, &mutation(1, "done")).is_err());

    let mut fresh = open()?;
    assert!(fresh.snapshot_for_offer().is_none());
    apply(&mut fresh, &mutation(0, "done"))?;
    assert_eq!(open()?.snapshot.revision, 1);
    Ok(())
}

#[test]
fn rejected_or_expired_history_keeps_only_the_allocation_counter() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let open = || Journal::open(Some(dir.path()), Some("member"));
    let mut journal = open()?;
    apply(&mut journal, &mutation(0, "done"))?;
    let mut restored = open()?;
    restored.expect("session".into())?;
    let error = restored
        .verify(Some(&Created {
            id: "session".into(),
            state_revision: Some(99),
        }))
        .unwrap_err();
    assert!(error.is::<RevisionMismatch>());
    let fresh = open()?;
    assert_eq!(fresh.snapshot.revision, 0);
    assert_eq!(fresh.snapshot.next_task_id, 2);
    assert!(fresh.snapshot_for_offer().is_none());
    assert!(fresh.snapshot.tasks.is_empty());
    let mut expired = mutation(1, "done");
    expired["upsert_items"] =
        json!([{"id":"item","revision":1,"expires_at":1.0,"text":"expired private text"}]);
    apply(&mut journal, &expired)?;
    let contents = std::fs::read_to_string(journal.path.unwrap())?;
    assert!(!contents.contains("expired private text"));
    assert_eq!(open()?.snapshot.revision, 0);
    Ok(())
}

#[test]
fn hidden_is_independent_of_execution() -> Result<()> {
    for (state, phase) in [("active", TaskPhase::Active), ("queued", TaskPhase::Queued)] {
        let mut m = mutation(0, state);
        m["upsert_tasks"][0]["hidden"] = json!(true);
        let task = apply(&mut Journal::default(), &m)?.changed.remove(0);
        assert_eq!(task.phase, phase);
        assert!(task.hidden);
    }
    Ok(())
}

#[test]
fn failed_checkpoint_reset_preserves_the_revision_mismatch() -> Result<()> {
    let mut journal = Journal::default();
    apply(&mut journal, &mutation(0, "done"))?;
    journal.expect("live".into())?;
    let file = tempfile::NamedTempFile::new()?;
    journal.path = Some(file.path().join("checkpoint"));
    let error = journal
        .verify(Some(&Created {
            id: "live".into(),
            state_revision: Some(2),
        }))
        .unwrap_err();
    assert!(error.is::<RevisionMismatch>());
    assert!(crate::failure::cleanup_failed(&error));
    assert!(format!("{error:#}").contains("Discarding a rejected task checkpoint"));
    Ok(())
}
