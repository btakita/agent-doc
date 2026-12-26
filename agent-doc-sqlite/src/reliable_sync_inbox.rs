//! Controller-side durable receipt journal for reliable-sync liveness.
//!
//! The sender outbox may prune a frame only after the controller acknowledges it.
//! Consequently the receiver must make the liveness projection recoverable before
//! returning that acknowledgement. This module owns that SQLite commit boundary.

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use rusqlite::{Connection, Transaction, params};

const BUSY_TIMEOUT: Duration = Duration::from_secs(30);

const INBOX_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS reliable_sync_inbox_cursor (
    document_hash TEXT PRIMARY KEY,
    ack_through INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS reliable_sync_liveness_journal (
    source_key TEXT NOT NULL,
    epoch INTEGER NOT NULL,
    ops_json TEXT NOT NULL,
    PRIMARY KEY (source_key, epoch)
);
"#;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReliableSyncCursor {
    pub document_hash: String,
    pub ack_through: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReliableSyncLivenessRecord {
    /// Monotonic SQLite journal position used by warm readers to ingest only
    /// facts appended since their last durable refresh.
    pub rowid: i64,
    pub source_key: String,
    pub epoch: u64,
    pub ops_json: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReliableSyncInboxSnapshot {
    pub cursors: Vec<ReliableSyncCursor>,
    pub liveness: Vec<ReliableSyncLivenessRecord>,
}

fn open(path: &Path) -> Result<Connection> {
    crate::state_store::ensure_state_db_connections_allowed()?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| {
            format!("create reliable-sync inbox directory {}", parent.display())
        })?;
    }
    let connection = Connection::open(path)
        .with_context(|| format!("open reliable-sync inbox {}", path.display()))?;
    connection.busy_timeout(BUSY_TIMEOUT)?;
    ensure_schema(&connection)?;
    Ok(connection)
}

static SCHEMA_SHAPE: std::sync::OnceLock<Option<crate::schema_declaration::DeclaredShape>> =
    std::sync::OnceLock::new();

/// `#storeschemabatch`: every operation opens the inbox, so a fresh inbox gets
/// both tables in ONE transaction and a converged one is only read, taking no
/// write lock.
pub(crate) fn ensure_schema(connection: &Connection) -> Result<()> {
    crate::schema_declaration::declare_store_schema(connection, &SCHEMA_SHAPE, |connection| {
        connection.execute_batch(INBOX_SCHEMA)?;
        Ok(())
    })
}

fn sqlite_epoch(epoch: u64) -> Result<i64> {
    i64::try_from(epoch).map_err(|_| anyhow!("reliable-sync epoch {epoch} exceeds SQLite INTEGER"))
}

fn rust_epoch(epoch: i64) -> Result<u64> {
    u64::try_from(epoch).map_err(|_| anyhow!("negative reliable-sync epoch {epoch} in SQLite"))
}

fn insert_liveness_record(
    tx: &Transaction<'_>,
    source_key: &str,
    epoch: i64,
    ops_json: &str,
) -> Result<()> {
    match insert_liveness_record_reporting(tx, source_key, epoch, ops_json)? {
        LivenessJournalInsert::Recorded => Ok(()),
        LivenessJournalInsert::EpochConflict => Err(anyhow!(
            "reliable-sync epoch reuse for source {source_key} at {epoch} carried different liveness ops"
        )),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LivenessJournalInsert {
    /// The batch is journaled at `(source_key, epoch)` (fresh or identical redelivery).
    Recorded,
    /// `(source_key, epoch)` already holds a DIFFERENT batch.
    EpochConflict,
}

fn insert_liveness_record_reporting(
    tx: &Transaction<'_>,
    source_key: &str,
    epoch: i64,
    ops_json: &str,
) -> Result<LivenessJournalInsert> {
    tx.execute(
        "INSERT OR IGNORE INTO reliable_sync_liveness_journal \
         (source_key, epoch, ops_json) VALUES (?1, ?2, ?3)",
        params![source_key, epoch, ops_json],
    )?;
    let stored: String = tx.query_row(
        "SELECT ops_json FROM reliable_sync_liveness_journal \
         WHERE source_key = ?1 AND epoch = ?2",
        params![source_key, epoch],
        |row| row.get(0),
    )?;
    Ok(if stored == ops_json {
        LivenessJournalInsert::Recorded
    } else {
        LivenessJournalInsert::EpochConflict
    })
}

/// Stable 64-bit FNV-1a digest. Used only to give a reconciled epoch-reuse
/// batch a deterministic journal key, so redelivering the same conflicting
/// frame is idempotent instead of appending a row per retry.
fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// Journal source key for a liveness batch that arrived at an epoch the
/// receiver had already journaled with different ops (`#runfrontendissue`).
pub fn epoch_reuse_reconciled_source_key(source_key: &str, epoch: u64, ops_json: &str) -> String {
    format!(
        "{source_key}#epoch-reuse:{epoch}:{:016x}",
        fnv1a64(ops_json.as_bytes())
    )
}

/// How [`record_remote_frame_reconciling`] journaled an inbound frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteFrameReceipt {
    /// Receiver cursor after the commit (monotone).
    pub ack_through: u64,
    /// `Some(source_key)` when the sender re-used an already-journaled epoch with
    /// a different liveness batch and the batch was preserved under that
    /// reconciled journal key instead of being refused.
    pub epoch_reuse_reconciled: Option<String>,
}

/// Atomically durably record an inbound frame and advance its receive cursor.
///
/// `liveness_ops_json` is present only for liveness frames. The cursor is still
/// persisted for document-op and other reliable-sync frames, but those payloads
/// have their own canonical durability path and do not enter this journal.
///
/// Strict form: a different liveness batch at an already-journaled epoch is an
/// error. The controller's receive path uses [`record_remote_frame_reconciling`].
pub fn record_remote_frame(
    path: &Path,
    document_hash: &str,
    epoch: u64,
    liveness_ops_json: Option<&str>,
) -> Result<u64> {
    record_remote_frame_inner(path, document_hash, epoch, liveness_ops_json, false)
        .map(|receipt| receipt.ack_through)
}

/// [`record_remote_frame`] that never wedges a channel on sender epoch reuse
/// (`#runfrontendissue`).
///
/// A sender whose epoch allocator lost track of an already-delivered frame
/// (a lost ACK, a regressed cursor, two racing allocators) re-uses that epoch
/// for a NEW batch. Refusing it is a permanent head-of-line block: the
/// at-least-once sender retries the same frame forever and every later
/// liveness fact (including a live editor's `Open`/`Register` carrying
/// `operator_text_authority_v1`) never reaches the controller. Liveness ops are
/// state-based CRDT facts (OR-set membership, LWW registers), so folding both
/// batches is exactly as correct as folding them under distinct epochs. The
/// conflicting batch is therefore journaled under a deterministic reconciled
/// key and the cursor advances; nothing that was journaled is overwritten.
pub fn record_remote_frame_reconciling(
    path: &Path,
    document_hash: &str,
    epoch: u64,
    liveness_ops_json: Option<&str>,
) -> Result<RemoteFrameReceipt> {
    record_remote_frame_inner(path, document_hash, epoch, liveness_ops_json, true)
}

fn record_remote_frame_inner(
    path: &Path,
    document_hash: &str,
    epoch: u64,
    liveness_ops_json: Option<&str>,
    reconcile_epoch_reuse: bool,
) -> Result<RemoteFrameReceipt> {
    let mut connection = open(path)?;
    let tx = crate::immediate_transaction(&mut connection)?;
    let epoch_i64 = sqlite_epoch(epoch)?;
    // Keep the max join inside the UPSERT. A read-then-write max can still be
    // computed from a stale snapshot when two controller handles race; the SQL
    // expression evaluates against the row that actually wins the write lock.
    let ack_through_i64 = tx.query_row(
        "INSERT INTO reliable_sync_inbox_cursor (document_hash, ack_through) \
         VALUES (?1, ?2) \
         ON CONFLICT(document_hash) DO UPDATE SET \
             ack_through = MAX(reliable_sync_inbox_cursor.ack_through, excluded.ack_through) \
         RETURNING ack_through",
        params![document_hash, epoch_i64],
        |row| row.get::<_, i64>(0),
    )?;
    let ack_through = rust_epoch(ack_through_i64)?;
    let mut epoch_reuse_reconciled = None;
    if let Some(ops_json) = liveness_ops_json {
        if reconcile_epoch_reuse {
            if insert_liveness_record_reporting(&tx, document_hash, epoch_i64, ops_json)?
                == LivenessJournalInsert::EpochConflict
            {
                let reconciled = epoch_reuse_reconciled_source_key(document_hash, epoch, ops_json);
                insert_liveness_record(&tx, &reconciled, epoch_i64, ops_json)?;
                epoch_reuse_reconciled = Some(reconciled);
            }
        } else {
            insert_liveness_record(&tx, document_hash, epoch_i64, ops_json)?;
        }
    }
    tx.commit()?;
    Ok(RemoteFrameReceipt {
        ack_through,
        epoch_reuse_reconciled,
    })
}

/// Highest epoch the receiver has observed on `document_hash`'s channel: the
/// receive cursor joined with the newest journaled liveness epoch for that
/// source. A sender sharing this database must allocate strictly above it, or
/// its next frame re-uses an epoch the receiver already holds (`#runfrontendissue`).
pub fn receiver_epoch_frontier(path: &Path, document_hash: &str) -> Result<u64> {
    if !path.exists() {
        return Ok(0);
    }
    let connection = open(path)?;
    let frontier: i64 = connection.query_row(
        "SELECT MAX( \
             COALESCE((SELECT ack_through FROM reliable_sync_inbox_cursor WHERE document_hash = ?1), 0), \
             COALESCE((SELECT MAX(epoch) FROM reliable_sync_liveness_journal WHERE source_key = ?1), 0))",
        params![document_hash],
        |row| row.get(0),
    )?;
    rust_epoch(frontier)
}

/// Durably record a controller-originated liveness batch (for example an
/// OS-observed editor-process exit). There is no remote cursor to acknowledge.
pub fn record_local_liveness(
    path: &Path,
    source_key: &str,
    epoch: u64,
    ops_json: &str,
) -> Result<()> {
    let mut connection = open(path)?;
    let tx = crate::immediate_transaction(&mut connection)?;
    insert_liveness_record(&tx, source_key, sqlite_epoch(epoch)?, ops_json)?;
    tx.commit()?;
    Ok(())
}

/// Load the receiver cursors and every liveness fact needed to rebuild the
/// controller projection after a process recycle.
pub fn load(path: &Path) -> Result<ReliableSyncInboxSnapshot> {
    if !path.exists() {
        return Ok(ReliableSyncInboxSnapshot::default());
    }
    let connection = open(path)?;
    let cursors = {
        let mut statement = connection.prepare(
            "SELECT document_hash, ack_through FROM reliable_sync_inbox_cursor \
             ORDER BY document_hash",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        rows.map(|row| {
            let (document_hash, ack_through) = row?;
            Ok(ReliableSyncCursor {
                document_hash,
                ack_through: rust_epoch(ack_through)?,
            })
        })
        .collect::<Result<Vec<_>>>()?
    };
    let liveness = {
        let mut statement = connection.prepare(
            "SELECT rowid, source_key, epoch, ops_json FROM reliable_sync_liveness_journal \
             ORDER BY rowid",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?;
        rows.map(|row| {
            let (rowid, source_key, epoch, ops_json) = row?;
            Ok(ReliableSyncLivenessRecord {
                rowid,
                source_key,
                epoch: rust_epoch(epoch)?,
                ops_json,
            })
        })
        .collect::<Result<Vec<_>>>()?
    };
    Ok(ReliableSyncInboxSnapshot { cursors, liveness })
}

/// Load liveness facts appended after `rowid`.
///
/// Long-lived non-controller processes use this as a durable subscription
/// cursor. Replaying the returned rows is idempotent, while avoiding a full
/// journal decode before every editor-replica recovery attempt.
pub fn load_liveness_after(path: &Path, rowid: i64) -> Result<Vec<ReliableSyncLivenessRecord>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let connection = open(path)?;
    let mut statement = connection.prepare(
        "SELECT rowid, source_key, epoch, ops_json FROM reliable_sync_liveness_journal \
         WHERE rowid > ?1 ORDER BY rowid",
    )?;
    let rows = statement.query_map(params![rowid], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, String>(3)?,
        ))
    })?;
    rows.map(|row| {
        let (rowid, source_key, epoch, ops_json) = row?;
        Ok(ReliableSyncLivenessRecord {
            rowid,
            source_key,
            epoch: rust_epoch(epoch)?,
            ops_json,
        })
    })
    .collect()
}

/// Rows deleted per write transaction while compacting the liveness journal.
///
/// Compaction shares `state.db` with the controller's state-event ingress, so
/// it must never hold the SQLite write lock for long: candidates are planned
/// from a read snapshot (WAL readers do not block writers) and deleted in short
/// bounded transactions.
const LIVENESS_COMPACTION_DELETE_CHUNK: usize = 500;

/// Outcome of one [`compact_liveness_journal`] pass.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LivenessJournalCompaction {
    pub rows_before: usize,
    pub rows_removed: usize,
}

/// Drop journal rows that the caller's `plan` proves redundant
/// (`#sdkingressstall`).
///
/// The journal is append-only: every editor heartbeat re-journals the same
/// `Register`/`Alive`/`Sync` cell, so it grew to 497,353 rows / 305 MB on
/// `haiven-dev`, and every cold hydration decoded all of it. `plan` receives the
/// rows in replay order plus the indexes this layer pins — each source's newest
/// epoch, so a redelivered frame still meets its stored payload and keeps the
/// epoch-reuse guard — and returns the indexes that may be deleted. Deciding
/// redundancy needs the liveness op schema, which this crate does not own.
///
/// Deleting a planned row stays correct under concurrent appends: a newer row
/// can only supersede more, and no planned row is the winner the plan kept.
pub fn compact_liveness_journal(
    path: &Path,
    plan: impl FnOnce(
        &[ReliableSyncLivenessRecord],
        &std::collections::BTreeSet<usize>,
    ) -> Result<std::collections::BTreeSet<usize>>,
) -> Result<LivenessJournalCompaction> {
    if !path.exists() {
        return Ok(LivenessJournalCompaction::default());
    }
    let mut connection = open(path)?;
    let (rowids, records) = {
        let mut statement = connection.prepare(
            "SELECT rowid, source_key, epoch, ops_json FROM reliable_sync_liveness_journal \
             ORDER BY rowid",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?;
        let mut rowids = Vec::new();
        let mut records = Vec::new();
        for row in rows {
            let (rowid, source_key, epoch, ops_json) = row?;
            rowids.push(rowid);
            records.push(ReliableSyncLivenessRecord {
                rowid,
                source_key,
                epoch: rust_epoch(epoch)?,
                ops_json,
            });
        }
        (rowids, records)
    };
    let mut newest_per_source: std::collections::BTreeMap<&str, (u64, usize)> =
        std::collections::BTreeMap::new();
    for (index, record) in records.iter().enumerate() {
        let entry = newest_per_source
            .entry(record.source_key.as_str())
            .or_insert((record.epoch, index));
        if record.epoch >= entry.0 {
            *entry = (record.epoch, index);
        }
    }
    let pinned = newest_per_source
        .values()
        .map(|(_, index)| *index)
        .collect::<std::collections::BTreeSet<_>>();
    let removable = plan(&records, &pinned)?;
    if let Some(pinned_index) = removable.iter().find(|index| pinned.contains(index)) {
        return Err(anyhow!(
            "liveness journal compaction plan removed pinned row {pinned_index}"
        ));
    }
    let doomed = removable
        .iter()
        .map(|index| {
            rowids.get(*index).copied().ok_or_else(|| {
                anyhow!("liveness journal compaction plan named unknown row {index}")
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let rows_before = records.len();
    drop(records);
    let mut rows_removed = 0usize;
    for chunk in doomed.chunks(LIVENESS_COMPACTION_DELETE_CHUNK) {
        let tx = crate::immediate_transaction(&mut connection)?;
        {
            let mut statement =
                tx.prepare_cached("DELETE FROM reliable_sync_liveness_journal WHERE rowid = ?1")?;
            for rowid in chunk {
                rows_removed += statement.execute(params![rowid])?;
            }
        }
        tx.commit()?;
    }
    Ok(LivenessJournalCompaction {
        rows_before,
        rows_removed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_cursor_is_monotone_across_stale_writers_and_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reliable-sync.db");

        assert_eq!(record_remote_frame(&path, "doc", 9, None).unwrap(), 9);
        assert_eq!(record_remote_frame(&path, "doc", 3, None).unwrap(), 9);
        assert_eq!(record_remote_frame(&path, "doc", 12, None).unwrap(), 12);

        let snapshot = load(&path).unwrap();
        assert_eq!(
            snapshot.cursors,
            vec![ReliableSyncCursor {
                document_hash: "doc".into(),
                ack_through: 12,
            }]
        );
    }

    #[test]
    fn acknowledged_liveness_survives_reopen_and_duplicate_delivery() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reliable-sync.db");
        let ops = r#"[{"Open":{"document_hash":"doc","pid":7,"tag":"t1"}}]"#;

        assert_eq!(record_remote_frame(&path, "doc", 1, Some(ops)).unwrap(), 1);
        assert_eq!(record_remote_frame(&path, "doc", 1, Some(ops)).unwrap(), 1);

        let snapshot = load(&path).unwrap();
        assert_eq!(snapshot.liveness.len(), 1);
        assert_eq!(snapshot.liveness[0].ops_json, ops);
    }

    #[test]
    fn warm_reader_loads_only_liveness_appended_after_its_rowid() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reliable-sync.db");
        record_remote_frame(&path, "doc", 1, Some("[1]")).unwrap();
        record_local_liveness(&path, "controller-alive:7", 1, "[2]").unwrap();

        let initial = load_liveness_after(&path, 0).unwrap();
        assert_eq!(initial.len(), 2);
        let cursor = initial.last().unwrap().rowid;
        assert!(load_liveness_after(&path, cursor).unwrap().is_empty());

        record_remote_frame(&path, "doc", 2, Some("[3]")).unwrap();
        let appended = load_liveness_after(&path, cursor).unwrap();
        assert_eq!(appended.len(), 1);
        assert_eq!(appended[0].source_key, "doc");
        assert_eq!(appended[0].epoch, 2);
        assert_eq!(appended[0].ops_json, "[3]");
        assert!(appended[0].rowid > cursor);
    }

    #[test]
    fn epoch_reuse_with_a_different_payload_is_rejected_without_cursor_advance() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reliable-sync.db");
        record_remote_frame(&path, "doc", 2, Some("[]")).unwrap();

        let error = record_remote_frame(&path, "doc", 2, Some("[1]"))
            .expect_err("different payload at the same epoch must fail");
        assert!(error.to_string().contains("epoch reuse"));
        assert_eq!(load(&path).unwrap().cursors[0].ack_through, 2);
    }

    #[test]
    fn reconciling_receiver_preserves_both_batches_on_epoch_reuse_and_acks() {
        // `#runfrontendissue`: haiven-dev `frontend.md` journaled a `Close` at
        // epoch 32339 while the sender's cursor stayed at 32338, so the sender
        // re-used 32339 for a `Register`. The strict receiver refused it forever
        // and 4,424 later liveness frames (the live editor's `Open`/`Register`)
        // never reached the controller.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reliable-sync.db");
        let original = r#"[{"Close":{"document_hash":"doc","pid":7,"observed_tags":["t1"]}}]"#;
        let reused = r#"[{"Open":{"document_hash":"doc","pid":8,"tag":"t2"}}]"#;
        record_remote_frame(&path, "doc", 2, Some(original)).unwrap();

        let receipt = record_remote_frame_reconciling(&path, "doc", 2, Some(reused)).unwrap();
        assert_eq!(
            receipt.ack_through, 2,
            "the sender must be able to prune the frame"
        );
        let reconciled = receipt
            .epoch_reuse_reconciled
            .expect("epoch reuse is reported, not hidden");
        assert_eq!(
            reconciled,
            epoch_reuse_reconciled_source_key("doc", 2, reused)
        );

        // Redelivering the same conflicting frame is idempotent.
        let again = record_remote_frame_reconciling(&path, "doc", 2, Some(reused)).unwrap();
        assert_eq!(
            again.epoch_reuse_reconciled.as_deref(),
            Some(reconciled.as_str())
        );

        let snapshot = load(&path).unwrap();
        let journal = snapshot
            .liveness
            .iter()
            .map(|record| {
                (
                    record.source_key.as_str(),
                    record.epoch,
                    record.ops_json.as_str(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            journal,
            vec![("doc", 2, original), (reconciled.as_str(), 2, reused)],
            "neither batch is overwritten or dropped"
        );

        // A later fresh epoch on the channel continues normally.
        let next = record_remote_frame_reconciling(&path, "doc", 3, Some("[]")).unwrap();
        assert_eq!(next.ack_through, 3);
        assert!(next.epoch_reuse_reconciled.is_none());
    }

    #[test]
    fn receiver_frontier_covers_a_journaled_epoch_ahead_of_the_cursor() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reliable-sync.db");
        assert_eq!(receiver_epoch_frontier(&path, "doc").unwrap(), 0);
        record_remote_frame(&path, "doc", 4, Some("[]")).unwrap();
        assert_eq!(receiver_epoch_frontier(&path, "doc").unwrap(), 4);
        // A journal row ahead of the cursor (the frontend.md shape).
        record_local_liveness(&path, "doc", 9, "[1]").unwrap();
        assert_eq!(receiver_epoch_frontier(&path, "doc").unwrap(), 9);
        assert_eq!(receiver_epoch_frontier(&path, "other").unwrap(), 0);
    }

    #[test]
    fn compaction_deletes_planned_rows_and_never_a_pinned_newest_frame() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reliable-sync.db");
        for epoch in 1..=5 {
            record_remote_frame(&path, "doc", epoch, Some(&format!("[{epoch}]"))).unwrap();
        }
        record_local_liveness(&path, "controller-alive:9", 3, "[0]").unwrap();

        let report = compact_liveness_journal(&path, |records, pinned| {
            assert_eq!(records.len(), 6);
            // Newest `doc` frame (epoch 5) and the sole local row are pinned.
            assert_eq!(pinned, &std::collections::BTreeSet::from([4, 5]));
            Ok((0..4).collect())
        })
        .unwrap();
        assert_eq!(
            report,
            LivenessJournalCompaction {
                rows_before: 6,
                rows_removed: 4,
            }
        );
        let snapshot = load(&path).unwrap();
        let kept = snapshot
            .liveness
            .iter()
            .map(|record| (record.source_key.as_str(), record.epoch))
            .collect::<Vec<_>>();
        assert_eq!(kept, vec![("doc", 5), ("controller-alive:9", 3)]);
        // The cursor is untouched and a redelivery of the pinned frame still matches.
        assert_eq!(snapshot.cursors[0].ack_through, 5);
        assert_eq!(
            record_remote_frame(&path, "doc", 5, Some("[5]")).unwrap(),
            5
        );

        let error = compact_liveness_journal(&path, |_, pinned| Ok(pinned.clone()))
            .expect_err("a plan that removes a pinned row must be refused");
        assert!(error.to_string().contains("pinned"));
        assert_eq!(load(&path).unwrap().liveness.len(), 2);
    }
}
