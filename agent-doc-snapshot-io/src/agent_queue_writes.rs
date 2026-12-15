//! `#queueeditselfsteer`: the durable record of queue writes the binary made
//! on the agent's behalf.
//!
//! Mid-turn steering replays these onto each consumer's acknowledged queue
//! ([`agent_doc_document_realtime::midturn_steering::rebase_through_agent_queue_writes`])
//! so an `agent-doc queue edit`, a `queue follow-up` insertion, a detached
//! `queue report-complete` that inserts follow-up rows, the controller's
//! projection of that retained report-complete or `queue follow-up` target, or a
//! claim/start/report lifecycle repaint is never delivered back to the same
//! turn as operator steering. Writers call [`record_agent_queue_write`] only
//! after the write landed; a write that never lands is never recorded, so its
//! rows can never mask an operator edit.
//!
//! The record is one bounded `project_runtime_state` row per document, updated
//! in one IMMEDIATE transaction so concurrent writers (a CLI queue command and
//! the controller's lifecycle projection) each get their own sequence number.

use std::path::{Path, PathBuf};

use agent_doc_document_realtime::midturn_steering::{
    AgentQueueWrite, agent_queue_write_transitions,
};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// `project_runtime_state` key prefix of the per-document record.
pub const STATE_KEY_PREFIX: &str = "agent_queue_writes";
/// Writes kept per document. A consumer that falls further behind only sees
/// the dropped writes as steering noise, never loses an operator edit.
pub const MAX_RECORDED_WRITES: usize = 64;
/// Writes older than this are dropped on the next record.
pub const MAX_RECORDED_WRITE_AGE_MS: u64 = 24 * 60 * 60 * 1000;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Record {
    /// The last sequence number handed out.
    #[serde(default)]
    head: u64,
    #[serde(default)]
    writes: Vec<RecordedWrite>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RecordedWrite {
    #[serde(flatten)]
    write: AgentQueueWrite,
    #[serde(default)]
    recorded_at_ms: u64,
}

fn state_key(doc: &Path) -> Result<String> {
    Ok(format!(
        "{STATE_KEY_PREFIX}:{}",
        agent_doc_fs::document_state_hash(doc)?
    ))
}

fn project_root(doc: &Path) -> Option<PathBuf> {
    let canonical = doc.canonicalize().unwrap_or_else(|_| doc.to_path_buf());
    agent_doc_project_root_io::project_root_containing(&canonical)
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or_default()
}

fn parse(raw: Option<String>) -> Record {
    raw.and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

/// Record that the binary landed `after` over `before` for the agent. Returns
/// the write's sequence number, or `None` when no executable queue row changed
/// (a marker-only repaint) or the document is outside a project.
pub fn record_agent_queue_write(
    doc: &Path,
    before: &str,
    after: &str,
    source: &str,
) -> Result<Option<u64>> {
    if before == after {
        return Ok(None);
    }
    let transitions = agent_queue_write_transitions(before, after);
    if transitions.is_empty() {
        return Ok(None);
    }
    let Some(root) = project_root(doc) else {
        return Ok(None);
    };
    let key = state_key(doc)?;
    let mut conn = agent_doc_sqlite::state_store::open_state_db(&root)?;
    let recorded_at_ms = now_ms();
    let seq = agent_doc_sqlite::state_store::update_project_runtime_state_in_transaction(
        &mut conn,
        &key,
        |_, raw| {
            let mut record = parse(raw);
            record.head += 1;
            let seq = record.head;
            record.writes.retain(|write| {
                recorded_at_ms.saturating_sub(write.recorded_at_ms) <= MAX_RECORDED_WRITE_AGE_MS
            });
            record.writes.push(RecordedWrite {
                write: AgentQueueWrite {
                    seq,
                    source: source.to_string(),
                    transitions,
                },
                recorded_at_ms,
            });
            let excess = record.writes.len().saturating_sub(MAX_RECORDED_WRITES);
            record.writes.drain(..excess);
            Ok((Some(serde_json::to_string(&record)?), seq))
        },
    )
    .with_context(|| format!("record agent queue write for {}", doc.display()))?;
    Ok(Some(seq))
}

/// [`record_agent_queue_write`] as best-effort bookkeeping on a write that
/// already landed: a failure is logged through `logger` and never fails the
/// write itself (an unrecorded write is only steering noise).
pub fn record_agent_queue_write_logged(
    doc: &Path,
    before: &str,
    after: &str,
    source: &str,
    mut logger: impl FnMut(&Path, &str),
) {
    match record_agent_queue_write(doc, before, after, source) {
        Ok(Some(seq)) => logger(
            doc,
            &format!(
                "agent_queue_write_recorded file={} seq={seq} source={source} (#queueeditselfsteer)",
                doc.display()
            ),
        ),
        Ok(None) => {}
        Err(err) => logger(
            doc,
            &format!(
                "agent_queue_write_record_failed file={} source={source} error={} (#queueeditselfsteer)",
                doc.display(),
                format!("{err:#}").replace('\n', " | ")
            ),
        ),
    }
}

/// Every recorded agent queue write of `doc`, oldest first.
pub fn load_agent_queue_writes(doc: &Path) -> Result<Vec<AgentQueueWrite>> {
    Ok(load_record(doc)?
        .writes
        .into_iter()
        .map(|write| write.write)
        .collect())
}

/// The latest recorded write's sequence number (`0` when none). A steering
/// seed starts here: its admitted baseline already holds every earlier write.
pub fn agent_queue_writes_head(doc: &Path) -> Result<u64> {
    Ok(load_record(doc)?.head)
}

fn load_record(doc: &Path) -> Result<Record> {
    let Some(root) = project_root(doc) else {
        return Ok(Record::default());
    };
    if !agent_doc_sqlite::state_store::state_db_path(&root).exists() {
        return Ok(Record::default());
    }
    let conn = agent_doc_sqlite::state_store::open_state_db(&root)?;
    Ok(parse(
        agent_doc_sqlite::state_store::load_project_runtime_state_from_db(&conn, &state_key(doc)?)?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(queue: &str) -> String {
        format!("# Session\n\n<!-- agent:queue -->\n{queue}<!-- /agent:queue -->\n")
    }

    fn project() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        std::fs::write(&file, doc("- alpha task\n")).unwrap();
        (dir, file)
    }

    #[test]
    fn records_sequenced_transitions_and_skips_marker_only_repaints() {
        let (_dir, file) = project();
        assert_eq!(agent_queue_writes_head(&file).unwrap(), 0);
        let before = doc("- alpha task\n");
        let repainted = doc("- 🚧 alpha task\n");
        assert_eq!(
            record_agent_queue_write(&file, &before, &repainted, "queue_claim").unwrap(),
            None,
            "a marker-only repaint changes no executable row"
        );
        let edited = doc("- 🚧 alpha task and beta test\n");
        assert_eq!(
            record_agent_queue_write(&file, &repainted, &edited, "queue_row_edit").unwrap(),
            Some(1)
        );
        let followed = doc("- 🚧 alpha task and beta test\n- agent: run the gamma install\n");
        assert_eq!(
            record_agent_queue_write(&file, &edited, &followed, "queue_followup").unwrap(),
            Some(2)
        );
        let writes = load_agent_queue_writes(&file).unwrap();
        assert_eq!(writes.iter().map(|w| w.seq).collect::<Vec<_>>(), vec![1, 2]);
        assert_eq!(writes[0].source, "queue_row_edit");
        assert_eq!(writes[0].transitions[0].from.as_deref(), Some("alpha task"));
        assert_eq!(
            writes[0].transitions[0].to.as_deref(),
            Some("alpha task and beta test")
        );
        assert_eq!(agent_queue_writes_head(&file).unwrap(), 2);
    }

    #[test]
    fn the_record_is_bounded() {
        let (_dir, file) = project();
        let mut before = doc("- task 0\n");
        for n in 1..=(MAX_RECORDED_WRITES + 5) {
            let after = doc(&format!("- task {n}\n"));
            record_agent_queue_write(&file, &before, &after, "queue_row_edit").unwrap();
            before = after;
        }
        let writes = load_agent_queue_writes(&file).unwrap();
        assert_eq!(writes.len(), MAX_RECORDED_WRITES);
        assert_eq!(writes.last().unwrap().seq, (MAX_RECORDED_WRITES + 5) as u64);
        assert_eq!(
            agent_queue_writes_head(&file).unwrap(),
            (MAX_RECORDED_WRITES + 5) as u64
        );
    }
}
