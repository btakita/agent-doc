//! A claim, brief, or start that is still running (`#offeredheadnudge`).
//!
//! The offered-head nudge is a 90-second re-prompt. It must not land while
//! one of those commands is in the function, or in the short gap before the
//! next command of the same sequence. The idle-watch maintenance interval is
//! 5 seconds and is not this signal.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::process::process_is_alive;

const KEY_PREFIX: &str = "dispatch-step-inflight:";

/// Which coordinator command is in the dispatch sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchStep {
    Claim,
    Brief,
    Start,
}

impl DispatchStep {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Claim => "claim",
            Self::Brief => "brief",
            Self::Start => "start",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct Record {
    pid: u32,
    step: String,
    depth: u32,
    #[serde(default)]
    finished_at_secs: Option<u64>,
}

/// Held for the duration of one claim, brief, or start call.
pub struct DispatchStepGuard {
    file: PathBuf,
    armed: bool,
}

impl Drop for DispatchStepGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = leave(&self.file);
        }
    }
}

/// Mark `file`'s dispatch sequence in progress until the guard drops.
///
/// A document outside a project is not armed: the call still returns a guard,
/// and a missing marker reads as not in progress.
pub fn enter_dispatch_step(file: &Path, step: DispatchStep) -> DispatchStepGuard {
    let armed = enter(file, step).unwrap_or(false);
    DispatchStepGuard {
        file: file.to_path_buf(),
        armed,
    }
}

/// True while a claim, brief, or start process is alive, or it finished inside
/// the dispatch grace and the next command of that sequence may still start.
pub fn dispatch_step_in_progress(file: &Path, now_secs: u64) -> bool {
    match load(file) {
        Ok(Some(record)) => record_in_progress(&record, now_secs),
        _ => false,
    }
}

fn record_in_progress(record: &Record, now_secs: u64) -> bool {
    if record.depth > 0 && record.pid > 0 && process_is_alive(record.pid) {
        return true;
    }
    record.finished_at_secs.is_some_and(|finished| {
        now_secs.saturating_sub(finished)
            < agent_doc_queue::queue_claim::DISPATCH_EVIDENCE_GRACE_SECS
    })
}

fn enter(file: &Path, step: DispatchStep) -> Result<bool> {
    let Some(root) = project_root(file) else {
        return Ok(false);
    };
    let document = canonical_document(file)?;
    let conn = agent_doc_sqlite::state_store::open_state_db(&root)?;
    let key = key(&document);
    let mut record = load_key(&conn, &key)?.unwrap_or(Record {
        pid: 0,
        step: step.as_str().to_string(),
        depth: 0,
        finished_at_secs: None,
    });
    record.pid = std::process::id();
    record.step = step.as_str().to_string();
    record.depth = record.depth.saturating_add(1);
    record.finished_at_secs = None;
    let now = wall_now_secs();
    agent_doc_sqlite::state_store::upsert_project_runtime_state_in_db(
        &conn,
        &key,
        &serde_json::to_string(&record)?,
        now.saturating_mul(1_000),
    )?;
    Ok(true)
}

fn leave(file: &Path) -> Result<()> {
    let Some(root) = project_root(file) else {
        return Ok(());
    };
    let document = canonical_document(file)?;
    let conn = agent_doc_sqlite::state_store::open_state_db(&root)?;
    let key = key(&document);
    let Some(mut record) = load_key(&conn, &key)? else {
        return Ok(());
    };
    record.depth = record.depth.saturating_sub(1);
    if record.depth == 0 {
        record.pid = 0;
        record.finished_at_secs = Some(wall_now_secs());
    }
    let now = wall_now_secs();
    agent_doc_sqlite::state_store::upsert_project_runtime_state_in_db(
        &conn,
        &key,
        &serde_json::to_string(&record)?,
        now.saturating_mul(1_000),
    )?;
    Ok(())
}

fn load(file: &Path) -> Result<Option<Record>> {
    let Some(root) = project_root(file) else {
        return Ok(None);
    };
    if !agent_doc_sqlite::state_store::state_db_path(&root).exists() {
        return Ok(None);
    }
    let document = canonical_document(file)?;
    let conn = agent_doc_sqlite::state_store::open_state_db(&root)?;
    load_key(&conn, &key(&document))
}

fn load_key(conn: &agent_doc_sqlite::state_store::Connection, key: &str) -> Result<Option<Record>> {
    let Some(raw) = agent_doc_sqlite::state_store::load_project_runtime_state_from_db(conn, key)?
    else {
        return Ok(None);
    };
    Ok(serde_json::from_str(&raw).ok())
}

fn key(document: &str) -> String {
    format!("{KEY_PREFIX}{document}")
}

fn project_root(file: &Path) -> Option<PathBuf> {
    agent_doc_fs::find_project_root(file)
}

fn canonical_document(file: &Path) -> Result<String> {
    Ok(file
        .canonicalize()
        .unwrap_or_else(|_| file.to_path_buf())
        .display()
        .to_string())
}

fn wall_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(depth: u32, pid: u32, finished_at_secs: Option<u64>) -> Record {
        Record {
            pid,
            step: "claim".to_string(),
            depth,
            finished_at_secs,
        }
    }

    #[test]
    fn a_live_claim_process_is_in_progress_and_a_dead_one_is_not() {
        let now = 1_000;
        assert!(record_in_progress(
            &record(1, std::process::id(), None),
            now
        ));
        assert!(!record_in_progress(&record(1, 0, None), now));
        assert!(!record_in_progress(&record(1, u32::MAX, None), now));
    }

    #[test]
    fn the_grace_after_a_step_holds_and_then_expires() {
        let grace = agent_doc_queue::queue_claim::DISPATCH_EVIDENCE_GRACE_SECS;
        let finished = 1_000;
        assert!(record_in_progress(
            &record(0, 0, Some(finished)),
            finished + grace - 1
        ));
        assert!(!record_in_progress(
            &record(0, 0, Some(finished)),
            finished + grace
        ));
    }

    #[test]
    fn enter_and_drop_arm_then_hold_for_the_grace() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join(".agent-doc")).unwrap();
        let file = root.join("plan.md");
        std::fs::write(&file, "# Plan\n").unwrap();
        let now = wall_now_secs();
        assert!(!dispatch_step_in_progress(&file, now));
        let guard = enter_dispatch_step(&file, DispatchStep::Claim);
        assert!(guard.armed);
        assert!(dispatch_step_in_progress(&file, wall_now_secs()));
        drop(guard);
        assert!(
            dispatch_step_in_progress(&file, wall_now_secs()),
            "the next command of the sequence still has the dispatch grace"
        );
        assert!(!dispatch_step_in_progress(
            &file,
            wall_now_secs() + agent_doc_queue::queue_claim::DISPATCH_EVIDENCE_GRACE_SECS
        ));
    }
}
