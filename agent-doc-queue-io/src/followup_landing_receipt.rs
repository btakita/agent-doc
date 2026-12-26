//! `#losefollowrows`: which follow-up rows of one exact report reached the
//! document.
//!
//! `queue report-complete` places a hand-back's action items as follow-up rows
//! and places a row again when a concurrent write dropped it. A row that never
//! landed must be retried; a row that landed and is gone was removed by the
//! operator and must stay gone. The document alone cannot tell the two apart,
//! so the report records each row once it reads it back from the document.
//!
//! One `state.db` record per document and report (the claim attempt's
//! completion key), so concurrent reports never rewrite each other's receipt. A
//! new attempt of the same item has its own key and may queue the same item
//! again. The receipt is best-effort: when it cannot be read, a missing row is
//! placed again, as before.

use std::path::{Path, PathBuf};

use agent_doc_queue::handback_followups::followup_landing_key;
use agent_doc_sqlite::state_store;

const STATE_KIND: &str = "followup_rows_landed";

fn state_identity(doc: &Path) -> Option<(PathBuf, String, String)> {
    let canonical = doc.canonicalize().ok()?;
    let hash = agent_doc_fs::document_state_hash(&canonical).ok()?;
    let project_root = agent_doc_fs::find_project_root(&canonical)
        .unwrap_or_else(|| canonical.parent().unwrap_or(Path::new(".")).to_path_buf());
    Some((project_root, hash, canonical.to_string_lossy().into_owned()))
}

/// Landing keys ([`followup_landing_key`]) recorded for `report_key`.
pub fn landed_rows(doc: &Path, report_key: &str) -> Vec<String> {
    let Some((project_root, document_hash, _)) = state_identity(doc) else {
        return Vec::new();
    };
    state_store::open_state_db(&project_root)
        .and_then(|conn| {
            state_store::load_queue_document_state_from_db(
                &conn,
                &document_hash,
                &format!("{STATE_KIND}:{report_key}"),
            )
        })
        .ok()
        .flatten()
        .and_then(|record| serde_json::from_str(&record.payload_json).ok())
        .unwrap_or_default()
}

/// Record that the document holds `rows` of `report_key`. Rows recorded
/// earlier stay recorded.
pub fn record_landed_rows(doc: &Path, report_key: &str, rows: &[String]) {
    let mut landed = landed_rows(doc, report_key);
    let before = landed.len();
    for row in rows {
        let key = followup_landing_key(row);
        if !landed.contains(&key) {
            landed.push(key);
        }
    }
    if landed.len() == before {
        return;
    }
    let Some((project_root, document_hash, canonical_path)) = state_identity(doc) else {
        return;
    };
    let result = serde_json::to_string(&landed)
        .map_err(anyhow::Error::from)
        .and_then(|payload_json| {
            let conn = state_store::open_state_db(&project_root)?;
            state_store::upsert_queue_document_bookkeeping_in_db(
                &conn,
                &state_store::QueueDocumentStateRecord {
                    document_hash,
                    state_kind: format!("{STATE_KIND}:{report_key}"),
                    canonical_path,
                    payload_json,
                    updated_at_secs: std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs(),
                },
            )
        });
    if let Err(err) = result {
        agent_doc_ops_log_io::log_op(
            doc,
            &format!("followup_landing_receipt_failed error={err:#} (#losefollowrows)"),
        );
    }
}
