//! Project-controller SQLite state store.
//!
//! This module owns every `rusqlite::Connection` interaction for the project
//! controller's durable actor/lease/dispatch/diagnostic/layout state, plus
//! storage-specific status records. Actor lifecycle vocabulary comes from
//! `agent-doc-controller`; this crate only serializes it.
//!
//! Orchestration glue (ops-log, layout projection emission, `read_bootstrap`,
//! drift verification) stays in
//! `agent-doc-orchestration`; this module exposes the SQL primitives those
//! callers stitch together.

use anyhow::{Context, Result};
pub use rusqlite::Connection;
pub use rusqlite::Transaction;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const STATE_DB_FILE: &str = "state.db";
use crate::write_lock::STATE_DB_BUSY_TIMEOUT;
const STATE_DB_SCHEMA_RETRY_INTERVAL: Duration = Duration::from_millis(10);
static STATE_DB_CONNECTIONS_FORBIDDEN: AtomicBool = AtomicBool::new(false);

thread_local! {
    static STATE_DB_READ_ONLY_SCOPE: Cell<bool> = const { Cell::new(false) };
}

use agent_doc_controller::actor::{
    ActorLastTransition, ActorRecord, ActorRevision, ActorState, ActorStoreWrite,
};
use agent_doc_state_backbone::{
    DocumentStateProjection, EditorViewBindingProjection, StateEvent as BackboneStateEvent,
    StateFact,
};

// ---------------------------------------------------------------------------
// Status types (moved from agent-doc-orchestration::project_controller).
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActorTransitionStatus {
    pub prior_generation: u64,
    pub new_generation: u64,
    pub caller: String,
    pub reason: String,
    pub old_pane: Option<String>,
    pub new_pane: String,
    pub old_window: Option<String>,
    pub new_window: Option<String>,
    pub timestamp: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SupervisorLeaseStatus {
    pub generation: u64,
    pub supervisor_pid: Option<u32>,
    pub supervisor_socket: Option<String>,
    pub last_heartbeat: Option<u64>,
    pub runtime_state: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DispatchAttemptStatus {
    pub receipt_id: u64,
    pub generation: u64,
    pub command_kind: String,
    pub accepted_stage: Option<String>,
    pub failed_stage: Option<String>,
    pub diagnostic_payload: Option<String>,
    pub result_status: Option<String>,
    pub proof_scope: Option<String>,
    pub dispatch_start_proven: bool,
    pub timestamp: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DispatchAttemptInsert<'a> {
    pub document_id: &'a str,
    pub generation: u64,
    pub command_kind: &'a str,
    pub accepted_stage: Option<&'a str>,
    pub failed_stage: Option<&'a str>,
    pub diagnostic_payload: &'a str,
    pub result_status: &'a str,
    pub proof_scope: &'a str,
    pub dispatch_start_proven: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectionDiagnosticStatus {
    pub projection: String,
    pub message: String,
    pub source_generation: Option<u64>,
    pub intended_hash: Option<String>,
    pub retry_status: Option<String>,
    pub timestamp: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueHeadStatus {
    pub document_id: String,
    pub queue_name: String,
    pub generation: Option<u64>,
    pub head_id: Option<String>,
    pub prompt: String,
    pub state: String,
    pub priority: u64,
    pub selected_at: u64,
    pub updated_at: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueControlStatus {
    pub receipt_id: u64,
    pub scope_kind: String,
    pub scope_id: String,
    pub state: String,
    pub reason: Option<String>,
    pub operation_receipt_id: Option<u64>,
    #[serde(default)]
    pub actor_generation: Option<u64>,
    #[serde(default)]
    pub target_item_id: Option<String>,
    #[serde(default)]
    pub lease_expires_at: Option<u64>,
    /// Whether this row currently governs queue admission. `state` is retained
    /// for audit even after a drain's generation/target lease is spent.
    #[serde(default)]
    pub effective: bool,
    #[serde(default)]
    pub effectiveness_reason: Option<String>,
    pub updated_at: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueueControlInsert<'a> {
    pub scope_kind: &'a str,
    pub scope_id: &'a str,
    pub state: &'a str,
    pub reason: Option<&'a str>,
    pub operation_receipt_id: Option<u64>,
    pub actor_generation: Option<u64>,
    pub target_item_id: Option<&'a str>,
    pub lease_expires_at: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueBackpressureStatus {
    pub receipt_id: u64,
    pub document_id: String,
    pub generation: Option<u64>,
    pub command_kind: String,
    pub capacity_class: String,
    pub reason: String,
    pub dispatch_receipt_id: Option<u64>,
    pub timestamp: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueueBackpressureInsert<'a> {
    pub document_id: &'a str,
    pub generation: Option<u64>,
    pub command_kind: &'a str,
    pub capacity_class: &'a str,
    pub reason: &'a str,
    pub dispatch_receipt_id: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdminOperationStatus {
    pub receipt_id: u64,
    pub operation_kind: String,
    pub document_id: Option<String>,
    pub status: String,
    pub diagnostic_payload: Option<String>,
    pub timestamp: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectionDiagnosticInsert<'a> {
    pub projection: &'a str,
    pub document_id: &'a str,
    pub message: &'a str,
    pub source_generation: Option<u64>,
    pub intended_hash: Option<&'a str>,
    pub retry_status: &'a str,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionOperatorStatus {
    pub record: Option<ActorRecord>,
    pub transitions: Vec<ActorTransitionStatus>,
    pub supervisor_lease: Option<SupervisorLeaseStatus>,
    pub dispatch_attempts: Vec<DispatchAttemptStatus>,
    pub projection_diagnostics: Vec<ProjectionDiagnosticStatus>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlPlaneStoreCounts {
    pub actor_documents: usize,
    pub live_actor_documents: usize,
    pub actor_transitions: usize,
    pub supervisor_leases: usize,
    pub state_events: usize,
    pub dispatch_receipts: usize,
    pub queue_heads: usize,
    pub document_cycles: usize,
    pub pending_mutations: usize,
    pub projection_diagnostics: usize,
    pub admin_operations: usize,
    pub queue_controls: usize,
    pub queue_backpressure: usize,
    pub crash_recovery_markers: usize,
    pub layout_states: usize,
}

impl ControlPlaneStoreCounts {
    pub fn total_authoritative_rows(&self) -> usize {
        self.actor_documents
            + self.actor_transitions
            + self.supervisor_leases
            + self.state_events
            + self.dispatch_receipts
            + self.queue_heads
            + self.document_cycles
            + self.pending_mutations
            + self.projection_diagnostics
            + self.admin_operations
            + self.queue_controls
            + self.queue_backpressure
            + self.crash_recovery_markers
            + self.layout_states
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionActorCloseoutMutation<'a> {
    pub item_id: &'a str,
    pub mutation_kind: &'a str,
    pub status: &'a str,
}

pub fn session_actor_closeout_mutations<'a>(
    pending_done_ids: &'a [String],
    pending_gated_ids: &'a [String],
    pending_kept_open_ids: &'a [String],
    reaped_pending_ids: &'a [String],
) -> Vec<SessionActorCloseoutMutation<'a>> {
    let mutation_groups: [(&'a [String], &'static str); 4] = [
        (pending_done_ids, "done"),
        (pending_gated_ids, "gated"),
        (pending_kept_open_ids, "kept_open"),
        (reaped_pending_ids, "reaped"),
    ];
    let mut mutations = Vec::new();
    for (ids, status) in mutation_groups {
        for item_id in ids.iter().map(String::as_str).filter(|id| !id.is_empty()) {
            mutations.push(SessionActorCloseoutMutation {
                item_id,
                mutation_kind: "backlog_completion",
                status,
            });
        }
    }
    mutations
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionActorCloseoutCommit<'a> {
    pub document_id: &'a str,
    pub cycle_id: &'a str,
    pub cycle_state: &'a str,
    pub queue_name: &'a str,
    pub queue_head_id: Option<&'a str>,
    pub queue_head_prompt: Option<&'a str>,
    pub queue_head_state: &'a str,
    pub response_commit: Option<&'a str>,
    pub mutations: Vec<SessionActorCloseoutMutation<'a>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateEventStatus {
    pub sequence: u64,
    pub event_id: String,
    pub document_hash: String,
    pub document_version: u64,
    pub domain: String,
    pub fact_type: String,
    pub payload_json: String,
    pub timestamp: u64,
}

/// One editor replica's durable replay acknowledgement for a document.
///
/// `peer_key` is derived from the PID-scoped editor registration rather than
/// supplied by the caller, so two editor processes (or two generations of one
/// editor identity) cannot overwrite each other's cursor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateEventPeerAck {
    pub document_hash: String,
    pub peer_key: String,
    pub registration_pid: u64,
    pub editor_id: String,
    pub acked_version: u64,
    pub acknowledged_at_secs: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StateEventWatermarkRetention {
    pub live_peer_count: usize,
    pub evicted_peer_rows: usize,
    pub minimum_acked_version: Option<u64>,
    pub deleted_event_rows: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StateEventInsert<'a> {
    pub event_id: &'a str,
    pub document_hash: &'a str,
    pub domain: &'a str,
    pub fact_type: &'a str,
    pub payload_json: &'a str,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalTurnFenceCheck<'a> {
    pub document_id: &'a str,
    pub document_hash: &'a str,
    pub expected_cycle_id: &'a str,
    pub session_id: Option<&'a str>,
    pub pane_id: Option<&'a str>,
    pub generation: Option<u64>,
    pub active_after_secs: u64,
    pub liveness_policy: TerminalTurnLivenessPolicy,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TerminalTurnLivenessPolicy {
    #[default]
    RequireInactive,
    Ignore,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FencedStateEventInsert {
    Applied(Vec<bool>),
    FenceChanged,
}

/// Result of moving one document's typed event history to a new path identity.
///
/// Editor acknowledgement cursors are intentionally retired instead of moved:
/// the renamed document is a new replica identity and must establish fresh
/// acknowledgements against the rekeyed ledger.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DocumentStateRekeyReport {
    pub state_events_rekeyed: usize,
    pub peer_acknowledgements_retired: usize,
}

// ---------------------------------------------------------------------------
// Connection + schema.
// ---------------------------------------------------------------------------

pub fn state_db_path(project_root: &Path) -> PathBuf {
    project_root.join(".agent-doc").join(STATE_DB_FILE)
}

/// Permanently forbid SQLite connections in this process.
///
/// Reloadable editor-native libraries call this during ABI initialization.
/// Their controller clients may publish facts and consume projections, but no
/// code path— including a legacy fallback in a transitive dependency—may map
/// the controller's WAL from the IDE process.
pub fn forbid_state_db_connections_for_process() {
    STATE_DB_CONNECTIONS_FORBIDDEN.store(true, Ordering::SeqCst);
}

pub fn state_db_connections_forbidden_for_process() -> bool {
    STATE_DB_CONNECTIONS_FORBIDDEN.load(Ordering::SeqCst)
}

/// Run `operation` with every ordinary state-store open on this thread forced
/// through SQLite's read-only connection mode. Status-only transactions use
/// this capability boundary so a legacy domain reader cannot accidentally
/// initialize, migrate, repair, or retention-prune the authoritative ledger.
pub fn with_state_db_read_only<T>(operation: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            STATE_DB_READ_ONLY_SCOPE.with(|slot| slot.set(self.0));
        }
    }

    STATE_DB_READ_ONLY_SCOPE.with(|slot| {
        let previous = slot.replace(true);
        let _restore = Restore(previous);
        operation()
    })
}

/// Whether the current thread is inside an intrinsically read-only state-store
/// transaction. Adjacent durable adapters (for example reliable-sync journal
/// hydration) use this to avoid opening their own schema-applying connections.
pub fn state_db_read_only_scope_active() -> bool {
    STATE_DB_READ_ONLY_SCOPE.with(Cell::get)
}

/// Open an existing state database without creating directories, initializing
/// schema, running migrations/repairs, or applying retention maintenance.
pub fn open_state_db_read_only(project_root: &Path) -> Result<Connection> {
    open_state_db_read_only_with_timeout(project_root, STATE_DB_BUSY_TIMEOUT)
}

pub fn open_state_db_read_only_with_timeout(
    project_root: &Path,
    busy_timeout: Duration,
) -> Result<Connection> {
    anyhow::ensure!(
        !state_db_connections_forbidden_for_process(),
        "SQLite state connections are forbidden in this process; use the Project Controller projection/command plane"
    );
    let path = state_db_path(project_root);
    agent_doc_fs::guard_test_runtime_target(&path, "a read-only state.db open");
    if !path.exists() {
        // A cold status probe must classify an absent ledger as empty without
        // creating `.agent-doc/state.db`. Give existing typed loaders the
        // canonical empty shape in process-local memory, then make even that
        // connection query-only so an accidental write still fails closed.
        let conn = Connection::open_in_memory().context("open empty read-only state projection")?;
        conn.busy_timeout(busy_timeout)?;
        declare_canonical_shape(&conn)?;
        conn.pragma_update(None, "query_only", true)?;
        return Ok(conn);
    }
    let conn = Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("failed to open {} read-only", path.display()))?;
    conn.busy_timeout(busy_timeout)?;
    Ok(conn)
}

/// Probe a persisted table without invoking schema initialization. Read-only
/// domain loaders use this to treat pre-migration absence as an empty
/// projection rather than upgrading the ledger during inspection.
pub fn state_table_exists(conn: &Connection, table: &str) -> Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
        params![table],
        |row| row.get(0),
    )
    .with_context(|| format!("probe state table {table}"))
}

/// Per-thread count of `state.db` round trips made through this module
/// (`#admissionleasechurn`).
///
/// Every short-lived writable connection costs more than its statements: the
/// first WAL sync of a new connection also syncs the `.agent-doc` directory,
/// and when the connection is the last one open it checkpoints the WAL into
/// the main file and deletes it, so the next writer recreates and re-syncs it.
/// Measured on a fresh project, one coordination-lease write through its own
/// connection cost five fsyncs, one of them for the commit itself. These
/// counters let tests and the preflight admission summary pin how many round
/// trips a protocol makes, independent of host speed.
///
/// Counts are per thread so concurrently running tests cannot perturb each
/// other; the admission path runs its state.db work on one thread.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StateDbIoCounters {
    /// Writable connections opened (schema-converging or event-ingress).
    pub writable_opens: u64,
    /// Coordination-lease rows written (publish, claim, refresh, or clear).
    pub lease_writes: u64,
}

thread_local! {
    static STATE_DB_IO_COUNTERS: Cell<StateDbIoCounters> =
        const { Cell::new(StateDbIoCounters { writable_opens: 0, lease_writes: 0 }) };
}

fn count_state_db_io(update: impl FnOnce(&mut StateDbIoCounters)) {
    STATE_DB_IO_COUNTERS.with(|cell| {
        let mut counters = cell.get();
        update(&mut counters);
        cell.set(counters);
    });
}

/// This thread's [`StateDbIoCounters`] so far. Callers measure a protocol by
/// subtracting a reading taken before it.
pub fn state_db_io_counters() -> StateDbIoCounters {
    STATE_DB_IO_COUNTERS.with(Cell::get)
}

impl StateDbIoCounters {
    /// Round trips made since `earlier` (a reading from the same thread).
    pub fn since(self, earlier: StateDbIoCounters) -> StateDbIoCounters {
        StateDbIoCounters {
            writable_opens: self.writable_opens.saturating_sub(earlier.writable_opens),
            lease_writes: self.lease_writes.saturating_sub(earlier.lease_writes),
        }
    }
}

/// Keeps one idle connection to `state.db` open so short-lived connections
/// closed meanwhile are never the database's *last* connection
/// (`#admissionleasechurn`).
///
/// SQLite checkpoints the WAL into the main file and deletes it whenever the
/// last connection to a WAL database closes. Admission opens and closes well
/// over a hundred connections (leases, the op log, projections), so each
/// write paid a WAL sync, a main-file sync, and a directory sync for the WAL it
/// then had to recreate. While this guard is held, an idle connection keeps
/// its shared lock on the database file, so those closes skip the checkpoint
/// and the WAL survives between writers. Durability is unchanged: every commit
/// is still synced to the WAL. Dropping the guard closes the connection, which
/// performs the one deferred checkpoint if it is then the last connection.
///
/// The connection never reads inside a transaction after setup and never
/// writes, so it holds no WAL read mark and cannot block a checkpoint or a
/// writer.
#[derive(Debug)]
pub struct StateDbCloseCheckpointDeferral {
    _connection: Connection,
}

/// Start deferring close checkpoints for an existing `state.db`.
///
/// Returns `Ok(None)` without touching the filesystem when the database does
/// not exist yet, when the thread is in a read-only scope, or when this
/// process may not open state connections. The guard is an optimization only;
/// callers should proceed without it on error.
pub fn defer_state_db_close_checkpoints(
    project_root: &Path,
) -> Result<Option<StateDbCloseCheckpointDeferral>> {
    if state_db_read_only_scope_active() || state_db_connections_forbidden_for_process() {
        return Ok(None);
    }
    let path = state_db_path(project_root);
    if !path.is_file() {
        return Ok(None);
    }
    agent_doc_fs::guard_test_runtime_target(&path, "a state.db close-checkpoint deferral");
    // No CREATE: an absent database is not this guard's to make, and no
    // schema convergence: the guard only needs a shared lock.
    let connection = Connection::open_with_flags(
        &path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("open {} to defer close checkpoints", path.display()))?;
    connection.busy_timeout(STATE_DB_BUSY_TIMEOUT)?;
    // One completed read puts the connection into WAL mode, where it keeps
    // the database file's shared lock until it closes.
    let journal_mode: String = connection.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
    if !journal_mode.eq_ignore_ascii_case("wal") {
        return Ok(None);
    }
    connection.query_row("SELECT count(*) FROM sqlite_master", [], |row| {
        row.get::<_, i64>(0)
    })?;
    Ok(Some(StateDbCloseCheckpointDeferral {
        _connection: connection,
    }))
}

pub fn open_state_db(project_root: &Path) -> Result<Connection> {
    open_state_db_with_timeout(project_root, STATE_DB_BUSY_TIMEOUT)
}

/// Open the already-initialized state database for the controller's serialized
/// state-event ingress lane without running whole-ledger convergence or
/// retention maintenance.
///
/// `open_state_db` deliberately performs best-effort retention and repairs
/// rows written by older binaries on every due open. Those are maintenance
/// operations, not part of accepting one new event. Running them while the
/// project controller holds its global ingress mutex made one large project's
/// maintenance pause every document in that project: sdk-dev measured 36s lock
/// holds and an eleven-minute waiter queue while the durable append itself was
/// tiny. The controller has already initialized this database before serving
/// requests, so the hot append path only needs a configured connection.
///
/// The first open in a process still takes the full initialization path. This
/// preserves additive-upgrade and corruption guarantees; only subsequent
/// controller ingress opens skip maintenance. Normal controller/supervisor
/// reads continue to call [`open_state_db`], so periodic maintenance remains
/// automatic and happens outside the state-event critical section.
pub fn open_state_db_for_event_ingress(project_root: &Path) -> Result<Connection> {
    open_state_db_for_event_ingress_with_timeout(project_root, STATE_DB_BUSY_TIMEOUT)
}

/// Open the initialized state database for a latency-bounded event sink.
///
/// Best-effort telemetry uses a short timeout so it can yield to lifecycle facts
/// instead of occupying the controller's serialized ingress lane for the normal
/// 30-second recovery budget. Lifecycle events continue to use
/// [`open_state_db_for_event_ingress`].
pub fn open_state_db_for_event_ingress_with_timeout(
    project_root: &Path,
    busy_timeout: Duration,
) -> Result<Connection> {
    anyhow::ensure!(
        !state_db_connections_forbidden_for_process(),
        "SQLite state connections are forbidden in this process; use the Project Controller projection/command plane"
    );
    let path = state_db_path(project_root);
    agent_doc_fs::guard_test_runtime_target(&path, "a state.db event-ingress open");
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if !schema_already_converged(&path) {
        return open_and_init_state_db(&path, busy_timeout).with_context(|| {
            format!(
                "authoritative state db {} is unavailable; refusing automatic replacement",
                path.display()
            )
        });
    }
    count_state_db_io(|counters| counters.writable_opens += 1);
    let conn = Connection::open(&path)
        .with_context(|| format!("failed to open {} for state-event ingress", path.display()))?;
    conn.busy_timeout(busy_timeout)?;
    conn.execute_batch("PRAGMA foreign_keys = ON;")?;
    Ok(conn)
}

const DOCUMENT_AUTHORITY_HANDOFF_DB_FILE: &str = "document-authority-handoff.db";
const DOCUMENT_AUTHORITY_HANDOFF_BUSY_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocumentAuthorityHandoff {
    pub document_hash: String,
    pub authority_epoch: u64,
    pub controller_generation: u64,
    pub payload_json: String,
}

impl DocumentAuthorityHandoff {
    /// The plane this row coalesces in, or `None` when the payload is not a
    /// `document_authority_observed` fact (GH #486).
    pub fn authority_plane(&self) -> Option<agent_doc_state_backbone::DocumentAuthorityPlane> {
        serde_json::from_str::<agent_doc_state_backbone::StateEvent>(&self.payload_json)
            .ok()
            .and_then(|event| event.document_authority_plane())
    }
}

/// What an acknowledgement leaves behind once its handoff row is gone
/// (`#predecessorlandandack`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocumentAuthorityAckReceipt {
    pub document_hash: String,
    pub controller_generation: u64,
    pub authority_epoch: u64,
    pub event_id: String,
}

pub fn document_authority_handoff_db_path(project_root: &Path) -> PathBuf {
    project_root
        .join(".agent-doc")
        .join(DOCUMENT_AUTHORITY_HANDOFF_DB_FILE)
}

fn open_document_authority_handoff_db(project_root: &Path) -> Result<Connection> {
    let path = document_authority_handoff_db_path(project_root);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut conn = Connection::open(&path)
        .with_context(|| format!("open document-authority handoff {}", path.display()))?;
    conn.busy_timeout(DOCUMENT_AUTHORITY_HANDOFF_BUSY_TIMEOUT)?;
    conn.execute_batch(
        r#"
        PRAGMA journal_mode = WAL;
        CREATE TABLE IF NOT EXISTS document_authority_plane_handoffs (
            document_hash TEXT NOT NULL,
            authority_plane TEXT NOT NULL,
            authority_epoch INTEGER NOT NULL,
            controller_generation INTEGER NOT NULL,
            payload_json TEXT NOT NULL,
            updated_at INTEGER NOT NULL,
            PRIMARY KEY (document_hash, authority_plane)
        );
        CREATE TABLE IF NOT EXISTS document_authority_plane_handoff_ack_receipts (
            document_hash TEXT NOT NULL,
            controller_generation INTEGER NOT NULL,
            authority_plane TEXT NOT NULL,
            authority_epoch INTEGER NOT NULL,
            event_id TEXT NOT NULL,
            updated_at INTEGER NOT NULL,
            PRIMARY KEY (document_hash, controller_generation, authority_plane)
        );
        "#,
    )?;
    migrate_legacy_document_authority_handoffs(&mut conn)?;
    Ok(conn)
}

/// Coalescing slot for a payload that does not decode as a
/// `document_authority_observed` fact. The drain rejects such a row; the slot
/// only keeps it from aliasing a real plane.
const UNDECODED_AUTHORITY_PLANE: &str = "undecoded";
/// Plane label for an acknowledgement receipt a pre-plane binary wrote. Its
/// payload is gone, so its plane is unknown; it reconciles like any receipt.
const LEGACY_AUTHORITY_PLANE: &str = "legacy";
const LEGACY_DOCUMENT_AUTHORITY_HANDOFFS_TABLE: &str = "document_authority_handoffs";
const LEGACY_DOCUMENT_AUTHORITY_ACK_RECEIPTS_TABLE: &str =
    "document_authority_handoff_ack_receipts";

/// The plane one handoff payload coalesces in.
///
/// The handoff keeps the newest observation per document *per plane*. A
/// single latest-value slot per document let a read-path disk stamp replace
/// an editor observation the controller had not yet ledgered; the editor
/// plane then never reached `state.db`, and the disk-write guard took a
/// lapsed controller membership for a proven detach and replaced the open
/// editor's buffer on disk (GH #486).
fn document_authority_handoff_plane(payload_json: &str) -> &'static str {
    serde_json::from_str::<agent_doc_state_backbone::StateEvent>(payload_json)
        .ok()
        .and_then(|event| event.document_authority_plane())
        .map_or(UNDECODED_AUTHORITY_PLANE, |plane| plane.as_str())
}

fn sqlite_table_exists(conn: &Connection, table: &str) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
            [table],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

fn upsert_document_authority_plane_handoff(
    conn: &Connection,
    document_hash: &str,
    authority_plane: &str,
    authority_epoch: i64,
    controller_generation: i64,
    payload_json: &str,
    updated_at: i64,
) -> Result<bool> {
    Ok(conn.execute(
        r#"
        INSERT INTO document_authority_plane_handoffs (
            document_hash,
            authority_plane,
            authority_epoch,
            controller_generation,
            payload_json,
            updated_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
        ON CONFLICT(document_hash, authority_plane) DO UPDATE SET
            authority_epoch = excluded.authority_epoch,
            controller_generation = MAX(
                document_authority_plane_handoffs.controller_generation,
                excluded.controller_generation
            ),
            payload_json = excluded.payload_json,
            updated_at = excluded.updated_at
        WHERE excluded.authority_epoch >= document_authority_plane_handoffs.authority_epoch
        "#,
        params![
            document_hash,
            authority_plane,
            authority_epoch,
            controller_generation,
            payload_json,
            updated_at
        ],
    )? > 0)
}

fn upsert_document_authority_plane_ack_receipt(
    conn: &Connection,
    document_hash: &str,
    controller_generation: i64,
    authority_plane: &str,
    authority_epoch: i64,
    event_id: &str,
    updated_at: i64,
) -> Result<()> {
    conn.execute(
        r#"
        INSERT INTO document_authority_plane_handoff_ack_receipts (
            document_hash,
            controller_generation,
            authority_plane,
            authority_epoch,
            event_id,
            updated_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
        ON CONFLICT(document_hash, controller_generation, authority_plane) DO UPDATE SET
            authority_epoch = excluded.authority_epoch,
            event_id = excluded.event_id,
            updated_at = excluded.updated_at
        WHERE excluded.authority_epoch
            >= document_authority_plane_handoff_ack_receipts.authority_epoch
        "#,
        params![
            document_hash,
            controller_generation,
            authority_plane,
            authority_epoch,
            event_id,
            updated_at
        ],
    )?;
    Ok(())
}

/// Move rows a pre-plane binary wrote into the per-plane tables.
///
/// This runs on every open, not once: during an upgrade recycle the retiring
/// controller still runs the old binary and keeps writing the legacy tables.
/// They stay in place (emptied) so that writer keeps working; its ACK of a row
/// moved here finds nothing to delete, and this controller's drain ledgers the
/// moved row (a duplicate append resolves by event id).
fn migrate_legacy_document_authority_handoffs(conn: &mut Connection) -> Result<()> {
    let legacy_handoffs = sqlite_table_exists(conn, LEGACY_DOCUMENT_AUTHORITY_HANDOFFS_TABLE)?;
    let legacy_receipts = sqlite_table_exists(conn, LEGACY_DOCUMENT_AUTHORITY_ACK_RECEIPTS_TABLE)?;
    if !legacy_handoffs && !legacy_receipts {
        return Ok(());
    }
    let transaction = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if legacy_handoffs {
        let rows = {
            let mut statement = transaction.prepare(
                "SELECT document_hash, authority_epoch, controller_generation, payload_json, updated_at \
                 FROM document_authority_handoffs",
            )?;
            statement
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, i64>(4)?,
                    ))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?
        };
        for (document_hash, authority_epoch, controller_generation, payload_json, updated_at) in
            &rows
        {
            upsert_document_authority_plane_handoff(
                &transaction,
                document_hash,
                document_authority_handoff_plane(payload_json),
                *authority_epoch,
                *controller_generation,
                payload_json,
                *updated_at,
            )?;
        }
        if !rows.is_empty() {
            transaction.execute("DELETE FROM document_authority_handoffs", [])?;
        }
    }
    if legacy_receipts {
        let rows = {
            let mut statement = transaction.prepare(
                "SELECT document_hash, controller_generation, authority_epoch, event_id, updated_at \
                 FROM document_authority_handoff_ack_receipts",
            )?;
            statement
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, i64>(4)?,
                    ))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?
        };
        for (document_hash, controller_generation, authority_epoch, event_id, updated_at) in &rows {
            upsert_document_authority_plane_ack_receipt(
                &transaction,
                document_hash,
                *controller_generation,
                LEGACY_AUTHORITY_PLANE,
                *authority_epoch,
                event_id,
                *updated_at,
            )?;
        }
        if !rows.is_empty() {
            transaction.execute("DELETE FROM document_authority_handoff_ack_receipts", [])?;
        }
    }
    transaction.commit()?;
    Ok(())
}

/// Durably retain the newest authority observation for one document plane.
///
/// This database is intentionally separate from `state.db`: accepting a
/// telemetry handoff must not wait behind state-ledger maintenance. The row is
/// latest-value per document *and plane* (GH #486): a newer
/// disk observation never displaces an editor observation that has not reached
/// the ledger, and vice versa. Generation never moves backwards here, and an
/// ordinary claim refuses to move it backwards too, so an in-flight predecessor
/// cannot reclaim a row a live successor already owns. The serving controller
/// moves a generation backwards only through
/// [`reclaim_abandoned_document_authority_handoff`], after the durable bootstrap
/// proves that higher generation is not a live controller
/// (`#abandonedreplacementhandoff`).
pub fn enqueue_document_authority_handoff(
    project_root: &Path,
    handoff: &DocumentAuthorityHandoff,
) -> Result<bool> {
    let conn = open_document_authority_handoff_db(project_root)?;
    upsert_document_authority_plane_handoff(
        &conn,
        &handoff.document_hash,
        document_authority_handoff_plane(&handoff.payload_json),
        sqlite_i64(handoff.authority_epoch, "authority handoff epoch")?,
        sqlite_i64(
            handoff.controller_generation,
            "authority handoff controller generation",
        )?,
        &handoff.payload_json,
        sqlite_i64(timestamp_secs(), "authority handoff timestamp")?,
    )
}

pub fn load_document_authority_handoffs(
    project_root: &Path,
) -> Result<Vec<DocumentAuthorityHandoff>> {
    let conn = open_document_authority_handoff_db(project_root)?;
    let mut statement = conn.prepare(
        "SELECT document_hash, authority_epoch, controller_generation, payload_json \
         FROM document_authority_plane_handoffs \
         ORDER BY document_hash, authority_epoch, authority_plane",
    )?;
    let rows = statement
        .query_map([], document_authority_handoff_from_row)?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn document_authority_handoff_from_row(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<DocumentAuthorityHandoff> {
    Ok(DocumentAuthorityHandoff {
        document_hash: row.get(0)?,
        authority_epoch: row.get::<_, i64>(1)?.max(0) as u64,
        controller_generation: row.get::<_, i64>(2)?.max(0) as u64,
        payload_json: row.get(3)?,
    })
}

/// The newest pending authority observation for one document, across planes.
///
/// Latest-authority readers use this. A reader that needs both planes uses
/// [`load_document_authority_plane_handoffs`]. At an equal epoch the editor
/// plane wins, matching the projection's tie rule.
pub fn load_document_authority_handoff(
    project_root: &Path,
    document_hash: &str,
) -> Result<Option<DocumentAuthorityHandoff>> {
    Ok(
        load_document_authority_plane_handoffs(project_root, document_hash)?
            .into_iter()
            .max_by_key(|handoff| {
                (
                    handoff.authority_epoch,
                    handoff.authority_plane()
                        == Some(agent_doc_state_backbone::DocumentAuthorityPlane::Editor),
                )
            }),
    )
}

/// Every pending authority observation for one document, at most one per
/// plane, oldest epoch first (GH #486).
pub fn load_document_authority_plane_handoffs(
    project_root: &Path,
    document_hash: &str,
) -> Result<Vec<DocumentAuthorityHandoff>> {
    if !document_authority_handoff_db_path(project_root).exists() {
        return Ok(Vec::new());
    }
    let conn = open_document_authority_handoff_db(project_root)?;
    let mut statement = conn.prepare(
        "SELECT document_hash, authority_epoch, controller_generation, payload_json \
         FROM document_authority_plane_handoffs WHERE document_hash = ?1 \
         ORDER BY authority_epoch, authority_plane",
    )?;
    let rows = statement
        .query_map([document_hash], document_authority_handoff_from_row)?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

pub fn claim_document_authority_handoff(
    project_root: &Path,
    document_hash: &str,
    authority_epoch: u64,
    controller_generation: u64,
) -> Result<bool> {
    let conn = open_document_authority_handoff_db(project_root)?;
    Ok(conn.execute(
        "UPDATE document_authority_plane_handoffs SET controller_generation = ?3 \
         WHERE document_hash = ?1 AND authority_epoch = ?2 AND controller_generation <= ?3",
        params![
            document_hash,
            sqlite_i64(authority_epoch, "authority handoff epoch")?,
            sqlite_i64(
                controller_generation,
                "authority handoff controller generation"
            )?,
        ],
    )? > 0)
}

/// Move one abandoned higher generation's claim back to `controller_generation`.
///
/// `#abandonedreplacementhandoff`: [`claim_document_authority_handoff`] will not
/// do this. A preparing replacement can claim a row and die before promotion;
/// the older controller that keeps serving must be able to take that exact
/// generation back. The caller proves the higher generation is not a live
/// controller. This update names that generation, so a live successor's claim
/// is not a match.
pub fn reclaim_abandoned_document_authority_handoff(
    project_root: &Path,
    document_hash: &str,
    authority_epoch: u64,
    from_generation: u64,
    controller_generation: u64,
) -> Result<bool> {
    let conn = open_document_authority_handoff_db(project_root)?;
    Ok(conn.execute(
        "UPDATE document_authority_plane_handoffs SET controller_generation = ?4 \
         WHERE document_hash = ?1 AND authority_epoch = ?2 AND controller_generation = ?3 \
           AND ?3 > ?4",
        params![
            document_hash,
            sqlite_i64(authority_epoch, "authority handoff epoch")?,
            sqlite_i64(from_generation, "authority handoff controller generation")?,
            sqlite_i64(
                controller_generation,
                "authority handoff controller generation"
            )?,
        ],
    )? > 0)
}

/// Delete an acknowledged handoff row and record its receipt, atomically.
///
/// `#predecessorlandandack`: the delete alone would leave nothing for a successor
/// that loaded the ledger before this row's event committed. The receipt survives
/// the row, naming the event for that successor to reconcile. One document keeps
/// one receipt per generation and plane, holding that plane's newest epoch: a
/// latest-value older epoch of the same plane cannot change what the newer one's
/// reconcile folds, but the other plane's event can land in the ledger after it
/// (GH #486).
///
/// `#sameepochhandoffackloss`: the delete also fences on the payload the drain
/// loaded. One document plane has one row, and a same-epoch observation replaces that
/// payload without moving the epoch or the claimed generation. Acknowledging the
/// loaded event must not delete the replacement, and a receipt is written only
/// when that exact row was the one removed.
pub fn acknowledge_document_authority_handoff(
    project_root: &Path,
    document_hash: &str,
    authority_epoch: u64,
    controller_generation: u64,
    event_id: &str,
    payload_json: &str,
) -> Result<bool> {
    let mut conn = open_document_authority_handoff_db(project_root)?;
    let epoch = sqlite_i64(authority_epoch, "authority handoff epoch")?;
    let generation = sqlite_i64(
        controller_generation,
        "authority handoff controller generation",
    )?;
    let transaction = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let acknowledged = transaction.execute(
        "DELETE FROM document_authority_plane_handoffs \
         WHERE document_hash = ?1 AND authority_epoch = ?2 AND controller_generation = ?3 \
           AND payload_json = ?4",
        params![document_hash, epoch, generation, payload_json],
    )? > 0;
    if acknowledged {
        upsert_document_authority_plane_ack_receipt(
            &transaction,
            document_hash,
            generation,
            document_authority_handoff_plane(payload_json),
            epoch,
            event_id,
            sqlite_i64(timestamp_secs(), "authority handoff timestamp")?,
        )?;
    }
    transaction.commit()?;
    Ok(acknowledged)
}

/// The acknowledgement receipts older generations left for
/// `controller_generation` to reconcile (`#predecessorlandandack`).
///
/// Strictly older only: a controller's own acknowledgements are already folded
/// into its projection. A newer generation's receipt is not returned here. The
/// serving controller loads those separately and keeps one only when that
/// generation is abandoned (`#abandonedreplacementhandoff`); a live successor's
/// receipt stays for the controller it was written for.
pub fn load_document_authority_ack_receipts_before(
    project_root: &Path,
    controller_generation: u64,
) -> Result<Vec<DocumentAuthorityAckReceipt>> {
    let conn = open_document_authority_handoff_db(project_root)?;
    let mut statement = conn.prepare(
        "SELECT document_hash, controller_generation, authority_epoch, event_id \
         FROM document_authority_plane_handoff_ack_receipts \
         WHERE controller_generation < ?1 \
         ORDER BY document_hash, controller_generation, authority_epoch",
    )?;
    let rows = statement
        .query_map(
            [sqlite_i64(
                controller_generation,
                "authority handoff controller generation",
            )?],
            |row| {
                Ok(DocumentAuthorityAckReceipt {
                    document_hash: row.get(0)?,
                    controller_generation: row.get::<_, i64>(1)?.max(0) as u64,
                    authority_epoch: row.get::<_, i64>(2)?.max(0) as u64,
                    event_id: row.get(3)?,
                })
            },
        )?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Acknowledgement receipts a newer generation wrote
/// (`#abandonedreplacementhandoff`).
///
/// This is the read. The serving controller discards one only after the durable
/// bootstrap proves that generation is not a live controller. A live successor's
/// receipt must stay for the controller it was written for.
pub fn load_document_authority_ack_receipts_after(
    project_root: &Path,
    controller_generation: u64,
) -> Result<Vec<DocumentAuthorityAckReceipt>> {
    let conn = open_document_authority_handoff_db(project_root)?;
    let mut statement = conn.prepare(
        "SELECT document_hash, controller_generation, authority_epoch, event_id \
         FROM document_authority_plane_handoff_ack_receipts \
         WHERE controller_generation > ?1 \
         ORDER BY document_hash, controller_generation, authority_epoch",
    )?;
    let rows = statement
        .query_map(
            [sqlite_i64(
                controller_generation,
                "authority handoff controller generation",
            )?],
            |row| {
                Ok(DocumentAuthorityAckReceipt {
                    document_hash: row.get(0)?,
                    controller_generation: row.get::<_, i64>(1)?.max(0) as u64,
                    authority_epoch: row.get::<_, i64>(2)?.max(0) as u64,
                    event_id: row.get(3)?,
                })
            },
        )?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Discard exactly this receipt. A newer one the same generation wrote since it
/// was read stays for the next reconcile.
pub fn discard_document_authority_ack_receipt(
    project_root: &Path,
    receipt: &DocumentAuthorityAckReceipt,
) -> Result<bool> {
    let conn = open_document_authority_handoff_db(project_root)?;
    Ok(conn.execute(
        "DELETE FROM document_authority_plane_handoff_ack_receipts \
         WHERE document_hash = ?1 AND controller_generation = ?2 \
           AND authority_epoch = ?3 AND event_id = ?4",
        params![
            receipt.document_hash,
            sqlite_i64(
                receipt.controller_generation,
                "authority handoff controller generation"
            )?,
            sqlite_i64(receipt.authority_epoch, "authority handoff epoch")?,
            receipt.event_id,
        ],
    )? > 0)
}

/// Open the authoritative state database with a caller-owned contention bound.
///
/// Latency-sensitive optional projections use this instead of inheriting the
/// normal 30-second recovery budget. The schema and corruption guarantees are
/// identical to [`open_state_db`].
pub fn open_state_db_with_timeout(
    project_root: &Path,
    busy_timeout: Duration,
) -> Result<Connection> {
    if state_db_read_only_scope_active() {
        return open_state_db_read_only_with_timeout(project_root, busy_timeout);
    }
    anyhow::ensure!(
        !state_db_connections_forbidden_for_process(),
        "SQLite state connections are forbidden in this process; use the Project Controller projection/command plane"
    );
    let path = state_db_path(project_root);
    // `#testisolationleaks`: a test never opens (or creates) a state.db outside
    // its runtime scope.
    agent_doc_fs::guard_test_runtime_target(&path, "a state.db open");
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // state.db is the authoritative state-machine ledger. Never replace it on
    // the normal execution path: doing so would silently discard captured
    // intent and make recovery projections look authoritative. Corruption must
    // fail closed until an explicit repair reconstructs a proven ledger.
    open_and_init_state_db(&path, busy_timeout).with_context(|| {
        format!(
            "authoritative state db {} is unavailable; refusing automatic replacement",
            path.display()
        )
    })
}

/// Header every real SQLite database starts with.
const SQLITE_FILE_HEADER: &[u8] = b"SQLite format 3\0";

/// Forensic description of the bytes SQLite refused to open
/// (`#flakystatedbfixture`).
///
/// The refusal used to name the path and nothing else, which is why this failure
/// has been unresolved through several sightings: by the time anyone looks, the
/// offending file is gone (a test `TempDir`) or has been recovered by hand, and
/// nothing recorded whether it was a torn page-1 of a real ledger or a file that
/// was never a database at all. Those two have opposite causes and opposite
/// remedies, so a refusal that cannot tell them apart restarts the diagnosis
/// from zero every time.
///
/// **Measured while diagnosing that flake, because the obvious guess is wrong:**
/// a `state.db` of exactly 0 or 1 bytes opens *cleanly* — SQLite initialises it
/// as a new database. `NotADatabase` starts at **two** bytes of bad header. So
/// "the writer created the file and exited before writing the header" cannot
/// produce this failure, and "is the file empty?" is never the question worth
/// asking. The question is what the first page actually holds, which is what
/// this records.
fn state_db_file_evidence(path: &Path) -> String {
    format!(
        "evidence: {}; wal={}; shm={}",
        state_db_main_file_evidence(path),
        state_db_sibling_evidence(path, "-wal"),
        state_db_sibling_evidence(path, "-shm"),
    )
}

fn state_db_main_file_evidence(path: &Path) -> String {
    let Ok(metadata) = std::fs::metadata(path) else {
        return "main=absent".to_string();
    };
    let mut head = [0u8; 16];
    let read = std::fs::File::open(path)
        .and_then(|mut file| {
            use std::io::Read;
            file.read(&mut head)
        })
        .unwrap_or(0);
    let head = &head[..read];
    let header = if head.starts_with(SQLITE_FILE_HEADER) {
        // A real header with unreadable pages: a ledger that WAS a database.
        "sqlite"
    } else {
        // Never a database, or a page-1 torn badly enough to lose the magic.
        "foreign"
    };
    let hex: String = head.iter().map(|byte| format!("{byte:02x}")).collect();
    let printable: String = head
        .iter()
        .map(|byte| {
            if byte.is_ascii_graphic() || *byte == b' ' {
                *byte as char
            } else {
                '.'
            }
        })
        .collect();
    format!(
        "main={} bytes header={header} first16={hex} ({printable})",
        metadata.len()
    )
}

fn state_db_sibling_evidence(path: &Path, suffix: &str) -> String {
    let mut sibling = path.as_os_str().to_os_string();
    sibling.push(suffix);
    match std::fs::metadata(PathBuf::from(sibling)) {
        Ok(metadata) => format!("{} bytes", metadata.len()),
        Err(_) => "absent".to_string(),
    }
}

/// Paths whose schema this process has already converged (`#adopenfast`).
///
/// Schema convergence is idempotent and declared entirely by this binary, so
/// repeating it on every open buys nothing while costing a large `execute_batch`
/// plus eight `PRAGMA table_info` probes. Reactive state projection folds and
/// `log_op` can open the same db hundreds of times per turn, which made that
/// per-open cost the dominant redundant work on the route path. Converge once
/// per path per process; a concurrently-upgraded schema from another binary
/// would carry columns this process does not know about anyway.
static STATE_DB_SCHEMA_CONVERGED: parking_lot::Mutex<Option<std::collections::BTreeSet<PathBuf>>> =
    parking_lot::Mutex::new(None);

fn schema_already_converged(path: &Path) -> bool {
    STATE_DB_SCHEMA_CONVERGED
        .lock()
        .as_ref()
        .is_some_and(|converged| converged.contains(path))
}

fn mark_schema_converged(path: &Path) {
    STATE_DB_SCHEMA_CONVERGED
        .lock()
        .get_or_insert_with(std::collections::BTreeSet::new)
        .insert(path.to_path_buf());
}

/// Forget this process's convergence memo. Tests that rebuild a database under
/// the same path need the next open to re-declare the schema.
pub fn reset_state_db_schema_convergence_memo() {
    *STATE_DB_SCHEMA_CONVERGED.lock() = None;
}

/// UNRESOLVED — `state.db` has been observed corrupting itself in the field.
///
/// 2026-07-19, `agent-loop`: a 73MB `state.db` (plus an 8.8MB WAL) failed
/// `PRAGMA integrity_check` with 101 errors, all of the form
/// `Tree N page P cell C: 2nd reference to page Q` — b-tree pages referenced
/// from two parents. Blast radius was total: `.recover` reattributed rows into
/// the wrong tables, `registry_entries` came back with NULL `document_id`
/// primary keys, and every agent-doc command on the project failed.
///
/// **The cause is not known.** The settings below are not obviously implicated:
/// `journal_mode = WAL` with a 30s `busy_timeout` is a sound multi-process
/// configuration, and no crash was correlated with the corruption. Do not
/// assume it was a one-off. If it recurs, these are the untested suspects,
/// roughly in order of how much they would explain a double-referenced page:
///
/// - **`synchronous` is never set**, so it takes SQLite's default. Under WAL, a
///   checkpoint racing power loss or an OS-level crash can tear the main db.
///   Worth pinning explicitly (`NORMAL` is the usual WAL choice; `FULL` is
///   safer and slower) rather than inheriting whatever the build defaults to.
/// - **Many concurrent writers.** Five-plus supervisors plus CLI invocations
///   share one file; the same `.agent-doc/state.db` is also opened by the
///   sibling tmux-router registry code. Cross-process WAL correctness depends
///   on every opener agreeing on locking mode and on the file living on a
///   filesystem with working POSIX advisory locks.
/// - **A killed process mid-checkpoint.** Supervisors are force-killed on some
///   recovery paths; a SIGKILL during checkpoint is a classic source of this
///   exact signature.
///
/// Recovery that worked: `sqlite3 state.db ".recover" | sqlite3 fresh.db`,
/// verify `integrity_check`, drop rows whose primary key came back NULL, then
/// let the registry rebuild from live panes (`agent-doc fix`). Preserve the
/// corrupt original — it is the only evidence for diagnosing this properly.
fn open_and_init_state_db(path: &Path, busy_timeout: Duration) -> Result<Connection> {
    count_state_db_io(|counters| counters.writable_opens += 1);
    let conn =
        Connection::open(path).with_context(|| format!("failed to open {}", path.display()))?;
    conn.busy_timeout(busy_timeout)?;
    let started = Instant::now();
    loop {
        match initialize_state_db_memoizing_shape(&conn, path) {
            Ok(()) => break,
            Err(error) if is_state_db_lock_error(&error) && started.elapsed() < busy_timeout => {
                let remaining = busy_timeout.saturating_sub(started.elapsed());
                std::thread::sleep(STATE_DB_SCHEMA_RETRY_INTERVAL.min(remaining));
            }
            // Corruption is not retryable and not self-explanatory. Attach the
            // recovery steps here, at the single chokepoint every caller opens
            // through, so no command can surface a bare "database disk image is
            // malformed" with no way forward.
            Err(error) if is_state_db_corruption_error(&error) => {
                let project_root = project_root_for_state_db_path(path);
                // Record what the bytes were BEFORE anything recovers or
                // deletes them. The recovery steps below tell the operator to
                // preserve the corrupt copy, but a test fixture's `TempDir` is
                // gone before anyone can act on that, which is exactly why
                // `#flakystatedbfixture` has stayed undiagnosed.
                return Err(error
                    .context(state_db_file_evidence(path))
                    .context(state_db_corruption_guidance(&project_root)));
            }
            Err(error) => return Err(error),
        }
    }
    Ok(conn)
}

/// Recover the project root from a `<root>/.agent-doc/state.db` path.
fn project_root_for_state_db_path(path: &Path) -> PathBuf {
    path.parent()
        .and_then(|agent_doc_dir| agent_doc_dir.parent())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// True when `error` is SQLite reporting structural corruption
/// (`SQLITE_CORRUPT` / `SQLITE_NOTADB`).
pub fn is_state_db_corruption_error(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<rusqlite::Error>(),
            Some(rusqlite::Error::SqliteFailure(sqlite, _))
                if matches!(
                    sqlite.code,
                    rusqlite::ffi::ErrorCode::DatabaseCorrupt
                        | rusqlite::ffi::ErrorCode::NotADatabase
                )
        )
    })
}

/// Operator-facing recovery instructions for a corrupt state db.
///
/// Corruption previously surfaced as a bare `database disk image is malformed`
/// behind a wall of "failed to prune ..." warnings, with no indication of what
/// to do — every command failed and the operator had to work out the recovery
/// by hand. `state.db` holds cycle/closeout state and is rebuildable: the
/// documents themselves live in git, and the session registry re-derives from
/// live panes. Say so, and name the exact steps.
pub fn state_db_corruption_guidance(project_root: &Path) -> String {
    let db = state_db_path(project_root).display().to_string();
    format!(
        "state db is corrupt: {db}\n\
         `state.db` holds cycle/closeout state and is rebuildable — documents live in git and the \
         session registry re-derives from live panes.\n\
         Recover with:\n  \
         1. stop writers:   pkill -f 'agent-doc (controller|start) '\n  \
         2. keep evidence:  mv {db} {db}.corrupt-$(date +%s)\n  \
         3. rebuild:        agent-doc admin detect   # recreates a clean db\n  \
         4. restore panes:  agent-doc fix\n\
         Preserve the corrupt copy — it is the only evidence for diagnosing the cause."
    )
}

fn is_state_db_lock_error(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<rusqlite::Error>(),
            Some(rusqlite::Error::SqliteFailure(sqlite, _))
                if matches!(
                    sqlite.code,
                    rusqlite::ffi::ErrorCode::DatabaseBusy
                        | rusqlite::ffi::ErrorCode::DatabaseLocked
                )
        )
    })
}

pub fn initialize_state_db(conn: &Connection) -> Result<()> {
    declare_canonical_shape(conn)?;
    converge_state_db_data(conn)
}

/// The shape half: table/column/index declarations only.
///
/// This is what the per-process memo may skip — it depends solely on this
/// binary's declarations, so re-running it against a database this process
/// already converged is a guaranteed no-op.
///
/// `#releasegateflake`: the declarations commit as ONE immediate transaction.
/// `execute_batch` runs each statement in autocommit, so declaring a fresh
/// database used to commit every `CREATE TABLE` / `CREATE INDEX` separately,
/// and under `journal_mode = WAL` with the default `synchronous` each of those
/// commits is a WAL `fsync`. Preflight admission on a new project paid ~44 of
/// them on top of its other ~120 commits, and its wall time tracks fsync
/// latency, not CPU: one sequential debug-build admission took ~0.7s on tmpfs,
/// ~3s on a busy disk, and 7.2-7.6s while other writers kept that disk
/// fsyncing, with nothing in it waiting on another process. One transaction makes
/// the fresh declaration one commit (one `fsync`), and an already-converged
/// database commits nothing at all. It is also atomic: a process killed
/// mid-declaration can no longer leave a half-declared schema behind.
fn declare_canonical_shape(conn: &Connection) -> Result<()> {
    // Connection settings first: `journal_mode` cannot change and
    // `foreign_keys` is a no-op inside a transaction.
    apply_canonical_connection_pragmas(conn)?;
    let shape = crate::write_lock::immediate_transaction_unchecked(conn)
        .context("begin canonical state.db shape declaration")?;
    create_canonical_tables(&shape)?;
    // One canonical declaration (`#canonicalschema`): `create_canonical_tables`
    // states the full current shape, and these converge an existing database
    // onto it from the same declarations.
    converge_added_columns(&shape)?;
    ensure_canonical_indexes(&shape)?;
    shape
        .commit()
        .context("commit canonical state.db shape declaration")
}

/// Per-connection settings every `state.db` opener applies before declaring
/// the shape. They must run outside a transaction.
fn apply_canonical_connection_pragmas(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        r#"
-- NOTE: `synchronous` is deliberately absent here only because nobody has
-- chosen a value, not because the default was validated. See the unresolved
-- corruption notes on `open_and_init_state_db` before changing these.
PRAGMA foreign_keys = ON;
PRAGMA journal_mode = WAL;
PRAGMA busy_timeout = 30000;
"#,
    )
    .context("apply state.db connection pragmas")
}

/// The data half: convergence over *rows*, which other processes keep writing.
///
/// This must run on **every** open. Unlike the shape, these steps are not
/// idempotent with respect to time: another binary (or an older one) can append
/// a retired event variant after our first open, and skipping retirement would
/// let that row reach a parser that rejects it.
fn converge_state_db_data(conn: &Connection) -> Result<()> {
    converge_state_event_document_versions(conn)?;
    run_state_event_retention_if_due(conn);
    retire_removed_state_event_variants(conn)?;
    Ok(())
}

/// `#adopenfast`: converge the shape once per path per process, the data always.
fn initialize_state_db_memoizing_shape(conn: &Connection, path: &Path) -> Result<()> {
    if !schema_already_converged(path) {
        declare_canonical_shape(conn)?;
        mark_schema_converged(path);
    }
    converge_state_db_data(conn)
}

/// The canonical schema: every table at its **full current shape**.
///
/// This is the single declaration of what the database looks like
/// (`#canonicalschema`). It is not a historical record — when a column is added,
/// it goes here *and* into [`CANONICAL_ADDED_COLUMNS`] so existing databases
/// converge, and `canonical_schema_declares_every_added_column` fails if the two
/// disagree.
fn create_canonical_tables(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS documents (
            document_id TEXT PRIMARY KEY,
            canonical_path TEXT NOT NULL,
            session_id TEXT NOT NULL,
            generation INTEGER NOT NULL,
            pane_id TEXT NOT NULL,
            window_id TEXT NOT NULL,
            harness_id TEXT NOT NULL,
            actor_state TEXT NOT NULL,
            launch_mode TEXT,
            controller_epoch INTEGER,
            last_transition_id INTEGER,
            window_transition_id INTEGER
        );

        CREATE TABLE IF NOT EXISTS actor_transitions (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            document_id TEXT NOT NULL,
            prior_generation INTEGER NOT NULL,
            new_generation INTEGER NOT NULL,
            caller TEXT NOT NULL,
            reason TEXT NOT NULL,
            old_pane TEXT,
            new_pane TEXT NOT NULL,
            old_window TEXT,
            new_window TEXT,
            timestamp INTEGER NOT NULL
        );

CREATE TABLE IF NOT EXISTS supervisor_leases (
            document_id TEXT NOT NULL,
            generation INTEGER NOT NULL,
            supervisor_pid INTEGER,
            supervisor_socket TEXT,
            last_heartbeat INTEGER,
            runtime_state TEXT,
            ready_registered_at INTEGER,
            PRIMARY KEY (document_id, generation)
);

CREATE TABLE IF NOT EXISTS coordination_leases (
scope_kind TEXT NOT NULL,
scope_id TEXT NOT NULL,
holder TEXT NOT NULL,
holder_pid INTEGER,
heartbeat_secs INTEGER NOT NULL,
PRIMARY KEY (scope_kind, scope_id)
);

CREATE TABLE IF NOT EXISTS project_runtime_state (
state_key TEXT PRIMARY KEY,
payload TEXT NOT NULL,
updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS document_runtime_state (
document_hash TEXT NOT NULL,
state_kind TEXT NOT NULL,
canonical_path TEXT NOT NULL,
payload_json TEXT NOT NULL,
updated_at_ms INTEGER NOT NULL,
PRIMARY KEY (document_hash, state_kind)
);

CREATE TABLE IF NOT EXISTS editor_transport_health (
document_hash TEXT PRIMARY KEY,
session_id TEXT NOT NULL,
consecutive_timeouts INTEGER NOT NULL,
degraded INTEGER NOT NULL,
recycle_attempted INTEGER NOT NULL,
last_delivery_id TEXT,
last_transport TEXT NOT NULL,
updated_at_secs INTEGER NOT NULL,
consecutive_rejections INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS editor_op_captures (
    document_hash TEXT PRIMARY KEY,
    canonical_path TEXT NOT NULL,
    base_hash TEXT NOT NULL,
    ops_json TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

        CREATE TABLE IF NOT EXISTS state_events (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            event_id TEXT NOT NULL UNIQUE,
            document_hash TEXT NOT NULL,
            domain TEXT NOT NULL,
            fact_type TEXT NOT NULL,
            payload_json TEXT NOT NULL,
            timestamp INTEGER NOT NULL,
            document_version INTEGER NOT NULL DEFAULT 0
        );

        CREATE TABLE IF NOT EXISTS state_event_peer_acks (
            document_hash TEXT NOT NULL,
            peer_key TEXT NOT NULL,
            registration_pid INTEGER NOT NULL,
            editor_id TEXT NOT NULL,
            acked_version INTEGER NOT NULL DEFAULT 0,
            acknowledged_at_secs INTEGER NOT NULL,
            PRIMARY KEY (document_hash, peer_key)
        );

        CREATE INDEX IF NOT EXISTS state_event_peer_acks_document_version
            ON state_event_peer_acks(document_hash, acked_version);

        CREATE TABLE IF NOT EXISTS state_schema_migrations (
            migration_id TEXT PRIMARY KEY,
            applied_at INTEGER NOT NULL
        );

CREATE INDEX IF NOT EXISTS state_events_document_hash_id
ON state_events(document_hash, id);

-- Recovery reads recent content-bearing facts by type. Keep those reads
-- proportional to the requested checkpoint window instead of replaying the
-- document's complete event history.
CREATE INDEX IF NOT EXISTS state_events_document_hash_fact_type_id
ON state_events(document_hash, fact_type, id);

-- Closeout/cycle projections never consume document-authority observations.
-- Keep their hot replay index bounded to the durable facts they do consume;
-- authority observations are intentionally excluded from this partial index.
CREATE INDEX IF NOT EXISTS state_events_cycle_projection_document_hash_id
ON state_events(document_hash, id)
WHERE fact_type <> 'document_authority_observed';

        CREATE TABLE IF NOT EXISTS dispatch_attempts (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            document_id TEXT NOT NULL,
            generation INTEGER NOT NULL,
            command_kind TEXT NOT NULL,
            accepted_stage TEXT,
            failed_stage TEXT,
            diagnostic_payload TEXT,
            result_status TEXT,
            proof_scope TEXT,
            dispatch_start_proven INTEGER NOT NULL DEFAULT 0,
            timestamp INTEGER NOT NULL
        );

        -- `#netadv5` R8: durable dispatch idempotency. One row per applied
        -- dispatch request key; a retransmitted copy is answered from
        -- `outcome_json` instead of injecting a second trigger. Survives
        -- controller restart (unlike the in-memory command map).
        CREATE TABLE IF NOT EXISTS dispatch_request_keys (
            document_id TEXT NOT NULL,
            request_key TEXT NOT NULL,
            outcome_json TEXT NOT NULL,
            timestamp INTEGER NOT NULL,
            PRIMARY KEY (document_id, request_key)
        );

        CREATE TABLE IF NOT EXISTS projection_diagnostics (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            projection TEXT NOT NULL,
            document_id TEXT NOT NULL,
            message TEXT NOT NULL,
            timestamp INTEGER NOT NULL,
            source_generation INTEGER,
            intended_hash TEXT,
            retry_status TEXT
        );

        CREATE TABLE IF NOT EXISTS queue_heads (
            document_id TEXT NOT NULL,
            queue_name TEXT NOT NULL,
            generation INTEGER,
            head_id TEXT,
            prompt TEXT NOT NULL,
            state TEXT NOT NULL,
            priority INTEGER NOT NULL DEFAULT 0,
            selected_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            PRIMARY KEY (document_id, queue_name)
        );

        -- `#fr79` head provenance: which queue heads the BINARY created by
        -- mirroring a backlog item, as opposed to heads the operator typed
        -- directly.
        --
        -- Needed because "this head's id has no tracked item" cannot by itself
        -- mean "orphaned": a queue head is not required to have a backlog item
        -- at all — operators author `do [#id]` heads directly, and a document
        -- need not carry a backlog component. Striking on absence alone deleted
        -- legitimate queued work and failed 12 preflight tests. Only a head the
        -- mirror created and whose backlog id later vanished is real drift.
        --
        -- Absence of a row means "unknown provenance", which callers must treat
        -- as operator-authored (never strike). That makes the rollout safe by
        -- construction: documents predating this table record nothing, so no
        -- existing head can be struck until the mirror observes it again.
        CREATE TABLE IF NOT EXISTS queue_head_provenance (
            document_id TEXT NOT NULL,
            head_identity TEXT NOT NULL,
            source TEXT NOT NULL,
            recorded_at INTEGER NOT NULL,
            PRIMARY KEY (document_id, head_identity)
        );

        CREATE TABLE IF NOT EXISTS queue_controls (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            scope_kind TEXT NOT NULL,
            scope_id TEXT NOT NULL,
            state TEXT NOT NULL,
            reason TEXT,
            operation_receipt_id INTEGER,
            actor_generation INTEGER,
            target_item_id TEXT,
            lease_expires_at INTEGER,
            updated_at INTEGER NOT NULL,
            UNIQUE(scope_kind, scope_id)
        );

CREATE TABLE IF NOT EXISTS queue_backpressure (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            document_id TEXT NOT NULL,
            generation INTEGER,
            command_kind TEXT NOT NULL,
            capacity_class TEXT NOT NULL,
            reason TEXT NOT NULL,
            dispatch_receipt_id INTEGER,
            timestamp INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS queue_document_state (
    document_hash TEXT NOT NULL,
    state_kind TEXT NOT NULL,
    canonical_path TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    updated_at_secs INTEGER NOT NULL,
    PRIMARY KEY (document_hash, state_kind)
);

CREATE INDEX IF NOT EXISTS queue_document_state_kind
ON queue_document_state(state_kind);

        CREATE TABLE IF NOT EXISTS document_cycles (
            document_id TEXT NOT NULL,
            cycle_id TEXT NOT NULL,
            state TEXT NOT NULL,
            queue_head_id TEXT,
            response_commit TEXT,
            updated_at INTEGER NOT NULL,
            PRIMARY KEY (document_id, cycle_id)
        );

        CREATE TABLE IF NOT EXISTS context_manifest (
            document_id TEXT NOT NULL,
            session_id TEXT NOT NULL,
            cycle_id TEXT NOT NULL,
            harness TEXT NOT NULL DEFAULT 'unknown',
            prompt_fingerprint TEXT NOT NULL,
            pack_ids_json TEXT NOT NULL,
            chunk_ids_json TEXT NOT NULL,
            token_count INTEGER NOT NULL CHECK(token_count >= 0),
            created_at INTEGER NOT NULL,
            PRIMARY KEY (document_id, cycle_id)
        );

        CREATE INDEX IF NOT EXISTS context_manifest_session_created
        ON context_manifest(document_id, session_id, created_at);

        CREATE TABLE IF NOT EXISTS context_injections (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            document_id TEXT NOT NULL,
            session_id TEXT NOT NULL,
            cycle_id TEXT NOT NULL,
            harness TEXT NOT NULL,
            pack_id TEXT NOT NULL,
            chunk_id TEXT NOT NULL,
            content_hash TEXT NOT NULL,
            source_uri TEXT NOT NULL,
            range_start INTEGER,
            range_end INTEGER,
            injected_at INTEGER NOT NULL,
            injection_mode TEXT NOT NULL CHECK(
                injection_mode IN (
                    'expanded',
                    'referenced',
                    'skipped_duplicate',
                    'stale_ignored'
                )
            ),
            CHECK(range_start IS NULL OR range_end IS NULL OR range_start <= range_end),
            UNIQUE(
                document_id,
                cycle_id,
                pack_id,
                chunk_id,
                content_hash,
                injection_mode
            )
        );

        CREATE INDEX IF NOT EXISTS context_injections_document_chunk
        ON context_injections(document_id, chunk_id, id);

        CREATE INDEX IF NOT EXISTS context_injections_document_content_hash
        ON context_injections(document_id, content_hash, id);

        CREATE INDEX IF NOT EXISTS context_injections_session_chunk
        ON context_injections(document_id, session_id, chunk_id, id);

        CREATE INDEX IF NOT EXISTS context_injections_session_content_hash
        ON context_injections(document_id, session_id, content_hash, id);

        CREATE INDEX IF NOT EXISTS context_injections_cycle_mode
        ON context_injections(document_id, cycle_id, injection_mode, id);

        CREATE TABLE IF NOT EXISTS pending_mutations (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            document_id TEXT NOT NULL,
            cycle_id TEXT NOT NULL,
            item_id TEXT NOT NULL,
            mutation_kind TEXT NOT NULL,
            status TEXT NOT NULL,
            recorded_at INTEGER NOT NULL,
            UNIQUE(document_id, cycle_id, item_id, mutation_kind)
        );

        CREATE TABLE IF NOT EXISTS admin_operations (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            operation_kind TEXT NOT NULL,
            document_id TEXT,
            status TEXT NOT NULL,
            diagnostic_payload TEXT,
            timestamp INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS crash_recovery_markers (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            marker_kind TEXT NOT NULL,
            dedupe_key TEXT,
            document_id TEXT,
            generation INTEGER,
            status TEXT NOT NULL,
            diagnostic_payload TEXT,
            timestamp INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS layout_states (
            scope TEXT PRIMARY KEY,
            columns_json TEXT NOT NULL,
            updated_at INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS controller_bootstrap (
            scope TEXT PRIMARY KEY,
            bootstrap_json TEXT NOT NULL,
            updated_at INTEGER NOT NULL
        );

        -- `#steergatelog`: one row per steering settle/delivery decision.
        -- `row_json` is the decision as made (features, tier) and is never
        -- rewritten; the outcome facts and label merge in monotonically
        -- (first observation wins). Bounded by `STEERING_GATE_LOG_MAX_ROWS`.
        CREATE TABLE IF NOT EXISTS steering_gate_log (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            row_key TEXT NOT NULL UNIQUE,
            document TEXT NOT NULL,
            consumer TEXT NOT NULL,
            phase TEXT NOT NULL,
            decided_at_ms INTEGER NOT NULL,
            row_json TEXT NOT NULL,
            delivered_at_ms INTEGER,
            superseded_at_ms INTEGER,
            re_edited_at_ms INTEGER,
            label TEXT
        );
        "#,
    )?;
    Ok(())
}

/// How often a single process re-runs `state_events` retention
/// (`#retentionperiodic`).
///
/// Retention used to be latched once per process. That is correct for a
/// short-lived CLI invocation but wrong for the two processes that write the
/// most: `controller serve` and the supervisor run for days, so they pruned once
/// at startup and then accumulated unbounded until an operator noticed the
/// database had grown again and ran `agent-doc gc` by hand. Re-running on an
/// interval makes retention automatic for long-lived processes while keeping the
/// per-RPC `open_state_db` path free of repeated `state_events` scans.
///
/// This is strictly a superset of the old behavior: the first open in any
/// process still prunes immediately.
const STATE_EVENT_RETENTION_INTERVAL: Duration = Duration::from_secs(900);

/// Monotonic millis of the last retention pass, **keyed by database path**.
///
/// A single process opens more than one project's `state.db`: the cross-project
/// controller sweeps (`reap_orphaned_preparing_controllers_all_projects`) walk
/// every project root in one run. A process-global stamp would let the first
/// project consume the interval window and leave every other project unpruned —
/// the same "one process, one prune" gap this whole change exists to close, just
/// sliced by project instead of by time. A missing entry means "never ran for
/// this database" and is always due.
static STATE_EVENT_RETENTION_LAST_RUN_MS: parking_lot::Mutex<Option<BTreeMap<String, u64>>> =
    parking_lot::Mutex::new(None);

/// Process start, used as the monotonic origin for the retention interval.
/// `Instant` is not `const`-constructible, so the origin is created lazily.
static STATE_EVENT_RETENTION_ORIGIN: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

fn state_event_retention_elapsed_ms() -> u64 {
    STATE_EVENT_RETENTION_ORIGIN
        .get_or_init(Instant::now)
        .elapsed()
        .as_millis()
        .min(u64::MAX as u128) as u64
}

/// Pure interval policy for [`run_state_event_retention_if_due`]
/// (`#retentionperiodic`).
///
/// `last_run_ms == u64::MAX` is the "never ran in this process" sentinel and is
/// always due. A non-monotonic `now_ms` (clock shim in tests) is treated as due
/// rather than deferring forever.
pub fn state_event_retention_due(last_run_ms: u64, now_ms: u64, interval: Duration) -> bool {
    if last_run_ms == u64::MAX || now_ms < last_run_ms {
        return true;
    }
    now_ms - last_run_ms >= interval.as_millis().min(u64::MAX as u128) as u64
}

/// Run every `state_events` retention pass, best-effort, at most once per
/// [`STATE_EVENT_RETENTION_INTERVAL`] per database: per process, and across
/// processes through the durable [`STATE_EVENT_RETENTION_STAMP_KEY`] stamp.
///
/// Retention is maintenance, never a reason to fail state-db open: each pass
/// logs and continues, and the run stamp only advances on a fully clean pass so
/// a transient failure retries at the next open instead of waiting out the
/// whole interval.
fn run_state_event_retention_if_due(conn: &Connection) {
    let now_ms = state_event_retention_elapsed_ms();
    // Key by database path so each project gets its own interval. `None` (an
    // in-memory or path-less connection) shares one key, which is correct: they
    // are all the same anonymous database from retention's point of view.
    let key = conn.path().unwrap_or_default().to_string();
    // Claim the window before doing the work so concurrent opens in the same
    // process do not all scan `state_events` at once.
    let last_run_ms = {
        let mut guard = STATE_EVENT_RETENTION_LAST_RUN_MS.lock();
        let stamps = guard.get_or_insert_with(BTreeMap::new);
        let last_run_ms = stamps.get(&key).copied().unwrap_or(u64::MAX);
        if !state_event_retention_due(last_run_ms, now_ms, STATE_EVENT_RETENTION_INTERVAL) {
            return;
        }
        stamps.insert(key.clone(), now_ms);
        last_run_ms
    };
    // `#q-8383c546c6ca`: the interval is per database, not per process. Every
    // short-lived process (each hook, each preflight) used to run the whole
    // pass on its first open; on the live 740 MB `haiven-dev` `state.db` that
    // was 1-3s of correlated scans in front of the first read. A process that
    // ran a clean pass within the interval leaves a durable stamp in the
    // database, and this open skips.
    let wall_now_ms = retention_wall_clock_ms();
    if retention_stamp_is_fresh(conn, wall_now_ms, STATE_EVENT_RETENTION_INTERVAL) {
        return;
    }
    let clean = run_state_event_retention_passes(conn);
    if clean {
        // Best-effort: a missing stamp only means the next process prunes.
        let _ = upsert_project_runtime_state_in_db(
            conn,
            STATE_EVENT_RETENTION_STAMP_KEY,
            &wall_now_ms.to_string(),
            wall_now_ms,
        );
    } else {
        let mut guard = STATE_EVENT_RETENTION_LAST_RUN_MS.lock();
        // Restore the previous stamp so a transient failure retries at the next
        // open instead of waiting out the whole interval.
        let stamps = guard.get_or_insert_with(BTreeMap::new);
        if last_run_ms == u64::MAX {
            stamps.remove(&key);
        } else {
            stamps.insert(key, last_run_ms);
        }
    }
}

/// Every retention pass, best-effort; `true` when all of them succeeded.
fn run_state_event_retention_passes(conn: &Connection) -> bool {
    let mut clean = true;
    for (label, outcome) in [
        (
            "document_authority_observed",
            prune_document_authority_observations_to(conn, DOCUMENT_AUTHORITY_OBSERVED_MAX_ROWS),
        ),
        (
            "crdt_recovery_projection_checkpointed",
            prune_superseding_fact_to(
                conn,
                "crdt_recovery_projection_checkpointed",
                CRDT_RECOVERY_CHECKPOINTS_KEPT_PER_DOCUMENT,
            ),
        ),
        ("document_baseline", prune_document_baseline_events(conn)),
        (
            "editor_op_capture_checkpointed",
            prune_superseding_fact_to(conn, "editor_op_capture_checkpointed", 2),
        ),
        (
            "editor_op_capture_cleared",
            prune_superseding_fact_to(conn, "editor_op_capture_cleared", 2),
        ),
        (
            "response_captured",
            prune_superseding_fact_to(
                conn,
                "response_captured",
                RESPONSE_CAPTURES_KEPT_PER_DOCUMENT,
            ),
        ),
        (
            "turn_intent_checkpointed",
            prune_superseding_fact_to(
                conn,
                "turn_intent_checkpointed",
                TURN_INTENT_CHECKPOINTS_KEPT_PER_DOCUMENT,
            ),
        ),
        (
            "realtime_steering_observed",
            prune_superseded_realtime_steering_observations(conn),
        ),
        (
            "undo_checkpointed",
            prune_superseding_fact_to(conn, "undo_checkpointed", UNDO_FACTS_KEPT_PER_DOCUMENT),
        ),
        (
            "undo_checkpoint_cleared",
            prune_superseding_fact_to(
                conn,
                "undo_checkpoint_cleared",
                UNDO_FACTS_KEPT_PER_DOCUMENT,
            ),
        ),
        (
            EDITOR_VIEW_BINDING_FACT_TYPE,
            prune_editor_view_binding_facts(conn),
        ),
        (
            "visible_write_commit_candidate_observed",
            prune_superseded_visible_write_commit_candidates(conn),
        ),
        (
            "document_write_deferred",
            prune_converged_document_write_intents(conn),
        ),
        // Not a `state_events` fact, but the same retention concern and the same
        // interval: an append-mostly audit trail on a long-lived controller.
        ("crash_recovery_markers", prune_crash_recovery_markers(conn)),
    ] {
        if let Err(err) = outcome {
            clean = false;
            eprintln!("[agent-doc] warning: failed to prune {label} events: {err:#}");
        }
    }
    clean
}

/// `project_runtime_state` key of the durable cross-process retention stamp:
/// the wall-clock millis of the last clean pass over this database.
const STATE_EVENT_RETENTION_STAMP_KEY: &str = "state_event_retention_last_clean_pass_ms";

fn retention_wall_clock_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis().min(u64::MAX as u128) as u64)
        .unwrap_or_default()
}

/// Whether the database records a clean pass less than `interval` before
/// `now_ms`. A missing or unreadable stamp, or one from the future (a clock
/// step), is stale, so retention runs.
fn retention_stamp_is_fresh(conn: &Connection, now_ms: u64, interval: Duration) -> bool {
    load_project_runtime_state_from_db(conn, STATE_EVENT_RETENTION_STAMP_KEY)
        .ok()
        .flatten()
        .and_then(|stamp| stamp.parse::<u64>().ok())
        .is_some_and(|last_ms| {
            now_ms >= last_ms
                && now_ms - last_ms < interval.as_millis().min(u64::MAX as u128) as u64
        })
}

/// Drop rows of a **superseding** `state_events` fact beyond the newest
/// `keep_per_document` for each document.
///
/// Shared by every fact whose `DocumentStateProjection::apply_fact` arm assigns
/// its projection field wholesale (`= Some(..)`), which makes replaying only the
/// newest rows byte-identical to replaying all of them. Callers must verify that
/// property per fact type — an accumulating fact needs projection-mirroring
/// retention instead (see [`prune_converged_document_write_intents`]).
///
/// `fact_type` is a static caller-supplied literal, never user input.
fn prune_superseding_fact_to(
    conn: &Connection,
    fact_type: &'static str,
    keep_per_document: i64,
) -> Result<()> {
    if keep_per_document < 1 {
        return Ok(());
    }
    // A row is superseded when at least `keep_per_document` NEWER rows of the
    // same fact exist for the same document. The correlated count is driven by
    // `state_events_document_hash_fact_type_id`, which already orders by id
    // within (document_hash, fact_type), so this needs no additional index.
    //
    // Bounded batches so a one-time cleanup of a legacy backlog cannot balloon a
    // single WAL frame or hold the write lock for the whole scan.
    delete_state_events_planned_by_read(
        conn,
        r#"
        SELECT e.rowid FROM state_events e
        WHERE e.fact_type = ?1
          AND (
            SELECT COUNT(*) FROM state_events n
            WHERE n.fact_type = ?1
              AND n.document_hash = e.document_hash
              AND n.id > e.id
          ) >= ?2
        LIMIT 2000
        "#,
        params![fact_type, keep_per_document],
    )
    .with_context(|| format!("failed to prune superseded {fact_type} events"))?;
    Ok(())
}

/// Delete the `state_events` rows a read-only `select_rowids` query names,
/// batch by batch, until it names none (`#sdkingressstall`).
///
/// Retention used to run `DELETE ... WHERE rowid IN (<scan>)`. SQLite takes the
/// WAL write lock when such a statement STARTS, so the whole correlated scan —
/// measured at 0.33-0.46s for `visible_write_commit_candidate_observed` on the
/// 630 MB `haiven-dev` `state.db`, and deleting nothing — ran under the write
/// lock. Every process's first `open_state_db` runs retention, so an install
/// fan-out that re-execs a dozen supervisors queued a dozen such scans in front
/// of the controller's state-event append, which waits for the lock while
/// holding the controller's state-event ingress lock. That is the
/// `state_event_ingress_slow ... hold_ms=1046|1143|1443|1540` signature: the
/// SQLite busy handler's 328 ms + N*100 ms sleep schedule plus the append.
///
/// The plan is now a plain read (WAL readers never block writers), and the
/// write lock is held only to delete the rows already named. Each predicate this
/// serves is monotone — a row superseded now stays superseded, because newer
/// rows only add supersession and retention never removes a row's superseder —
/// so deleting a planned row after a concurrent append is still correct.
fn delete_state_events_planned_by_read(
    conn: &Connection,
    select_rowids: &str,
    params: impl rusqlite::Params + Clone,
) -> Result<usize> {
    let mut deleted = 0usize;
    loop {
        let rowids = {
            let mut statement = conn.prepare_cached(select_rowids)?;
            statement
                .query_map(params.clone(), |row| row.get::<_, i64>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        if rowids.is_empty() {
            return Ok(deleted);
        }
        let tx = crate::immediate_transaction_unchecked(conn)?;
        let mut removed_this_batch = 0usize;
        {
            let mut statement = tx.prepare_cached("DELETE FROM state_events WHERE rowid = ?1")?;
            for rowid in &rowids {
                removed_this_batch += statement.execute([rowid])?;
            }
        }
        tx.commit()?;
        deleted += removed_this_batch;
        if removed_this_batch == 0 {
            // Every planned row was already gone (a concurrent pruner won).
            // Re-planning would name the same rows only if the read is stale,
            // which a committed delete rules out; stop rather than spin.
            return Ok(deleted);
        }
    }
}

/// Retention cap for `document_authority_observed` rows in `state_events`
/// (`#authorityfactretention`).
///
/// This fact is pure high-frequency telemetry: it only ever updates
/// `DocumentProjection::latest_authority`, which is why the cycle-projection
/// reader and the hot replay index both already exclude it (see
/// `load_state_events_for_cycle_projection_from_db` and
/// `state_events_cycle_projection_document_hash_id`). Those exclusions bound the
/// hot READ paths but never bounded the TABLE, so the ledger still grows without
/// limit and inflates every whole-database operation — WAL growth, page-cache
/// pressure, backup/copy, `VACUUM`, and any scan not covered by a partial index.
///
/// Live repro 2026-07-18 (agent-loop): 170,215 of 176,268 `state_events` rows
/// (96.6%) were `document_authority_observed`, giving a 416MB table inside a
/// 477MB `state.db`, alongside multi-second closeout phases
/// (`git_commit:18031ms`, `session_check:12231ms`). Same failure class as
/// [`CRASH_RECOVERY_MARKER_MAX_ROWS`] (`#crashmarkerretention`).
///
/// Only the newest observation per document is ever read, so this cap is
/// generous by orders of magnitude and exists purely to stop unbounded growth.
const DOCUMENT_AUTHORITY_OBSERVED_MAX_ROWS: i64 = 5_000;

fn prune_document_authority_observations_to(conn: &Connection, max_rows: i64) -> Result<()> {
    if max_rows < 1 {
        return Ok(());
    }
    // Cutoff is the id of the `max_rows`-th newest observation; strictly-older
    // rows are dropped. `id` is the primary key, so both the cutoff lookup and
    // the batched delete are index-driven without adding another index.
    let cutoff: Option<i64> = conn
        .query_row(
            r#"
            SELECT id FROM state_events
            WHERE fact_type = 'document_authority_observed'
            ORDER BY id DESC LIMIT 1 OFFSET ?1
            "#,
            [max_rows - 1],
            |row| row.get(0),
        )
        .optional()
        .context("failed to resolve document_authority_observed retention cutoff")?;
    let Some(cutoff) = cutoff else {
        return Ok(());
    };
    // Bounded batches so a one-time cleanup of a legacy backlog cannot balloon a
    // single WAL frame or hold the write lock for the whole scan.
    loop {
        let deleted = conn
            .execute(
                r#"
                DELETE FROM state_events
                WHERE rowid IN (
                    SELECT rowid FROM state_events
                    WHERE fact_type = 'document_authority_observed'
                      AND id < ?1
                    LIMIT 50000
                )
                "#,
                [cutoff],
            )
            .context("failed to prune stale document_authority_observed events")?;
        if deleted == 0 {
            break;
        }
    }
    Ok(())
}

/// How many `crdt_recovery_projection_checkpointed` events to keep per document
/// (`#crdtcheckpointretention`).
///
/// This fact is a **superseding snapshot**, not an accumulating one:
/// `DocumentStateProjection::apply_fact` assigns `crdt_recovery_projection =
/// Some(..)` wholesale, so replaying only the newest checkpoint for a document
/// yields a byte-identical projection to replaying all of them. Every older
/// checkpoint is dead weight the ledger replays and pays for forever.
///
/// It is also the single largest consumer of the ledger. Live measurement
/// 2026-07-18 (agent-loop): 564 rows holding **405MB of the 512MB** total
/// `payload_json` — 79% of the database — at ~736KB per row, because each row
/// embeds a full base64 CRDT projection. One document alone held 4,494 events /
/// 251MB. That bloat is what made per-document ledger reads expensive even after
/// the read was correctly scoped by `document_hash` (`#ledgerdocscope`).
///
/// Same failure class and same remedy shape as
/// [`DOCUMENT_AUTHORITY_OBSERVED_MAX_ROWS`], but the cap must be **per document**
/// rather than global: a global row cap would evict a quiet document's only
/// recovery checkpoint as soon as a busy document produced enough newer ones.
///
/// Keeping more than one is deliberate headroom — the newest is what recovery
/// elects, and a spare bounds the blast radius if the newest is unreadable.
const CRDT_RECOVERY_CHECKPOINTS_KEPT_PER_DOCUMENT: i64 = 2;

/// How many `document_baseline_checkpointed` events to keep per document
/// (`#baselinefactretention`).
///
/// Like [`CRDT_RECOVERY_CHECKPOINTS_KEPT_PER_DOCUMENT`] this fact is a
/// **superseding snapshot**: `DocumentStateProjection::apply_fact` assigns
/// `merge_baseline = Some(..)` wholesale, so replaying only the newest
/// checkpoint per document is byte-identical to replaying all of them. Every
/// older row embeds a full document image the ledger then carries forever.
///
/// Live measurement 2026-07-18 (agent-loop): 816 rows holding **30MB** inside a
/// 200MB `state.db`, second only to `document_write_deferred` (see
/// [`prune_converged_document_write_intents`]). Same failure class and same
/// per-document cap shape as the CRDT checkpoints — a global row cap would evict
/// a quiet document's only baseline as soon as a busy document produced enough
/// newer ones.
const DOCUMENT_BASELINES_KEPT_PER_DOCUMENT: i64 = 2;

// A checkpoint or clear overwrites both fields the conditional advance reads.
// Skip bodies older than that replay anchor, even between retention passes.
const DOCUMENT_BASELINE_REPLAY_SQL: &str = r#"
    SELECT id, payload_json
    FROM state_events INDEXED BY state_events_document_hash_fact_type_id
    WHERE document_hash = ?1
      AND fact_type IN ('document_baseline_checkpointed', 'document_baseline_cleared',
                        'document_baseline_advanced_from_git')
      AND id >= coalesce((
          SELECT max(id) FROM state_events
          WHERE document_hash = ?1
            AND fact_type IN ('document_baseline_checkpointed', 'document_baseline_cleared')
      ), 0)
    ORDER BY id
"#;

struct ReplayedDocumentBaseline {
    projection: DocumentStateProjection,
    through_id: i64,
    elected_advance: Option<(i64, String, Option<String>)>,
}

fn replay_document_baseline(
    conn: &Connection,
    document_hash: &str,
) -> Result<ReplayedDocumentBaseline> {
    let mut projection = DocumentStateProjection::new(document_hash);
    let mut replay = conn.prepare_cached(DOCUMENT_BASELINE_REPLAY_SQL)?;
    let mut rows = replay.query([document_hash])?;
    let mut through_id = 0;
    let mut elected_advance = None;
    while let Some(row) = rows.next()? {
        through_id = row.get(0)?;
        let payload: String = row.get(1)?;
        let event: BackboneStateEvent = serde_json::from_str(&payload)
            .with_context(|| format!("parse document baseline event {through_id}"))?;
        if let StateFact::DocumentBaselineAdvancedFromGit {
            expected_generation,
            expected_content_hash,
            ..
        } = &event.fact
            && projection
                .document
                .merge_baseline_matches(*expected_generation, expected_content_hash.as_deref())
        {
            elected_advance = Some((through_id, event.event_id, event.causation_id));
        }
        projection.apply_fact(&event.fact);
    }
    Ok(ReplayedDocumentBaseline {
        projection,
        through_id,
        elected_advance,
    })
}

/// Replay the content-bearing baseline from its newest checkpoint or clear.
pub fn load_document_baseline_projection_from_db(
    conn: &Connection,
    document_hash: &str,
) -> Result<DocumentStateProjection> {
    Ok(replay_document_baseline(conn, document_hash)?.projection)
}

/// Fold conditional advances before pruning. The accepted receipt becomes a
/// full checkpoint at the same ledger position and generation. Any reader
/// that already saw the old prefix and any fresh reader then agree at the
/// compaction frontier, including on whether a later receipt can apply.
fn prune_document_baseline_events(conn: &Connection) -> Result<()> {
    let documents = {
        let mut statement = conn.prepare_cached(
            "SELECT DISTINCT document_hash FROM state_events
             WHERE fact_type = 'document_baseline_advanced_from_git'",
        )?;
        statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for document_hash in documents {
        let replay = replay_document_baseline(conn, &document_hash)?;
        let checkpoint = replay
            .elected_advance
            .map(|(id, event_id, causation_id)| {
                let baseline = replay
                    .projection
                    .document
                    .merge_baseline
                    .context("elected Git baseline advance has no content")?;
                let event = BackboneStateEvent {
                    event_id,
                    causation_id,
                    fact: StateFact::DocumentBaselineCheckpointed {
                        document_hash: document_hash.clone(),
                        generation: baseline.generation,
                        content_hash: baseline.content_hash,
                        content: baseline.content,
                    },
                };
                Ok::<_, anyhow::Error>((id, serde_json::to_string(&event)?))
            })
            .transpose()?;
        // Only rewrite/delete the observed prefix. An append after the read
        // sees the same projection at that boundary. A competing retention
        // pass can only install an equivalent or newer checkpoint. Retain a
        // rejected receipt if it is the document's replay high-water row.
        let tx = crate::immediate_transaction_unchecked(conn)?;
        if let Some((id, payload)) = checkpoint {
            tx.execute(
                "UPDATE state_events SET fact_type = 'document_baseline_checkpointed', payload_json = ?2
                 WHERE id = ?1 AND fact_type = 'document_baseline_advanced_from_git'",
                params![id, payload],
            )?;
        }
        tx.execute(
            "DELETE FROM state_events WHERE document_hash = ?1 AND id <= ?2
             AND fact_type = 'document_baseline_advanced_from_git'
             AND id < (SELECT max(id) FROM state_events WHERE document_hash = ?1)",
            params![document_hash, replay.through_id],
        )?;
        tx.commit()?;
    }
    prune_superseding_fact_to(
        conn,
        "document_baseline_checkpointed",
        DOCUMENT_BASELINES_KEPT_PER_DOCUMENT,
    )?;
    prune_superseding_fact_to(
        conn,
        "document_baseline_cleared",
        DOCUMENT_BASELINES_KEPT_PER_DOCUMENT,
    )
}

/// How many `response_captured` events to keep per document
/// (`#responsecaptureretention`).
///
/// Another **superseding snapshot**: the `StateFact::ResponseCaptured` arm of
/// `apply_fact` assigns `capture_id`, `response_sha256`, and
/// `captured_response` wholesale, so replaying only the newest captures per
/// document reproduces the same closeout projection. Nothing reads the rows as a
/// list — the ledger is folded, never enumerated by this fact type.
///
/// Each row embeds the response body, the full replayable intent body, AND the
/// editor-visible baseline content, so it is the heaviest remaining fact once
/// `#deferredintentretention` and `#baselinefactretention` are in force. Live
/// measurement 2026-07-18 (agent-loop), immediately after those two landed: 658
/// rows holding **14MB** — the largest single consumer of the shrunken ledger.
///
/// Three rather than two: the open cycle's capture plus two prior cycles of
/// headroom, because recovery may reconcile a partially materialized response
/// against the capture that preceded it.
const RESPONSE_CAPTURES_KEPT_PER_DOCUMENT: i64 = 3;

/// How many `turn_intent_checkpointed` events to keep per document
/// (`#turnintentretention`).
///
/// Superseding in the same way: the `apply_fact` arm assigns
/// `closeout.turn_intent_checkpoint = Some(..)` wholesale, and checkpoints are a
/// mid-turn progress projection — only the newest is ever elected. Sequence
/// numbers within a turn make this the highest-**row-count** fact after the
/// authority observations (1,441 rows / 3MB live on 2026-07-18).
const TURN_INTENT_CHECKPOINTS_KEPT_PER_DOCUMENT: i64 = 2;

/// How many undo checkpoint/clear snapshots to keep per document.
///
/// Both facts assign the undo projection wholesale. Keeping the newest rows of
/// each kind preserves their relative replay order, so the newest checkpoint
/// or clear still wins, while bounding the full-document images embedded in
/// `undo_checkpointed`. Live `haiven-dev` evidence on 2026-11-02 was 1,223
/// checkpoint rows holding 78 MB; one document alone retained 78 rows / 13 MB.
const UNDO_FACTS_KEPT_PER_DOCUMENT: i64 = 2;

/// Drop superseded realtime steering snapshots within one closeout cycle.
///
/// Steering is not superseding per document: a later cycle start clears the
/// prior cycle, and a stale observation for an old cycle is ignored. It *is*
/// superseding within `(document_hash, cycle_id)`, where the reducer replaces
/// `closeout.realtime_steering` wholesale. Retaining the last row for every
/// cycle therefore preserves replay ordering against preflight/commit/abandon
/// facts and the exact final projection, while removing repeated snapshots.
///
/// Live `haiven-dev` evidence on 2026-11-02 was 36,138 rows / 109 MB but only
/// 5,533 distinct document-cycle keys.
fn prune_superseded_realtime_steering_observations(conn: &Connection) -> Result<()> {
    // Rank the fact's rows once per batch instead of probing later rows for
    // every candidate. On the 36k-row live ledger the window plan took 17 ms;
    // the equivalent correlated JSON scan took 1.0 s for its first batch.
    delete_state_events_planned_by_read(
        conn,
        r#"
        SELECT rowid FROM (
          SELECT rowid,
                 row_number() OVER (
                   PARTITION BY document_hash,
                                json_extract(payload_json, '$.fact.cycle_id')
                   ORDER BY id DESC
                 ) AS replay_rank
          FROM state_events
          WHERE fact_type = 'realtime_steering_observed'
        )
        WHERE replay_rank > 1
        LIMIT 2000
        "#,
        [],
    )
    .context("failed to prune superseded realtime steering observations")?;
    Ok(())
}

/// Drop `visible_write_commit_candidate_observed` rows the projection can no
/// longer elect (`#visiblecandidateretention`).
///
/// This fact is superseding, but **not per document** — a keep-newest-N-per-
/// document cap would be wrong. `VisibleWriteProjection::observe_commit_candidate`
/// maintains a MAP keyed by `commit_candidate_hash`, so several distinct
/// candidates stay simultaneously live for one document and evicting by
/// recency would drop a candidate the write state machine can still elect.
///
/// Retention mirrors the map instead. Within one `(document_hash,
/// commit_candidate_hash)` key the projection keeps whichever row survives
/// `if current_revision > model_revision { return }` — that is, the highest
/// `model_revision`, and on a tie the last one replayed (highest `id`). Every
/// other row for that key is provably dead: replaying it cannot change the final
/// map, and nothing enumerates this fact as a list (the only readers are the
/// single `apply_fact` arm and writers).
///
/// `latest_model_revision` is a running max across all candidates, and the
/// document's global maximum is by construction the max of the per-key maxima we
/// keep, so it is preserved exactly too.
///
/// Live measurement 2026-07-18 (agent-loop): 164 rows holding **4MB**, the
/// largest remaining unbounded fact once `#responsecaptureretention` and
/// `#turnintentretention` were in force — each row embeds a full
/// `commit_candidate_content` image.
///
/// `#decisionlookupstartupcost`: the superseded-row predicate used to
/// `json_extract` both payloads inside a correlated `EXISTS`. There is no
/// `fact_type`-leading index, so that planned a full scan of `state_events`
/// and then parsed every sibling payload again per candidate. On the live
/// agent-loop ledger (533 candidates, ~45MB of payloads inside a 275MB
/// `state.db`, nothing left to delete) that read alone took about 9s, and
/// every process's first `open_state_db` runs it — including read-only
/// `decision answered` / `decision search`, before any ledger work. Extract
/// the hash and revision once into a materialized set, then apply the same
/// `>` / `IS` predicate there. The comparison stays SQLite's, so a missing
/// revision does not lose to a numeric one.
///
/// `#visiblecandidateretention`: the same pass also drops every candidate row a
/// later `visible_write_commit_candidate_retired` fact covers — same document,
/// same hash, a revision at or below the retired one, appended before the
/// retirement. That mirrors `VisibleWriteProjection::retire_commit_candidate`
/// exactly: the fold inserts the row and the retirement removes it, so
/// dropping it leaves the final map unchanged. The retirement row itself is
/// kept (it is hash-only, a few hundred bytes), and the newest candidate is
/// never retired, so `latest_model_revision` keeps its maximum. One
/// materialized scan serves both rules, so retirement adds no second pass over
/// the table. Live `haiven-dev` evidence 2026-11-23: one document (`sdk-dev`)
/// held 282 candidate images / 112MB that the per-hash rule alone could not
/// drop, because every one had a distinct hash.
const VISIBLE_CANDIDATE_PRUNE_SQL: &str = r#"
    WITH keyed AS MATERIALIZED (
        SELECT rowid, id, document_hash,
               fact_type = 'visible_write_commit_candidate_retired' AS retired,
               json_extract(payload_json, '$.fact.commit_candidate_hash') AS hash,
               json_extract(payload_json, '$.fact.model_revision') AS rev
        FROM state_events
        WHERE fact_type IN (
            'visible_write_commit_candidate_observed',
            'visible_write_commit_candidate_retired'
        )
    )
    SELECT e.rowid FROM keyed e
    WHERE NOT e.retired
      AND EXISTS (
        SELECT 1 FROM keyed n
        WHERE n.document_hash = e.document_hash
          AND n.hash IS e.hash
          AND (
            (NOT n.retired AND (n.rev > e.rev OR (n.rev IS e.rev AND n.id > e.id)))
            OR (n.retired AND n.id > e.id AND n.rev >= e.rev)
          )
    )
    LIMIT 2000
"#;

fn prune_superseded_visible_write_commit_candidates(conn: &Connection) -> Result<()> {
    // Bounded batches planned by a read (`#sdkingressstall`), so neither a
    // legacy backlog nor the scan itself holds the write lock.
    delete_state_events_planned_by_read(conn, VISIBLE_CANDIDATE_PRUNE_SQL, [])
        .context("failed to prune superseded visible write commit candidates")?;
    Ok(())
}

/// The one `document_write_deferred` reason that lands in an INDEPENDENT durable
/// lineage (`DocumentStateProjection::pending_external_disk`) instead of the
/// agent-owned `pending_write_journal`. Retention must never mix the two.
const EXTERNAL_DISK_DEFERRAL_REASON: &str = "pending_user_decision_external_disk_vs_editor";

/// Drop `document_write_deferred` events the projection has already drained
/// (`#deferredintentretention`).
///
/// This is the single largest consumer of the ledger. Live measurement
/// 2026-07-18 (agent-loop): 1,091 rows holding **96MB of the 166MB** total
/// `payload_json` at ~90KB per row, because each row embeds both the expected
/// and the target document image.
///
/// Unlike the baseline and CRDT checkpoints this fact is **not** purely
/// superseding, so a "keep N newest per document" cap would be WRONG: the
/// agent-owned lineage ACCUMULATES into `pending_write_journal`, and an intent
/// stays live until its ACK arrives. Retention therefore mirrors the projection
/// exactly instead of approximating it:
///
/// - `StateFact::DocumentWriteConverged` resolves the journal entry matching
///   `(intent_id, target_hash)` and calls `drain(..=index)` — settling that
///   intent AND every older agent intent, because each newer deferred target is
///   composed from the older retained ones. So every `document_write_deferred`
///   row at or below the newest converged intent's row is provably dead.
/// - Rows above it are unconverged retained intents that recovery still replays;
///   they are never touched, however many accumulate.
/// - [`EXTERNAL_DISK_DEFERRAL_REASON`] rows are an independent lineage
///   (`pending_external_disk`, which must "never replace or clear" the other)
///   and are excluded from the drain window on both sides.
fn prune_converged_document_write_intents(conn: &Connection) -> Result<()> {
    // Bounded batches planned by a read (`#sdkingressstall`), so neither a
    // legacy backlog nor the scan itself holds the write lock.
    delete_state_events_planned_by_read(
        conn,
        r#"
                    SELECT d.rowid FROM state_events d
                    WHERE d.fact_type = 'document_write_deferred'
                      AND json_extract(d.payload_json, '$.fact.reason') IS NOT ?1
                      AND d.id <= (
                        SELECT MAX(settled.id) FROM state_events settled
                        WHERE settled.fact_type = 'document_write_deferred'
                          AND settled.document_hash = d.document_hash
                          AND json_extract(settled.payload_json, '$.fact.reason') IS NOT ?1
                          AND EXISTS (
                            SELECT 1 FROM state_events c
                            WHERE c.fact_type = 'document_write_converged'
                              AND c.document_hash = settled.document_hash
                              AND c.id > settled.id
                              AND json_extract(c.payload_json, '$.fact.intent_id')
                                  IS json_extract(settled.payload_json, '$.fact.intent_id')
                              AND json_extract(c.payload_json, '$.fact.target_hash')
                                  IS json_extract(settled.payload_json, '$.fact.target_hash')
                          )
                      )
                    LIMIT 2000
        "#,
        [EXTERNAL_DISK_DEFERRAL_REASON],
    )
    .context("failed to prune converged document write intents")?;
    Ok(())
}

/// Fraction of the state-db file that must be reclaimable before
/// [`reclaim_state_db_free_space`] rewrites it (`#statedbvacuum`).
///
/// `VACUUM` rewrites the entire database and takes an exclusive lock, so it is a
/// maintenance operation only — never the hot path. The threshold keeps it from
/// running on a database that is merely a little fragmented.
const STATE_DB_VACUUM_FREE_FRACTION: f64 = 0.25;

/// Read-only allocation and ledger counts for explicit maintenance reporting.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateDbUsage {
    pub allocated_bytes: u64,
    pub free_bytes: u64,
    pub state_events: u64,
    pub recovery_markers: u64,
}

/// Read-only maintenance preview. Do not use open_state_db here: opening through
/// the normal initializer performs retention and would make a dry run mutate.
pub fn inspect_state_db_usage(project_root: &Path) -> Result<StateDbUsage> {
    let path = state_db_path(project_root);
    if !path.exists() {
        return Ok(StateDbUsage::default());
    }
    let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.busy_timeout(STATE_DB_BUSY_TIMEOUT)?;
    // Read-only connection: a deferred snapshot transaction is correct here.
    #[allow(clippy::disallowed_methods)]
    let transaction = conn.unchecked_transaction()?;
    let count = |sql: &str| -> Result<u64> {
        sqlite_u64(
            transaction.query_row(sql, [], |row| row.get::<_, i64>(0))?,
            "database usage",
        )
    };
    let page_size = count("PRAGMA page_size")?;
    let pages = count("PRAGMA page_count")?;
    let free = count("PRAGMA freelist_count")?;
    Ok(StateDbUsage {
        allocated_bytes: pages * page_size,
        free_bytes: free * page_size,
        state_events: count("SELECT COUNT(*) FROM state_events")?,
        recovery_markers: count("SELECT COUNT(*) FROM crash_recovery_markers")?,
    })
}

/// Reclaim free pages in the project state db, returning the bytes released.
///
/// `#statedbvacuum`: retention pruning (`#authorityfactretention`,
/// `#crdtcheckpointretention`) frees SQLite *pages*, but SQLite never returns
/// them to the filesystem without a `VACUUM`. Live measurement 2026-07-18 after
/// checkpoint GC: payload dropped 512MB -> 119MB while the file stayed at 521MB,
/// so ~400MB remained allocated. That inflates every whole-file operation —
/// backup, copy, page-cache pressure — even though query cost is already fixed.
///
/// Deliberately NOT called from `open_state_db`: a full-file rewrite under an
/// exclusive lock must be an explicit maintenance step (`agent-doc gc`), not
/// something a routine RPC can trigger. Returns `Ok(0)` when the database is not
/// fragmented enough to be worth rewriting.
pub fn reclaim_state_db_free_space(project_root: &Path) -> Result<u64> {
    let path = state_db_path(project_root);
    if !path.exists() {
        return Ok(0);
    }
    let conn = open_state_db(project_root)?;
    // An explicit cleanup always prunes. The open's own retention is gated by
    // the cross-process stamp (`#q-8383c546c6ca`), so an open within the
    // interval skipped it and `gc --database-only` pruned nothing.
    if run_state_event_retention_passes(&conn) {
        let now_ms = retention_wall_clock_ms();
        let _ = upsert_project_runtime_state_in_db(
            &conn,
            STATE_EVENT_RETENTION_STAMP_KEY,
            &now_ms.to_string(),
            now_ms,
        );
    }

    let page_count: i64 = conn
        .query_row("PRAGMA page_count", [], |row| row.get(0))
        .context("failed to read state db page_count")?;
    let free_count: i64 = conn
        .query_row("PRAGMA freelist_count", [], |row| row.get(0))
        .context("failed to read state db freelist_count")?;

    if page_count <= 0 || free_count <= 0 {
        return Ok(0);
    }
    let free_fraction = free_count as f64 / page_count as f64;
    if free_fraction < STATE_DB_VACUUM_FREE_FRACTION {
        return Ok(0);
    }

    let before = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    conn.execute_batch("VACUUM")
        .context("failed to vacuum state db")?;
    let after = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(before);
    // Saturating: a concurrent write can grow the file between the two stats,
    // and reporting a negative reclaim would be worse than reporting none.
    Ok(before.saturating_sub(after))
}

/// Once-only **data** migrations, and the release each shipped in
/// (`#migrationfloor`).
///
/// Schema shape is declarative and converges on every open — see
/// [`CANONICAL_ADDED_COLUMNS`]. Nothing in that path accumulates. This ledger is
/// the deliberately small exception: work a schema declaration *cannot* express,
/// because it deletes or computes ROWS rather than describing a table. A schema
/// differ, declarative or otherwise, could not generate either entry below.
///
/// **These are not permanent, and should not be treated as such.** Each has a
/// support floor: once no supported release predates the version listed here, an
/// upgrading database is guaranteed to have already applied it, so the record
/// AND its code should be deleted. Pruning an applied migration is the intended
/// end of its life, not a special event — that is what keeps this list from
/// growing for the life of the project. Leaving a migration in place "just in
/// case" is how a two-entry ledger becomes a two-hundred-entry one.
///
/// | migration | shipped in | removable once the supported floor is |
/// |---|---|---|
/// | `retire_pending_response_fact_variants_v1` | 0.34.175 | > 0.34.175 |
///
/// Still in force: the project supports upgrading from releases older than
/// 0.34.175, so that floor has not been crossed yet.
///
/// **`backfill_state_event_document_version_v1` was already retired**, and the
/// reason generalizes. It ran once, recorded itself, and was therefore unable to
/// repair rows that arrived *afterwards* — a concurrently running older binary
/// kept appending events with the column at its `DEFAULT 0` (55 such rows,
/// observed live at ids 205755–205913, newer than the migration record itself).
/// A watermark would have read every one of them as version 0 and deleted them.
/// [`converge_state_event_document_versions`] replaced it with an idempotent
/// convergence pass that repairs stragglers on any open, so there is nothing to
/// record and nothing to accumulate. Prefer convergence to a one-shot migration
/// whenever the invariant can be re-established from the data itself.
const RETIRE_PENDING_RESPONSE_FACTS_MIGRATION: &str = "retire_pending_response_fact_variants_v1";

/// Ledger id of the retired one-shot document-version backfill. Retained only so
/// [`converge_state_event_document_versions`] can delete the stale record from
/// databases that ran it.
const RETIRED_BACKFILL_DOCUMENT_VERSION_MIGRATION: &str =
    "backfill_state_event_document_version_v1";

/// Give `state_events` a first-class monotonic per-document version
/// (`#retentionversion`).
///
/// Retention needs to answer "is this row below the point everyone has moved
/// past?". Today it reconstructs that ordering from three incompatible
/// encodings, none of which is a real version column:
///
/// - `id`, a per-database `AUTOINCREMENT`. It orders correctly *within one
///   database* but is meaningless across peers, so no editor replica and
///   controller can ever agree on "seen through N" using it.
/// - a version smeared into `event_id` strings, in at least three ad-hoc
///   formats: `turn-intent-checkpoint:<doc>:<cycle>:561:<hash>` (a sequence),
///   `document-authority-<doc>-1784424488871912-<source>` (microseconds), and
///   `crdt-recovery:<doc>:17:<hash>` (a generation).
/// - fields inside `payload_json` (`model_revision`, `intent_id` +
///   `target_hash`), reached via `json_extract` in the retention SQL.
///
/// This column is the substrate the per-peer ack watermark needs: a value type
/// a peer can report back as "I have seen this document through version N".
/// Assigning it is phase 1 and deliberately lands on its own — flipping the
/// fact-specific retention rules over to a single generic delete-below-watermark
/// is the follow-up, and it depends on an ack table that does not exist yet.
///
/// Existing rows are backfilled in `id` order per document, which is exactly the
/// order the projection already replays them in, so the backfill cannot
/// reorder history.
///
/// Two invariants, and the difference between them matters to anything built on
/// this column:
///
/// **Guaranteed — a row's version is assigned once and never decreases.**
/// Convergence only ever touches rows still at the `DEFAULT 0` and numbers them
/// *above* their document's current high-water mark. No row can be moved below a
/// version a peer has already acked, so a watermark can never retroactively
/// swallow a row it has not seen. This is the property the whole column exists
/// for.
///
/// **NOT guaranteed — version order does not always match `id` order.** Two
/// things break the correspondence, both deliberately:
///
/// - The sequence is **not gapless**. Retention deletes superseded rows, leaving
///   holes (live ledger: one document at 5,397 rows with a high-water mark of
///   5,408). A watermark only asks "at or below version N", so holes are
///   irrelevant. Do not close them by renumbering — that would violate the
///   guaranteed invariant above.
/// - Repaired stragglers sort **after** rows with higher `id`s. A straggler is
///   numbered above the high-water mark rather than at its `id` position,
///   because the alternative is assigning it a version below one already
///   handed out. Measured on the live ledger: 2 such boundary inversions after
///   repairing 55 stragglers.
///
/// Replay ordering is `id`, not `document_version`, so nothing depends on the
/// correspondence. Do not introduce a dependency on it.
fn converge_state_event_document_versions(conn: &Connection) -> Result<()> {
    // Cheap guard: a seek on the sparse document_version=0 index. The repair
    // below is a full per-document ranking, so it must not run on the per-RPC
    // open path unless there is actually something to repair.
    let needs_repair: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM state_events WHERE document_version = 0)",
            [],
            |row| row.get(0),
        )
        .context("probe for unversioned state events")?;
    if !needs_repair {
        return Ok(());
    }
    let tx = crate::immediate_transaction_unchecked(conn)
        .context("begin document-version convergence")?;
    // `base` is computed before the UPDATE applies, so the high-water mark per
    // document cannot shift underneath the ranking. Unversioned rows are then
    // numbered in `id` order — the projection's replay order — starting above
    // whatever that document has already issued.
    tx.execute(
        r#"
        WITH base AS (
            SELECT document_hash, MAX(document_version) AS high_water
            FROM state_events GROUP BY document_hash
        ),
        ranked AS (
            SELECT e.id AS id,
                   base.high_water + ROW_NUMBER() OVER (
                       PARTITION BY e.document_hash ORDER BY e.id
                   ) AS assigned
            FROM state_events e
            JOIN base ON base.document_hash = e.document_hash
            WHERE e.document_version = 0
        )
        UPDATE state_events
        SET document_version = (SELECT assigned FROM ranked WHERE ranked.id = state_events.id)
        WHERE id IN (SELECT id FROM ranked)
        "#,
        [],
    )
    .context("converge state_events.document_version")?;
    // The one-shot migration this convergence replaced left a record behind in
    // databases that ran it. Drop it so the ledger keeps only migrations that
    // still exist (`#migrationfloor`).
    tx.execute(
        "DELETE FROM state_schema_migrations WHERE migration_id = ?1",
        [RETIRED_BACKFILL_DOCUMENT_VERSION_MIGRATION],
    )?;
    tx.commit().context("commit document-version convergence")?;
    Ok(())
}

/// Remove event variants that no longer exist in the strict state-backbone ABI.
///
/// Older releases dual-wrote `pending_response_*` facts beside the canonical
/// `response_captured` lifecycle facts. The duplicate variants were removed in
/// 0.34.175, so retaining those rows makes strict projection fail before the
/// controller can create its socket. This schema transaction retires the
/// redundant rows once; it does not deserialize, translate, or preserve a
/// compatibility runtime path.
fn retire_removed_state_event_variants(conn: &Connection) -> Result<()> {
    let migration_applied = |conn: &Connection| -> Result<bool> {
        Ok(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM state_schema_migrations WHERE migration_id = ?1)",
            [RETIRE_PENDING_RESPONSE_FACTS_MIGRATION],
            |row| row.get::<_, bool>(0),
        )?)
    };
    // Every `open_state_db` runs this check, so the applied case stays a plain
    // read and never takes the write lock.
    if migration_applied(conn)? {
        return Ok(());
    }
    // `#sqlitebusyupgrade`: re-check and retire under a write lock taken up
    // front; a deferred check-then-delete fails its upgrade with an immediate
    // SQLITE_BUSY whenever another opener holds state.db.
    let tx = crate::immediate_transaction_unchecked(conn)
        .context("begin retired state-event migration")?;
    if !migration_applied(&tx)? {
        let applied_at = sqlite_i64(timestamp_secs(), "state migration applied_at")?;
        tx.execute(
            "DELETE FROM state_events
             WHERE fact_type IN ('pending_response_captured', 'pending_response_cleared')",
            [],
        )?;
        tx.execute(
            "INSERT INTO state_schema_migrations (migration_id, applied_at) VALUES (?1, ?2)",
            params![RETIRE_PENDING_RESPONSE_FACTS_MIGRATION, applied_at],
        )?;
    }
    tx.commit()
        .context("commit retired state-event migration")?;
    Ok(())
}

/// Durable, project-scoped coordination lease stored in `state.db`.
///
/// These leases coordinate processes; they are not document content and must
/// never be projected through a live-buffer filesystem sidecar.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CoordinationLeaseRecord {
    pub scope_kind: String,
    pub scope_id: String,
    pub holder: String,
    pub holder_pid: Option<u32>,
    pub heartbeat_secs: u64,
}

pub fn upsert_coordination_lease_in_db(
    conn: &Connection,
    lease: &CoordinationLeaseRecord,
) -> Result<()> {
    count_state_db_io(|counters| counters.lease_writes += 1);
    conn.execute(
        "INSERT INTO coordination_leases \
         (scope_kind, scope_id, holder, holder_pid, heartbeat_secs) \
         VALUES (?1, ?2, ?3, ?4, ?5) \
         ON CONFLICT(scope_kind, scope_id) DO UPDATE SET \
           holder = excluded.holder, \
           holder_pid = excluded.holder_pid, \
           heartbeat_secs = excluded.heartbeat_secs",
        params![
            lease.scope_kind,
            lease.scope_id,
            lease.holder,
            lease.holder_pid.map(i64::from),
            lease.heartbeat_secs as i64,
        ],
    )?;
    Ok(())
}

/// Atomically claim a durable coordination lease when it is absent or expired.
///
/// The conditional conflict update is one SQLite statement so competing or
/// restarted controllers cannot both observe an expired timestamp and dispatch.
pub fn claim_coordination_lease_if_expired_in_db(
    conn: &Connection,
    lease: &CoordinationLeaseRecord,
    eligible_at_or_before_secs: u64,
) -> Result<bool> {
    count_state_db_io(|counters| counters.lease_writes += 1);
    Ok(conn.execute(
        "INSERT INTO coordination_leases \
         (scope_kind, scope_id, holder, holder_pid, heartbeat_secs) \
         VALUES (?1, ?2, ?3, ?4, ?5) \
         ON CONFLICT(scope_kind, scope_id) DO UPDATE SET \
           holder = excluded.holder, \
           holder_pid = excluded.holder_pid, \
           heartbeat_secs = excluded.heartbeat_secs \
         WHERE coordination_leases.heartbeat_secs <= ?6",
        params![
            lease.scope_kind,
            lease.scope_id,
            lease.holder,
            lease.holder_pid.map(i64::from),
            lease.heartbeat_secs as i64,
            eligible_at_or_before_secs as i64,
        ],
    )? > 0)
}

/// Refresh a coordination lease only while `holder` still owns it, and move
/// the live-process identity to `holder_pid` when a reserved worker starts.
///
/// A superseded worker must never revive itself over a newer reservation.  The
/// compare-and-update stays in one SQLite statement so heartbeat races cannot
/// replace the active owner.
pub fn refresh_coordination_lease_if_holder_in_db(
    conn: &Connection,
    scope_kind: &str,
    scope_id: &str,
    holder: &str,
    holder_pid: u32,
    heartbeat_secs: u64,
) -> Result<bool> {
    count_state_db_io(|counters| counters.lease_writes += 1);
    Ok(conn.execute(
        "UPDATE coordination_leases \
         SET holder_pid = ?4, heartbeat_secs = ?5 \
         WHERE scope_kind = ?1 AND scope_id = ?2 AND holder = ?3",
        params![
            scope_kind,
            scope_id,
            holder,
            i64::from(holder_pid),
            heartbeat_secs as i64,
        ],
    )? > 0)
}

pub fn load_coordination_lease_from_db(
    conn: &Connection,
    scope_kind: &str,
    scope_id: &str,
) -> Result<Option<CoordinationLeaseRecord>> {
    conn.query_row(
        "SELECT scope_kind, scope_id, holder, holder_pid, heartbeat_secs \
         FROM coordination_leases WHERE scope_kind = ?1 AND scope_id = ?2",
        params![scope_kind, scope_id],
        |row| {
            let holder_pid: Option<i64> = row.get(3)?;
            let heartbeat_secs: i64 = row.get(4)?;
            Ok(CoordinationLeaseRecord {
                scope_kind: row.get(0)?,
                scope_id: row.get(1)?,
                holder: row.get(2)?,
                holder_pid: holder_pid.and_then(|pid| u32::try_from(pid).ok()),
                heartbeat_secs: u64::try_from(heartbeat_secs).unwrap_or_default(),
            })
        },
    )
    .optional()
    .context("load coordination lease")
}

pub fn load_coordination_leases_for_scope_kind_from_db(
    conn: &Connection,
    scope_kind: &str,
) -> Result<Vec<CoordinationLeaseRecord>> {
    let mut statement = conn
        .prepare(
            "SELECT scope_kind, scope_id, holder, holder_pid, heartbeat_secs \
             FROM coordination_leases WHERE scope_kind = ?1",
        )
        .context("prepare coordination lease scope query")?;
    let rows = statement
        .query_map(params![scope_kind], |row| {
            let holder_pid: Option<i64> = row.get(3)?;
            let heartbeat_secs: i64 = row.get(4)?;
            Ok(CoordinationLeaseRecord {
                scope_kind: row.get(0)?,
                scope_id: row.get(1)?,
                holder: row.get(2)?,
                holder_pid: holder_pid.and_then(|pid| u32::try_from(pid).ok()),
                heartbeat_secs: u64::try_from(heartbeat_secs).unwrap_or_default(),
            })
        })
        .context("query coordination leases by scope kind")?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .context("collect coordination leases by scope kind")
}

pub fn clear_coordination_lease_in_db(
    conn: &Connection,
    scope_kind: &str,
    scope_id: &str,
) -> Result<bool> {
    count_state_db_io(|counters| counters.lease_writes += 1);
    Ok(conn.execute(
        "DELETE FROM coordination_leases WHERE scope_kind = ?1 AND scope_id = ?2",
        params![scope_kind, scope_id],
    )? > 0)
}

/// Delete every lease of `scope_kind` whose heartbeat is at or before
/// `cutoff_secs`, in one bounded statement (no enclosing transaction). Keyed to
/// age only, never to the holder, so a lease whose holder vanished before it
/// could clear its own row is still reclaimed (GH #135).
pub fn clear_coordination_leases_heartbeat_at_or_before_in_db(
    conn: &Connection,
    scope_kind: &str,
    cutoff_secs: u64,
) -> Result<usize> {
    count_state_db_io(|counters| counters.lease_writes += 1);
    let cutoff = i64::try_from(cutoff_secs).unwrap_or(i64::MAX);
    conn.execute(
        "DELETE FROM coordination_leases WHERE scope_kind = ?1 AND heartbeat_secs <= ?2",
        params![scope_kind, cutoff],
    )
    .context("delete expired coordination leases")
}

/// Delete one lease only while its heartbeat is still at or before
/// `cutoff_secs`. One bounded statement: a holder that refreshed the lease after
/// the caller observed it keeps its newer row (`#staleharnessturnlive`).
pub fn clear_coordination_lease_if_heartbeat_at_or_before_in_db(
    conn: &Connection,
    scope_kind: &str,
    scope_id: &str,
    cutoff_secs: u64,
) -> Result<bool> {
    count_state_db_io(|counters| counters.lease_writes += 1);
    let cutoff = i64::try_from(cutoff_secs).unwrap_or(i64::MAX);
    Ok(conn.execute(
        "DELETE FROM coordination_leases \
         WHERE scope_kind = ?1 AND scope_id = ?2 AND heartbeat_secs <= ?3",
        params![scope_kind, scope_id, cutoff],
    )? > 0)
}

pub fn clear_coordination_lease_if_holder_in_db(
    conn: &Connection,
    scope_kind: &str,
    scope_id: &str,
    holder: &str,
) -> Result<bool> {
    count_state_db_io(|counters| counters.lease_writes += 1);
    Ok(conn.execute(
        "DELETE FROM coordination_leases \
         WHERE scope_kind = ?1 AND scope_id = ?2 AND holder = ?3",
        params![scope_kind, scope_id, holder],
    )? > 0)
}

/// Publish `lease` unless `keep_existing` accepts the row it would replace,
/// in one `BEGIN IMMEDIATE` transaction on `conn` (`#admissionleasechurn`).
///
/// Returns the kept row, or `None` when `lease` was published. Read, decide,
/// and replace share one write lock, so no other writer can publish between
/// the observation and the upsert; and the caller pays one round trip and at
/// most one commit, where a separate read, clear, and publish paid three
/// connections and up to two commits.
pub fn publish_coordination_lease_unless_in_db(
    conn: &Connection,
    lease: &CoordinationLeaseRecord,
    keep_existing: impl FnOnce(&CoordinationLeaseRecord) -> bool,
) -> Result<Option<CoordinationLeaseRecord>> {
    let tx =
        crate::immediate_transaction_unchecked(conn).context("begin coordination lease publish")?;
    if let Some(existing) =
        load_coordination_lease_from_db(&tx, &lease.scope_kind, &lease.scope_id)?
        && keep_existing(&existing)
    {
        tx.rollback().context("release kept coordination lease")?;
        return Ok(Some(existing));
    }
    upsert_coordination_lease_in_db(&tx, lease)?;
    tx.commit().context("commit coordination lease publish")?;
    Ok(None)
}

/// Durable health of the PID-scoped editor transport for one document.
/// This is control-plane state, not a live-document replica or fallback route.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorTransportHealthRecord {
    pub document_hash: String,
    pub session_id: String,
    pub consecutive_timeouts: u64,
    pub degraded: bool,
    pub recycle_attempted: bool,
    pub last_delivery_id: Option<String>,
    pub last_transport: String,
    pub updated_at_secs: u64,
    /// GH #131: how many of the trailing consecutive failures were explicit
    /// receipt REJECTIONS (the endpoint answered NO), as opposed to timeouts.
    /// Reset by any non-rejection failure and cleared with the whole record on
    /// a proven delivery. Non-zero means the editor endpoint that would have to
    /// converge a retained write is refusing it, so it cannot be its holder.
    pub consecutive_rejections: u64,
}

pub fn upsert_editor_transport_health_in_db(
    conn: &Connection,
    health: &EditorTransportHealthRecord,
) -> Result<()> {
    conn.execute(
        "INSERT INTO editor_transport_health \
         (document_hash, session_id, consecutive_timeouts, degraded, recycle_attempted, \
          last_delivery_id, last_transport, updated_at_secs, consecutive_rejections) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9) \
         ON CONFLICT(document_hash) DO UPDATE SET \
          session_id = excluded.session_id, \
          consecutive_timeouts = excluded.consecutive_timeouts, \
          degraded = excluded.degraded, \
          recycle_attempted = CASE \
            WHEN editor_transport_health.session_id = excluded.session_id \
            THEN MAX(editor_transport_health.recycle_attempted, excluded.recycle_attempted) \
            ELSE excluded.recycle_attempted \
          END, \
          last_delivery_id = excluded.last_delivery_id, \
          last_transport = excluded.last_transport, \
          updated_at_secs = excluded.updated_at_secs, \
          consecutive_rejections = excluded.consecutive_rejections",
        params![
            health.document_hash,
            health.session_id,
            health.consecutive_timeouts as i64,
            i64::from(health.degraded),
            i64::from(health.recycle_attempted),
            health.last_delivery_id,
            health.last_transport,
            health.updated_at_secs as i64,
            health.consecutive_rejections as i64,
        ],
    )?;
    Ok(())
}

pub fn load_editor_transport_health_from_db(
    conn: &Connection,
    document_hash: &str,
) -> Result<Option<EditorTransportHealthRecord>> {
    conn.query_row(
        "SELECT document_hash, session_id, consecutive_timeouts, degraded, recycle_attempted, \
                last_delivery_id, last_transport, updated_at_secs, consecutive_rejections \
         FROM editor_transport_health WHERE document_hash = ?1",
        params![document_hash],
        |row| {
            let timeouts: i64 = row.get(2)?;
            let degraded: i64 = row.get(3)?;
            let recycle_attempted: i64 = row.get(4)?;
            let updated_at_secs: i64 = row.get(7)?;
            let consecutive_rejections: i64 = row.get(8)?;
            Ok(EditorTransportHealthRecord {
                document_hash: row.get(0)?,
                session_id: row.get(1)?,
                consecutive_timeouts: u64::try_from(timeouts).unwrap_or_default(),
                degraded: degraded != 0,
                recycle_attempted: recycle_attempted != 0,
                last_delivery_id: row.get(5)?,
                last_transport: row.get(6)?,
                updated_at_secs: u64::try_from(updated_at_secs).unwrap_or_default(),
                consecutive_rejections: u64::try_from(consecutive_rejections).unwrap_or_default(),
            })
        },
    )
    .optional()
    .context("load editor transport health")
}

pub fn clear_editor_transport_health_in_db(conn: &Connection, document_hash: &str) -> Result<bool> {
    Ok(conn.execute(
        "DELETE FROM editor_transport_health WHERE document_hash = ?1",
        params![document_hash],
    )? > 0)
}

/// Legacy editor-op capture row retained only as one-way migration input.
///
/// New writes belong to typed `state_events` facts. These accessors remain
/// while older installations may still have an `editor_op_captures` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorOpCaptureRecord {
    pub document_hash: String,
    pub canonical_path: String,
    pub base_hash: String,
    pub ops_json: String,
    pub updated_at_ms: u64,
}

pub fn upsert_editor_op_capture_in_db(
    conn: &Connection,
    capture: &EditorOpCaptureRecord,
) -> Result<()> {
    conn.execute(
        "INSERT INTO editor_op_captures \
         (document_hash, canonical_path, base_hash, ops_json, updated_at_ms) \
         VALUES (?1, ?2, ?3, ?4, ?5) \
         ON CONFLICT(document_hash) DO UPDATE SET \
           canonical_path = excluded.canonical_path, \
           base_hash = excluded.base_hash, \
           ops_json = excluded.ops_json, \
           updated_at_ms = excluded.updated_at_ms",
        params![
            capture.document_hash,
            capture.canonical_path,
            capture.base_hash,
            capture.ops_json,
            capture.updated_at_ms as i64,
        ],
    )?;
    Ok(())
}

pub fn load_editor_op_capture_from_db(
    conn: &Connection,
    document_hash: &str,
) -> Result<Option<EditorOpCaptureRecord>> {
    conn.query_row(
        "SELECT document_hash, canonical_path, base_hash, ops_json, updated_at_ms \
         FROM editor_op_captures WHERE document_hash = ?1",
        params![document_hash],
        |row| {
            let updated_at_ms: i64 = row.get(4)?;
            Ok(EditorOpCaptureRecord {
                document_hash: row.get(0)?,
                canonical_path: row.get(1)?,
                base_hash: row.get(2)?,
                ops_json: row.get(3)?,
                updated_at_ms: u64::try_from(updated_at_ms).unwrap_or_default(),
            })
        },
    )
    .optional()
    .context("load editor op capture")
}

pub fn clear_editor_op_capture_in_db(conn: &Connection, document_hash: &str) -> Result<bool> {
    Ok(conn.execute(
        "DELETE FROM editor_op_captures WHERE document_hash = ?1",
        params![document_hash],
    )? > 0)
}

pub fn gc_editor_op_captures_in_db(conn: &Connection, cutoff_ms: u64) -> Result<usize> {
    Ok(conn.execute(
        "DELETE FROM editor_op_captures WHERE updated_at_ms = 0 OR updated_at_ms < ?1",
        params![cutoff_ms as i64],
    )?)
}

pub fn upsert_project_runtime_state_in_db(
    conn: &Connection,
    state_key: &str,
    payload: &str,
    updated_at_ms: u64,
) -> Result<()> {
    conn.execute(
        "INSERT INTO project_runtime_state (state_key, payload, updated_at_ms) \
         VALUES (?1, ?2, ?3) \
         ON CONFLICT(state_key) DO UPDATE SET \
           payload = excluded.payload, updated_at_ms = excluded.updated_at_ms",
        params![state_key, payload, updated_at_ms as i64],
    )?;
    Ok(())
}

/// Publish a latest-wins runtime request and return its durable generation.
/// Identical payloads coalesce without advancing the generation; a changed
/// payload advances it atomically in the same statement.
pub fn upsert_latest_project_runtime_request_in_db(
    conn: &Connection,
    state_key: &str,
    payload: &str,
) -> Result<u64> {
    let generation: i64 = conn.query_row(
        "INSERT INTO project_runtime_state (state_key, payload, updated_at_ms) \
         VALUES (?1, ?2, 1) \
         ON CONFLICT(state_key) DO UPDATE SET \
           payload = excluded.payload, \
           updated_at_ms = CASE \
             WHEN project_runtime_state.payload = excluded.payload \
             THEN project_runtime_state.updated_at_ms \
             ELSE project_runtime_state.updated_at_ms + 1 \
           END \
         RETURNING updated_at_ms",
        params![state_key, payload],
        |row| row.get(0),
    )?;
    u64::try_from(generation).context("project runtime request generation became negative")
}

pub fn load_project_runtime_state_with_generation_from_db(
    conn: &Connection,
    state_key: &str,
) -> Result<Option<(String, u64)>> {
    conn.query_row(
        "SELECT payload, updated_at_ms FROM project_runtime_state WHERE state_key = ?1",
        params![state_key],
        |row| {
            let generation: i64 = row.get(1)?;
            Ok((row.get(0)?, u64::try_from(generation).unwrap_or_default()))
        },
    )
    .optional()
    .context("load generated project runtime state")
}

/// Atomically consume one exact runtime request and its matching coordination
/// owner inside the caller's open transaction, so the caller can record the
/// outcome (the durable queue-maintenance claim's receipt) atomically with it.
/// A non-matching request mutates nothing. The caller holds the corresponding
/// OS apply lock throughout.
pub fn consume_runtime_request_and_coordination_lease_in_transaction(
    transaction: &Transaction<'_>,
    state_key: &str,
    payload: &str,
    generation: u64,
    scope_kind: &str,
    scope_id: &str,
    holder: &str,
) -> Result<bool> {
    let generation = i64::try_from(generation).context("request generation exceeds i64")?;
    let consumed = transaction.execute(
        "DELETE FROM project_runtime_state \
         WHERE state_key = ?1 AND payload = ?2 AND updated_at_ms = ?3",
        params![state_key, payload, generation],
    )? > 0;
    if consumed {
        transaction.execute(
            "DELETE FROM coordination_leases \
             WHERE scope_kind = ?1 AND scope_id = ?2 AND holder = ?3",
            params![scope_kind, scope_id, holder],
        )?;
    }
    Ok(consumed)
}

/// Read one project-runtime record, transform it, and write the result back in
/// a single IMMEDIATE transaction. `update` receives the open transaction (so a
/// backend comparator can run inside the same atomic boundary) and the current
/// payload; returning `Some(payload)` stores it, `None` leaves the row as is.
/// An error rolls back every write made through the transaction.
pub fn update_project_runtime_state_in_transaction<T>(
    conn: &mut Connection,
    state_key: &str,
    update: impl FnOnce(&Transaction<'_>, Option<String>) -> Result<(Option<String>, T)>,
) -> Result<T> {
    let transaction = crate::immediate_transaction(conn)?;
    let current = load_project_runtime_state_from_db(&transaction, state_key)?;
    let (next, value) = update(&transaction, current.clone())?;
    if let Some(next) = next
        && current.as_deref() != Some(next.as_str())
    {
        upsert_project_runtime_state_in_db(&transaction, state_key, &next, 0)?;
    }
    transaction.commit()?;
    Ok(value)
}

/// Monotonically raise a numeric project-runtime marker in one write statement.
///
/// Callers that read a marker in a deferred transaction and then upgrade that
/// transaction to a writer can receive `SQLITE_BUSY` immediately when another
/// writer commits between those steps; SQLite's busy timeout does not repair a
/// stale read snapshot. This single-statement owner avoids that lock-upgrade
/// race and preserves the greatest concurrently published value.
pub fn upsert_max_u64_project_runtime_state_in_db(
    conn: &Connection,
    state_key: &str,
    candidate: u64,
    updated_at_ms: u64,
) -> Result<u64> {
    let candidate = i64::try_from(candidate).context("project runtime candidate exceeds i64")?;
    let updated_at_ms =
        i64::try_from(updated_at_ms).context("project runtime timestamp exceeds i64")?;
    let retained: i64 = conn.query_row(
        "INSERT INTO project_runtime_state (state_key, payload, updated_at_ms) \
         VALUES (?1, CAST(?2 AS TEXT), ?3) \
         ON CONFLICT(state_key) DO UPDATE SET \
         payload = CAST(MAX(CAST(project_runtime_state.payload AS INTEGER), \
                            CAST(excluded.payload AS INTEGER)) AS TEXT), \
         updated_at_ms = MAX(project_runtime_state.updated_at_ms, excluded.updated_at_ms) \
         RETURNING CAST(payload AS INTEGER)",
        params![state_key, candidate, updated_at_ms],
        |row| row.get(0),
    )?;
    u64::try_from(retained).context("project runtime marker became negative")
}

pub fn load_project_runtime_state_from_db(
    conn: &Connection,
    state_key: &str,
) -> Result<Option<String>> {
    conn.query_row(
        "SELECT payload FROM project_runtime_state WHERE state_key = ?1",
        params![state_key],
        |row| row.get(0),
    )
    .optional()
    .context("load project runtime state")
}

pub fn list_project_runtime_state_from_db(
    conn: &Connection,
    state_key_prefix: &str,
) -> Result<Vec<(String, String, u64)>> {
    let mut stmt = conn.prepare(
        "SELECT state_key, payload, updated_at_ms FROM project_runtime_state \
         WHERE state_key LIKE ?1 ORDER BY updated_at_ms DESC",
    )?;
    let pattern = format!("{state_key_prefix}%");
    let rows = stmt.query_map(params![pattern], |row| {
        let updated_at_ms: i64 = row.get(2)?;
        Ok((
            row.get(0)?,
            row.get(1)?,
            u64::try_from(updated_at_ms).unwrap_or_default(),
        ))
    })?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .context("list project runtime state")
}

pub fn clear_project_runtime_state_in_db(conn: &Connection, state_key: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM project_runtime_state WHERE state_key = ?1",
        params![state_key],
    )?;
    Ok(())
}

/// Delete a runtime record only when it still contains the payload the caller
/// validated. This compare-and-delete is the single-statement claim used by
/// one-shot references: concurrent readers cannot both consume the same
/// record after racing on an earlier read.
pub fn clear_project_runtime_state_if_payload_in_db(
    conn: &Connection,
    state_key: &str,
    payload: &str,
) -> Result<bool> {
    Ok(conn.execute(
        "DELETE FROM project_runtime_state WHERE state_key = ?1 AND payload = ?2",
        params![state_key, payload],
    )? > 0)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocumentRuntimeStateRecord {
    pub document_hash: String,
    pub state_kind: String,
    pub canonical_path: String,
    pub payload_json: String,
    pub updated_at_ms: u64,
}

pub fn upsert_document_runtime_state_in_db(
    conn: &Connection,
    state: &DocumentRuntimeStateRecord,
) -> Result<()> {
    conn.execute(
        "INSERT INTO document_runtime_state \
         (document_hash, state_kind, canonical_path, payload_json, updated_at_ms) \
         VALUES (?1, ?2, ?3, ?4, ?5) \
         ON CONFLICT(document_hash, state_kind) DO UPDATE SET \
           canonical_path = excluded.canonical_path, \
           payload_json = excluded.payload_json, \
           updated_at_ms = excluded.updated_at_ms",
        params![
            state.document_hash,
            state.state_kind,
            state.canonical_path,
            state.payload_json,
            state.updated_at_ms as i64,
        ],
    )?;
    Ok(())
}

pub fn load_document_runtime_state_from_db(
    conn: &Connection,
    document_hash: &str,
    state_kind: &str,
) -> Result<Option<DocumentRuntimeStateRecord>> {
    conn.query_row(
        "SELECT document_hash, state_kind, canonical_path, payload_json, updated_at_ms \
         FROM document_runtime_state WHERE document_hash = ?1 AND state_kind = ?2",
        params![document_hash, state_kind],
        |row| {
            let updated_at_ms: i64 = row.get(4)?;
            Ok(DocumentRuntimeStateRecord {
                document_hash: row.get(0)?,
                state_kind: row.get(1)?,
                canonical_path: row.get(2)?,
                payload_json: row.get(3)?,
                updated_at_ms: u64::try_from(updated_at_ms).unwrap_or_default(),
            })
        },
    )
    .optional()
    .context("load document runtime state")
}

/// Read one document-runtime row without initializing, migrating, or pruning
/// the controller database. Status-only projections use this path so a missing
/// or older ledger remains a pure absence instead of becoming a write.
pub fn load_document_runtime_state_read_only(
    project_root: &Path,
    document_hash: &str,
    state_kind: &str,
) -> Result<Option<DocumentRuntimeStateRecord>> {
    anyhow::ensure!(
        !state_db_connections_forbidden_for_process(),
        "SQLite state connections are forbidden in this process; use the Project Controller projection/command plane"
    );
    let path = state_db_path(project_root);
    if !path.exists() {
        return Ok(None);
    }
    let conn = Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("failed to open {} read-only", path.display()))?;
    conn.busy_timeout(STATE_DB_BUSY_TIMEOUT)?;
    let has_table: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'document_runtime_state')",
            [],
            |row| row.get(0),
        )
        .context("probe document_runtime_state table")?;
    if !has_table {
        return Ok(None);
    }
    load_document_runtime_state_from_db(&conn, document_hash, state_kind)
}

/// Read-modify-write one `document_runtime_state` row: `modify` receives the
/// stored row (if any) and returns the replacement row plus a value to hand
/// back.
///
/// `#sqlitebusyupgrade`: the read and the upsert run in one `BEGIN IMMEDIATE`
/// transaction. The owner-pane wedge counter used to do this in a deferred
/// transaction: it read the prior counter and then upgraded to a write, and
/// whenever the project controller held the `state.db` write lock at that
/// instant SQLite refused the upgrade with an immediate `SQLITE_BUSY` (the busy
/// handler never runs for an upgrade), failing `agent-doc <FILE>` with a bare
/// `Error: database is locked`.
pub fn modify_document_runtime_state_in_db<T>(
    conn: &mut Connection,
    document_hash: &str,
    state_kind: &str,
    modify: impl FnOnce(Option<DocumentRuntimeStateRecord>) -> Result<(DocumentRuntimeStateRecord, T)>,
) -> Result<T> {
    let tx = crate::write_lock::immediate_transaction(conn)?;
    let prior = load_document_runtime_state_from_db(&tx, document_hash, state_kind)?;
    let (next, value) = modify(prior)?;
    upsert_document_runtime_state_in_db(&tx, &next)?;
    tx.commit()?;
    Ok(value)
}

pub fn list_document_runtime_state_kind_from_db(
    conn: &Connection,
    state_kind: &str,
) -> Result<Vec<DocumentRuntimeStateRecord>> {
    let mut statement = conn.prepare(
        "SELECT document_hash, state_kind, canonical_path, payload_json, updated_at_ms \
         FROM document_runtime_state WHERE state_kind = ?1 ORDER BY document_hash",
    )?;
    let rows = statement.query_map(params![state_kind], |row| {
        let updated_at_ms: i64 = row.get(4)?;
        Ok(DocumentRuntimeStateRecord {
            document_hash: row.get(0)?,
            state_kind: row.get(1)?,
            canonical_path: row.get(2)?,
            payload_json: row.get(3)?,
            updated_at_ms: u64::try_from(updated_at_ms).unwrap_or_default(),
        })
    })?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .context("list document runtime state by kind")
}

pub fn clear_document_runtime_state_in_db(
    conn: &Connection,
    document_hash: &str,
    state_kind: &str,
) -> Result<bool> {
    Ok(conn.execute(
        "DELETE FROM document_runtime_state WHERE document_hash = ?1 AND state_kind = ?2",
        params![document_hash, state_kind],
    )? > 0)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueDocumentStateRecord {
    pub document_hash: String,
    pub state_kind: String,
    pub canonical_path: String,
    pub payload_json: String,
    pub updated_at_secs: u64,
}

thread_local! {
    /// This thread's count of `queue_document_state` writes (`#claudestopbudget`).
    ///
    /// A bounded read scope (the Claude Stop hook's gate pass) memoizes queue
    /// projections derived from this table on the thread that runs it. Every
    /// write on that thread bumps the epoch before it lands, so a memo entry
    /// recorded under an older epoch is never served after the pass changed
    /// the state it was derived from. Writes by other threads and processes
    /// are outside the pass's snapshot by design; counting them here would
    /// only let unrelated work (parallel tests, a co-hosted controller)
    /// defeat the snapshot.
    static QUEUE_DOCUMENT_STATE_WRITE_EPOCH: std::cell::Cell<u64> =
        const { std::cell::Cell::new(0) };
}

/// The current thread's `queue_document_state` write epoch.
pub fn queue_document_state_write_epoch() -> u64 {
    QUEUE_DOCUMENT_STATE_WRITE_EPOCH.with(std::cell::Cell::get)
}

/// Record a `queue_document_state` write on this thread. Writers outside this
/// module that issue their own SQL against the table call it too.
pub fn note_queue_document_state_write() {
    QUEUE_DOCUMENT_STATE_WRITE_EPOCH.with(|epoch| epoch.set(epoch.get().wrapping_add(1)));
}

pub fn upsert_queue_document_state_in_db(
    conn: &Connection,
    state: &QueueDocumentStateRecord,
) -> Result<()> {
    note_queue_document_state_write();
    upsert_queue_document_state_row(conn, state)
}

/// [`upsert_queue_document_state_in_db`] for a bookkeeping row that no queue
/// projection reads, such as the Stop hook's own refusal record: it does not
/// advance [`queue_document_state_write_epoch`], so recording it does not make
/// the Stop decision re-derive the projections it just read
/// (`#claudestopbudget`). Only a kind whose sole reader is its own module may
/// be written this way.
pub fn upsert_queue_document_bookkeeping_in_db(
    conn: &Connection,
    state: &QueueDocumentStateRecord,
) -> Result<()> {
    upsert_queue_document_state_row(conn, state)
}

fn upsert_queue_document_state_row(
    conn: &Connection,
    state: &QueueDocumentStateRecord,
) -> Result<()> {
    conn.execute(
        "INSERT INTO queue_document_state \
         (document_hash, state_kind, canonical_path, payload_json, updated_at_secs) \
         VALUES (?1, ?2, ?3, ?4, ?5) \
         ON CONFLICT(document_hash, state_kind) DO UPDATE SET \
           canonical_path = excluded.canonical_path, \
           payload_json = excluded.payload_json, \
           updated_at_secs = excluded.updated_at_secs",
        params![
            state.document_hash,
            state.state_kind,
            state.canonical_path,
            state.payload_json,
            state.updated_at_secs as i64,
        ],
    )?;
    Ok(())
}

pub fn load_queue_document_state_from_db(
    conn: &Connection,
    document_hash: &str,
    state_kind: &str,
) -> Result<Option<QueueDocumentStateRecord>> {
    conn.query_row(
        "SELECT document_hash, state_kind, canonical_path, payload_json, updated_at_secs \
         FROM queue_document_state WHERE document_hash = ?1 AND state_kind = ?2",
        params![document_hash, state_kind],
        |row| {
            let updated_at_secs: i64 = row.get(4)?;
            Ok(QueueDocumentStateRecord {
                document_hash: row.get(0)?,
                state_kind: row.get(1)?,
                canonical_path: row.get(2)?,
                payload_json: row.get(3)?,
                updated_at_secs: u64::try_from(updated_at_secs).unwrap_or_default(),
            })
        },
    )
    .optional()
    .context("load queue document state")
}

pub fn list_queue_document_state_from_db(
    conn: &Connection,
    state_kind: &str,
) -> Result<Vec<QueueDocumentStateRecord>> {
    let mut stmt = conn.prepare(
        "SELECT document_hash, state_kind, canonical_path, payload_json, updated_at_secs \
         FROM queue_document_state WHERE state_kind = ?1 ORDER BY document_hash",
    )?;
    let rows = stmt.query_map(params![state_kind], |row| {
        let updated_at_secs: i64 = row.get(4)?;
        Ok(QueueDocumentStateRecord {
            document_hash: row.get(0)?,
            state_kind: row.get(1)?,
            canonical_path: row.get(2)?,
            payload_json: row.get(3)?,
            updated_at_secs: u64::try_from(updated_at_secs).unwrap_or_default(),
        })
    })?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .context("list queue document state")
}

/// List a state family: the exact legacy kind plus queue-ID-addressed children
/// (`<prefix>:<queue-id>`). This keeps hydration compatible with the original
/// single-queue row while allowing independent per-queue durable state.
pub fn list_queue_document_state_family_from_db(
    conn: &Connection,
    state_kind_prefix: &str,
) -> Result<Vec<QueueDocumentStateRecord>> {
    let mut stmt = conn.prepare(
        "SELECT document_hash, state_kind, canonical_path, payload_json, updated_at_secs \
         FROM queue_document_state \
         WHERE state_kind = ?1 \
            OR substr(state_kind, 1, length(?1) + 1) = (?1 || ':') \
         ORDER BY document_hash, state_kind",
    )?;
    let rows = stmt.query_map(params![state_kind_prefix], |row| {
        let updated_at_secs: i64 = row.get(4)?;
        Ok(QueueDocumentStateRecord {
            document_hash: row.get(0)?,
            state_kind: row.get(1)?,
            canonical_path: row.get(2)?,
            payload_json: row.get(3)?,
            updated_at_secs: u64::try_from(updated_at_secs).unwrap_or_default(),
        })
    })?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .context("list queue document state family")
}

pub fn clear_queue_document_state_in_db(
    conn: &Connection,
    document_hash: &str,
    state_kind: &str,
) -> Result<bool> {
    note_queue_document_state_write();
    clear_queue_document_state_row(conn, document_hash, state_kind)
}

/// [`clear_queue_document_state_in_db`] for a bookkeeping row (see
/// [`upsert_queue_document_bookkeeping_in_db`]).
pub fn clear_queue_document_bookkeeping_in_db(
    conn: &Connection,
    document_hash: &str,
    state_kind: &str,
) -> Result<bool> {
    clear_queue_document_state_row(conn, document_hash, state_kind)
}

fn clear_queue_document_state_row(
    conn: &Connection,
    document_hash: &str,
    state_kind: &str,
) -> Result<bool> {
    Ok(conn.execute(
        "DELETE FROM queue_document_state WHERE document_hash = ?1 AND state_kind = ?2",
        params![document_hash, state_kind],
    )? > 0)
}

fn column_exists(conn: &Connection, table: &str, column: &str) -> Result<bool> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let existing: String = row.get(1)?;
        if existing == column {
            return Ok(true);
        }
    }
    Ok(false)
}

fn sqlite_duplicate_column_error(err: &rusqlite::Error) -> bool {
    err.to_string().contains("duplicate column name")
}

fn ensure_column(conn: &Connection, table: &str, column: &str, definition: &str) -> Result<()> {
    if column_exists(conn, table, column)? {
        return Ok(());
    }
    match conn.execute(&format!("ALTER TABLE {table} ADD COLUMN {definition}"), []) {
        Ok(_) => Ok(()),
        Err(err) if sqlite_duplicate_column_error(&err) && column_exists(conn, table, column)? => {
            Ok(())
        }
        Err(err) => Err(err.into()),
    }
}

/// Columns added to a table after its original release (`#canonicalschema`).
///
/// Every entry is `(table, column, column definition)`. This list is the SINGLE
/// declaration of those columns; both schema paths derive from it:
///
/// - a **new** database gets them because the canonical `CREATE TABLE` in
///   [`initialize_state_db`] carries them, and
///   `canonical_schema_declares_every_added_column` fails the build if it does
///   not;
/// - an **existing** database gets them because [`converge_added_columns`] walks
///   this list and issues `ALTER TABLE ... ADD COLUMN` for whatever is missing.
///
/// Keeping the two in sync by hand did not work. Before this list existed, four
/// of the twelve added columns were absent from their own canonical
/// `CREATE TABLE` — `projection_diagnostics.{source_generation, intended_hash,
/// retry_status}` and `state_events.document_version` — so a freshly created
/// database only ever got them through the `ALTER` path and the declared schema
/// did not describe reality. That is silent for as long as both paths run, and
/// it is exactly the drift a canonical declaration is supposed to make
/// impossible.
///
/// SQLite only supports `ADD COLUMN` (plus `RENAME`, and a narrow `DROP COLUMN`
/// since 3.35), so this convergence is additive by construction. A destructive
/// change would need the 12-step table rebuild, which is deliberately out of
/// scope: `state.db` is the authoritative ledger and must never be rewritten on
/// the normal open path.
const CANONICAL_ADDED_COLUMNS: &[(&str, &str, &str)] = &[
    (
        "documents",
        "window_transition_id",
        "window_transition_id INTEGER",
    ),
    (
        "queue_controls",
        "actor_generation",
        "actor_generation INTEGER",
    ),
    ("queue_controls", "target_item_id", "target_item_id TEXT"),
    (
        "queue_controls",
        "lease_expires_at",
        "lease_expires_at INTEGER",
    ),
    (
        "context_manifest",
        "harness",
        "harness TEXT NOT NULL DEFAULT 'unknown'",
    ),
    ("dispatch_attempts", "result_status", "result_status TEXT"),
    ("dispatch_attempts", "proof_scope", "proof_scope TEXT"),
    (
        "dispatch_attempts",
        "dispatch_start_proven",
        "dispatch_start_proven INTEGER NOT NULL DEFAULT 0",
    ),
    (
        "projection_diagnostics",
        "source_generation",
        "source_generation INTEGER",
    ),
    (
        "projection_diagnostics",
        "intended_hash",
        "intended_hash TEXT",
    ),
    (
        "projection_diagnostics",
        "retry_status",
        "retry_status TEXT",
    ),
    ("queue_heads", "generation", "generation INTEGER"),
    (
        "queue_heads",
        "priority",
        "priority INTEGER NOT NULL DEFAULT 0",
    ),
    ("crash_recovery_markers", "dedupe_key", "dedupe_key TEXT"),
    (
        "state_events",
        "document_version",
        "document_version INTEGER NOT NULL DEFAULT 0",
    ),
    (
        "editor_transport_health",
        "consecutive_rejections",
        "consecutive_rejections INTEGER NOT NULL DEFAULT 0",
    ),
    (
        "supervisor_leases",
        "ready_registered_at",
        "ready_registered_at INTEGER",
    ),
];

/// Bring an existing database up to [`CANONICAL_ADDED_COLUMNS`].
///
/// A no-op on a database created from the current canonical `CREATE TABLE`
/// statements, which is what the anti-drift test asserts.
fn converge_added_columns(conn: &Connection) -> Result<()> {
    for (table, column, definition) in CANONICAL_ADDED_COLUMNS {
        ensure_column(conn, table, column, definition)
            .with_context(|| format!("converge canonical column {table}.{column}"))?;
    }
    Ok(())
}

/// Indexes added after their table's original release (`#canonicalschema`).
///
/// The counterpart to [`CANONICAL_ADDED_COLUMNS`]: indexes that ship with a
/// table live beside its `CREATE TABLE` in [`initialize_state_db`], and ones
/// added later live here rather than being scattered through whichever function
/// happened to introduce them. `CREATE INDEX IF NOT EXISTS` is already
/// idempotent, so this needs no version gate.
fn ensure_canonical_indexes(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        r#"
        CREATE INDEX IF NOT EXISTS state_events_document_hash_document_version
        ON state_events(document_hash, document_version);

        -- The every-open document-version convergence guard filters only by
        -- document_version. Keep that probe proportional to the exceptional
        -- unversioned rows instead of scanning the full event ledger.
        CREATE INDEX IF NOT EXISTS state_events_unversioned_document_version
        ON state_events(document_version)
        WHERE document_version = 0;

        CREATE UNIQUE INDEX IF NOT EXISTS crash_recovery_markers_dedupe_key
        ON crash_recovery_markers(marker_kind, dedupe_key)
        WHERE dedupe_key IS NOT NULL;

        CREATE INDEX IF NOT EXISTS crash_recovery_markers_timestamp
        ON crash_recovery_markers(timestamp);

        CREATE INDEX IF NOT EXISTS steering_gate_log_document_decided
        ON steering_gate_log(document, decided_at_ms);
        "#,
    )
    .context("ensure canonical indexes")?;
    Ok(())
}

/// Maximum retained `crash_recovery_markers` rows. Older markers are an audit
/// trail recovery never consults. A count cap (rather than a time window) keeps
/// the table bounded regardless of write bursts — the failure mode that produced
/// an 11.5M-row / 3.5GB table was a burst that was days, not hours, old.
const CRASH_RECOVERY_MARKER_MAX_ROWS: i64 = 20_000;

/// `#crashmarkerretention`: crash-recovery markers are an append-mostly audit
/// trail (dispatch-receipt / supervisor-lease / controller-restart reconciles).
/// Without retention they grow unbounded — a live controller accumulated 11.5M
/// rows / 3.5GB, after which the
/// `SELECT COUNT(*), MAX(...) WHERE marker_kind = 'dispatch_receipt_reconcile'`
/// aggregate scan took tens of seconds, stalling every controller read and
/// wedging editor/idle-watch supervisors on model-read timeouts. Cap the trail to
/// the newest [`CRASH_RECOVERY_MARKER_MAX_ROWS`] rows on open. This runs against
/// the freshly opened connection the controller owns, so there is no
/// cross-process lock contention, and the `crash_recovery_markers_timestamp`
/// index keeps the cap lookup and delete cheap. Delete in bounded batches so the
/// one-time cleanup of a legacy backlog cannot balloon a single WAL frame or hold
/// the write lock for the entire scan.
fn prune_crash_recovery_markers(conn: &Connection) -> Result<()> {
    prune_crash_recovery_markers_to(conn, CRASH_RECOVERY_MARKER_MAX_ROWS)
}

fn prune_crash_recovery_markers_to(conn: &Connection, max_rows: i64) -> Result<()> {
    // `crash_recovery_markers_timestamp` is declared in
    // `ensure_canonical_indexes`, but this function is also reachable from tests
    // that build the table directly, so keep the idempotent guard here too.
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS crash_recovery_markers_timestamp ON crash_recovery_markers(timestamp);",
    )
    .context("failed to index crash_recovery_markers.timestamp")?;
    // The retention cutoff is the timestamp of the `max_rows`-th newest marker
    // (0-based `OFFSET max_rows - 1`); rows strictly older are dropped, keeping the
    // newest `max_rows` (plus any tie at the boundary). A non-positive cap or
    // fewer than `max_rows` rows → nothing to prune.
    if max_rows < 1 {
        return Ok(());
    }
    let cutoff: Option<i64> = conn
        .query_row(
            "SELECT timestamp FROM crash_recovery_markers ORDER BY timestamp DESC LIMIT 1 OFFSET ?1",
            [max_rows - 1],
            |row| row.get(0),
        )
        .optional()
        .context("failed to resolve crash_recovery_markers retention cutoff")?;
    let Some(cutoff) = cutoff else {
        return Ok(());
    };
    loop {
        let deleted = conn
            .execute(
                r#"
                DELETE FROM crash_recovery_markers
                WHERE rowid IN (
                    SELECT rowid FROM crash_recovery_markers
                    WHERE timestamp < ?1
                    LIMIT 50000
                )
                "#,
                [cutoff],
            )
            .context("failed to prune stale crash_recovery_markers")?;
        if deleted == 0 {
            break;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Conversion + time helpers.
// ---------------------------------------------------------------------------

pub fn sqlite_i64(value: u64, name: &str) -> Result<i64> {
    i64::try_from(value).with_context(|| format!("{name} is too large for sqlite INTEGER"))
}

pub fn sqlite_u64(value: i64, name: &str) -> Result<u64> {
    u64::try_from(value).with_context(|| format!("{name} is negative in sqlite state"))
}

pub fn timestamp_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn count_rows(conn: &Connection, sql: &str, label: &str) -> Result<usize> {
    let count: i64 = conn
        .query_row(sql, [], |row| row.get(0))
        .with_context(|| format!("failed to count {label} in controller state"))?;
    usize::try_from(count).with_context(|| format!("{label} count is negative"))
}

pub fn load_control_plane_store_counts(conn: &Connection) -> Result<ControlPlaneStoreCounts> {
    Ok(ControlPlaneStoreCounts {
        actor_documents: count_rows(conn, "SELECT COUNT(*) FROM documents", "actor documents")?,
        live_actor_documents: count_rows(
            conn,
            "SELECT COUNT(*) FROM documents WHERE actor_state != 'closed'",
            "live actor documents",
        )?,
        actor_transitions: count_rows(
            conn,
            "SELECT COUNT(*) FROM actor_transitions",
            "actor transitions",
        )?,
        supervisor_leases: count_rows(
            conn,
            "SELECT COUNT(*) FROM supervisor_leases",
            "supervisor leases",
        )?,
        // The status surface needs a scale/high-water signal, not an exact live
        // cardinality. `state_events` is the largest controller ledger (263 MB
        // in the production report that motivated this bound), and repeated
        // health/readiness probes must not scan its covering index end to end.
        // Event ids are append-only INTEGER PRIMARY KEY values, so MAX(id) is a
        // bounded diagnostic high-water mark. Pruning can leave gaps, exactly
        // like the crash-recovery marker high-water below.
        state_events: count_rows(
            conn,
            "SELECT COALESCE(MAX(id), 0) FROM state_events",
            "state event high-water mark",
        )?,
        dispatch_receipts: count_rows(
            conn,
            "SELECT COUNT(*) FROM dispatch_attempts",
            "dispatch attempts",
        )?,
        queue_heads: count_rows(conn, "SELECT COUNT(*) FROM queue_heads", "queue heads")?,
        document_cycles: count_rows(
            conn,
            "SELECT COUNT(*) FROM document_cycles",
            "document cycles",
        )?,
        pending_mutations: count_rows(
            conn,
            "SELECT COUNT(*) FROM pending_mutations",
            "pending mutations",
        )?,
        projection_diagnostics: count_rows(
            conn,
            "SELECT COUNT(*) FROM projection_diagnostics",
            "projection diagnostics",
        )?,
        admin_operations: count_rows(
            conn,
            "SELECT COUNT(*) FROM admin_operations",
            "admin operations",
        )?,
        queue_controls: count_rows(
            conn,
            "SELECT COUNT(*) FROM queue_controls",
            "queue controls",
        )?,
        queue_backpressure: count_rows(
            conn,
            "SELECT COUNT(*) FROM queue_backpressure",
            "queue backpressure",
        )?,
        // This ledger can grow into the millions on crash-looping projects. Status
        // only needs a scale signal, so use the rowid high-water mark instead of
        // forcing every controller health poll to scan the full table.
        crash_recovery_markers: count_rows(
            conn,
            "SELECT COALESCE(MAX(id), 0) FROM crash_recovery_markers",
            "crash recovery markers",
        )?,
        layout_states: count_rows(conn, "SELECT COUNT(*) FROM layout_states", "layout states")?,
    })
}

// ---------------------------------------------------------------------------
// Actor reads.
// ---------------------------------------------------------------------------

pub fn actor_record_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ActorRecord> {
    let actor_state: String = row.get("actor_state")?;
    let state = ActorState::parse(&actor_state).ok_or(rusqlite::Error::InvalidQuery)?;
    let generation: i64 = row.get("generation")?;
    let transition_prior: i64 = row.get("prior_generation")?;
    let transition_new: i64 = row.get("new_generation")?;
    let transition_timestamp: i64 = row.get("timestamp")?;
    Ok(ActorRecord {
        document_id: row.get("document_id")?,
        session_id: row.get("session_id")?,
        generation: sqlite_u64(generation, "generation")
            .map_err(|_| rusqlite::Error::InvalidQuery)?,
        pane_id: row.get("pane_id")?,
        window_id: row.get("window_id")?,
        harness: row.get("harness_id")?,
        state,
        last_transition: ActorLastTransition {
            caller: row.get("caller")?,
            reason: row.get("reason")?,
            timestamp: sqlite_u64(transition_timestamp, "transition timestamp")
                .map_err(|_| rusqlite::Error::InvalidQuery)?,
            prior_generation: sqlite_u64(transition_prior, "transition prior_generation")
                .map_err(|_| rusqlite::Error::InvalidQuery)?,
            new_generation: sqlite_u64(transition_new, "transition new_generation")
                .map_err(|_| rusqlite::Error::InvalidQuery)?,
        },
    })
}

pub fn load_actor_record_from_db(
    conn: &Connection,
    document_id: &str,
) -> Result<Option<ActorRecord>> {
    conn.query_row(
        r#"
        SELECT
            d.document_id,
            d.session_id,
            d.generation,
            d.pane_id,
            d.window_id,
            d.harness_id,
            d.actor_state,
            t.caller,
            t.reason,
            t.timestamp,
            t.prior_generation,
            t.new_generation
        FROM documents d
        JOIN actor_transitions t ON t.id = d.last_transition_id
        WHERE d.document_id = ?1
        "#,
        params![document_id],
        actor_record_from_row,
    )
    .optional()
    .context("failed to load actor record from controller state")
}

/// [`load_actor_record_from_db`] plus the [`ActorRevision`] of the same row, read
/// in one statement so a fenced writer decides against exactly that write.
pub fn load_actor_record_with_revision_from_db(
    conn: &Connection,
    document_id: &str,
) -> Result<(Option<ActorRecord>, ActorRevision)> {
    let loaded = conn
        .query_row(
            r#"
        SELECT
            d.document_id,
            d.session_id,
            d.generation,
            d.pane_id,
            d.window_id,
            d.harness_id,
            d.actor_state,
            t.caller,
            t.reason,
            t.timestamp,
            t.prior_generation,
            t.new_generation,
            COALESCE(d.window_transition_id, d.last_transition_id) AS revision
        FROM documents d
        JOIN actor_transitions t ON t.id = d.last_transition_id
        WHERE d.document_id = ?1
        "#,
            params![document_id],
            |row| {
                Ok((
                    actor_record_from_row(row)?,
                    row.get::<_, Option<i64>>("revision")?,
                ))
            },
        )
        .optional()
        .context("failed to load actor record revision from controller state")?;
    Ok(match loaded {
        Some((record, last_transition_id)) => (Some(record), ActorRevision { last_transition_id }),
        None => (None, load_actor_revision(conn, document_id)?),
    })
}

/// The [`ActorRevision`] of `document_id`'s row as it stands in `conn`.
fn load_actor_revision(conn: &Connection, document_id: &str) -> Result<ActorRevision> {
    let last_transition_id = conn
        .query_row(
            "SELECT COALESCE(window_transition_id, last_transition_id) FROM documents WHERE document_id = ?1",
            params![document_id],
            |row| row.get::<_, Option<i64>>(0),
        )
        .optional()
        .context("failed to load actor revision from controller state")?
        .flatten();
    Ok(ActorRevision { last_transition_id })
}

pub fn load_actor_store_from_db(conn: &Connection) -> Result<BTreeMap<String, ActorRecord>> {
    let mut stmt = conn.prepare(
        r#"
        SELECT
            d.document_id,
            d.session_id,
            d.generation,
            d.pane_id,
            d.window_id,
            d.harness_id,
            d.actor_state,
            t.caller,
            t.reason,
            t.timestamp,
            t.prior_generation,
            t.new_generation
        FROM documents d
        JOIN actor_transitions t ON t.id = d.last_transition_id
        ORDER BY d.document_id
        "#,
    )?;
    let mut store = BTreeMap::new();
    for row in stmt.query_map([], actor_record_from_row)? {
        let record = row?;
        store.insert(record.document_id.clone(), record);
    }
    Ok(store)
}

/// One non-closed actor bound to a pane, with the supervisor pid of its
/// current generation's lease (`#clauderesumeafterclear`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneActorSupervisor {
    pub document_id: String,
    pub canonical_path: String,
    pub harness_id: String,
    /// The actor's CURRENT generation (the one the lease was joined on).
    pub generation: u64,
    pub supervisor_pid: Option<u32>,
}

fn pane_actor_supervisor_from_row(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<PaneActorSupervisor> {
    let generation: i64 = row.get(3)?;
    let pid: Option<i64> = row.get(4)?;
    Ok(PaneActorSupervisor {
        document_id: row.get(0)?,
        canonical_path: row.get(1)?,
        harness_id: row.get(2)?,
        generation: u64::try_from(generation).map_err(|_| rusqlite::Error::InvalidQuery)?,
        supervisor_pid: pid.and_then(|pid| u32::try_from(pid).ok()),
    })
}

/// Every non-`closed` actor whose current pane is `pane_id`, joined to the
/// supervisor lease of its CURRENT generation (an older generation's lease
/// names a supervisor that no longer owns the document).
pub fn load_pane_actor_supervisors_from_db(
    conn: &Connection,
    pane_id: &str,
) -> Result<Vec<PaneActorSupervisor>> {
    let mut stmt = conn.prepare(
        r#"
        SELECT d.document_id, d.canonical_path, d.harness_id, d.generation, l.supervisor_pid
        FROM documents d
        LEFT JOIN supervisor_leases l
            ON l.document_id = d.document_id AND l.generation = d.generation
        WHERE d.pane_id = ?1 AND d.actor_state != 'closed'
        ORDER BY d.document_id
        "#,
    )?;
    let rows = stmt.query_map(params![pane_id], pane_actor_supervisor_from_row)?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .context("failed to load pane actor supervisors from controller state")
}

/// The non-`closed` actor for `document_id`, joined to its CURRENT generation's
/// supervisor lease — the same join [`load_pane_actor_supervisors_from_db`]
/// proves a `SessionStart` hook against, keyed by document instead of pane
/// (`#claudecrashresumeafterclear`: a respawning supervisor re-checks it still
/// owns that lease before adopting the hook's capture).
pub fn load_document_actor_supervisor_from_db(
    conn: &Connection,
    document_id: &str,
) -> Result<Option<PaneActorSupervisor>> {
    conn.query_row(
        r#"
        SELECT d.document_id, d.canonical_path, d.harness_id, d.generation, l.supervisor_pid
        FROM documents d
        LEFT JOIN supervisor_leases l
            ON l.document_id = d.document_id AND l.generation = d.generation
        WHERE d.document_id = ?1 AND d.actor_state != 'closed'
        "#,
        params![document_id],
        pane_actor_supervisor_from_row,
    )
    .optional()
    .context("failed to load document actor supervisor from controller state")
}

/// Rekey controller-owned document/session projections after a proven path
/// transition while preserving the existing pane and window binding.
///
/// The old actor wins ties so a rename cannot replace its live pane with a
/// destination actor manufactured by a raced preflight. If the destination
/// already advanced to a strictly newer generation, that newer actor wins.
/// Records from a different session are never merged.
pub fn rekey_actor_document_path_in_db(
    conn: &Connection,
    old_document_id: &str,
    new_document_id: &str,
    new_canonical_path: &str,
) -> Result<bool> {
    if old_document_id == new_document_id {
        conn.execute(
            "UPDATE documents SET canonical_path = ?1 WHERE document_id = ?2",
            params![new_canonical_path, new_document_id],
        )?;
        return Ok(false);
    }

    // `#sqlitebusyupgrade`: reads both actor records before rewriting them.
    let tx =
        crate::immediate_transaction_unchecked(conn).context("begin actor document path rekey")?;
    let Some(old) = load_actor_record_from_db(&tx, old_document_id)? else {
        return Ok(false);
    };
    let destination = load_actor_record_from_db(&tx, new_document_id)?;
    if let Some(destination) = destination.as_ref() {
        anyhow::ensure!(
            destination.session_id == old.session_id,
            "cannot rekey actor document path: destination belongs to session {} instead of {}",
            destination.session_id,
            old.session_id,
        );
    }
    let old_wins = destination
        .as_ref()
        .is_none_or(|destination| old.generation >= destination.generation);

    tx.execute(
        "UPDATE actor_transitions SET document_id = ?1 WHERE document_id = ?2",
        params![new_document_id, old_document_id],
    )
    .context("rekey actor transition history")?;

    tx.execute(
        "INSERT OR REPLACE INTO supervisor_leases (
             document_id, generation, supervisor_pid, supervisor_socket,
             last_heartbeat, runtime_state, ready_registered_at
         )
         SELECT ?1, generation, supervisor_pid, supervisor_socket,
                last_heartbeat, runtime_state, ready_registered_at
         FROM supervisor_leases
         WHERE document_id = ?2",
        params![new_document_id, old_document_id],
    )
    .context("rekey supervisor leases")?;
    tx.execute(
        "DELETE FROM supervisor_leases WHERE document_id = ?1",
        [old_document_id],
    )?;

    if old_wins {
        tx.execute(
            "DELETE FROM documents WHERE document_id = ?1",
            [new_document_id],
        )?;
        tx.execute(
            "UPDATE documents
             SET document_id = ?1, canonical_path = ?2
             WHERE document_id = ?3",
            params![new_document_id, new_canonical_path, old_document_id],
        )
        .context("rekey actor document")?;
    } else {
        tx.execute(
            "DELETE FROM documents WHERE document_id = ?1",
            [old_document_id],
        )?;
        tx.execute(
            "UPDATE documents SET canonical_path = ?1 WHERE document_id = ?2",
            params![new_canonical_path, new_document_id],
        )
        .context("refresh destination actor canonical path")?;
    }

    for table in [
        "dispatch_attempts",
        "projection_diagnostics",
        "queue_backpressure",
        "context_injections",
        "admin_operations",
        "crash_recovery_markers",
    ] {
        tx.execute(
            &format!("UPDATE OR IGNORE {table} SET document_id = ?1 WHERE document_id = ?2"),
            params![new_document_id, old_document_id],
        )
        .with_context(|| format!("rekey {table} document identity"))?;
        tx.execute(
            &format!("DELETE FROM {table} WHERE document_id = ?1"),
            [old_document_id],
        )
        .with_context(|| format!("retire old {table} document identity"))?;
    }

    tx.execute(
        "INSERT OR IGNORE INTO queue_heads
         SELECT ?1, queue_name, generation, head_id, prompt, state, priority,
                selected_at, updated_at
         FROM queue_heads WHERE document_id = ?2",
        params![new_document_id, old_document_id],
    )?;
    tx.execute(
        "DELETE FROM queue_heads WHERE document_id = ?1",
        [old_document_id],
    )?;
    tx.execute(
        "INSERT OR IGNORE INTO queue_head_provenance
         SELECT ?1, head_identity, source, recorded_at
         FROM queue_head_provenance WHERE document_id = ?2",
        params![new_document_id, old_document_id],
    )?;
    tx.execute(
        "DELETE FROM queue_head_provenance WHERE document_id = ?1",
        [old_document_id],
    )?;
    tx.execute(
        "INSERT OR IGNORE INTO document_cycles
         SELECT ?1, cycle_id, state, queue_head_id, response_commit, updated_at
         FROM document_cycles WHERE document_id = ?2",
        params![new_document_id, old_document_id],
    )?;
    tx.execute(
        "DELETE FROM document_cycles WHERE document_id = ?1",
        [old_document_id],
    )?;
    tx.execute(
        "INSERT OR IGNORE INTO context_manifest
         SELECT ?1, session_id, cycle_id, harness, prompt_fingerprint,
                pack_ids_json, chunk_ids_json, token_count, created_at
         FROM context_manifest WHERE document_id = ?2",
        params![new_document_id, old_document_id],
    )?;
    tx.execute(
        "DELETE FROM context_manifest WHERE document_id = ?1",
        [old_document_id],
    )?;
    tx.execute(
        "UPDATE OR IGNORE pending_mutations
         SET document_id = ?1
         WHERE document_id = ?2",
        params![new_document_id, old_document_id],
    )?;
    tx.execute(
        "DELETE FROM pending_mutations WHERE document_id = ?1",
        [old_document_id],
    )?;

    tx.commit().context("commit actor document path rekey")?;
    Ok(true)
}

pub fn load_actor_transitions_from_db(
    conn: &Connection,
    document_id: &str,
) -> Result<Vec<ActorTransitionStatus>> {
    let mut stmt = conn.prepare(
        r#"
        SELECT
            prior_generation,
            new_generation,
            caller,
            reason,
            old_pane,
            new_pane,
            old_window,
            new_window,
            timestamp
        FROM actor_transitions
        WHERE document_id = ?1
        ORDER BY id
        "#,
    )?;
    let mut transitions = Vec::new();
    for row in stmt.query_map(params![document_id], |row| {
        let prior_generation: i64 = row.get("prior_generation")?;
        let new_generation: i64 = row.get("new_generation")?;
        let timestamp: i64 = row.get("timestamp")?;
        Ok(ActorTransitionStatus {
            prior_generation: sqlite_u64(prior_generation, "transition prior_generation")
                .map_err(|_| rusqlite::Error::InvalidQuery)?,
            new_generation: sqlite_u64(new_generation, "transition new_generation")
                .map_err(|_| rusqlite::Error::InvalidQuery)?,
            caller: row.get("caller")?,
            reason: row.get("reason")?,
            old_pane: row.get("old_pane")?,
            new_pane: row.get("new_pane")?,
            old_window: row.get("old_window")?,
            new_window: row.get("new_window")?,
            timestamp: sqlite_u64(timestamp, "transition timestamp")
                .map_err(|_| rusqlite::Error::InvalidQuery)?,
        })
    })? {
        transitions.push(row?);
    }
    Ok(transitions)
}

/// Find when a supervisor process was explicitly parked by session unclaim.
/// Closed leases are kept by generation, so a later actor binding cannot make
/// an older parked process a serving supervisor again.
pub fn unclaimed_supervisor_retired_at(
    conn: &Connection,
    document_id: &str,
    supervisor_pid: u32,
) -> Result<Option<u64>> {
    let retired_at: Option<i64> = conn.query_row(
        r#"
        SELECT MAX(t.timestamp)
        FROM supervisor_leases l
        JOIN actor_transitions t
            ON t.document_id = l.document_id AND t.new_generation = l.generation
        WHERE l.document_id = ?1 AND l.supervisor_pid = ?2 AND l.runtime_state = 'closed'
            AND t.caller = 'session_unclaim' AND t.reason = 'unclaim_for_agent_switch'
            AND NOT EXISTS (
                SELECT 1 FROM documents d
                JOIN supervisor_leases current
                    ON current.document_id = d.document_id AND current.generation = d.generation
                WHERE d.document_id = l.document_id AND d.actor_state != 'closed'
                    AND current.supervisor_pid = l.supervisor_pid
                    AND current.runtime_state != 'closed'
            )
        "#,
        params![document_id, i64::from(supervisor_pid)],
        |row| row.get(0),
    )?;
    retired_at
        .map(|timestamp| sqlite_u64(timestamp, "supervisor retirement timestamp"))
        .transpose()
}

pub fn load_supervisor_lease_from_db(
    conn: &Connection,
    document_id: &str,
    generation: u64,
) -> Result<Option<SupervisorLeaseStatus>> {
    conn.query_row(
        r#"
        SELECT
            generation,
            supervisor_pid,
            supervisor_socket,
            last_heartbeat,
            runtime_state
        FROM supervisor_leases
        WHERE document_id = ?1 AND generation = ?2
        "#,
        params![document_id, sqlite_i64(generation, "generation")?],
        |row| {
            let generation: i64 = row.get("generation")?;
            let supervisor_pid: Option<i64> = row.get("supervisor_pid")?;
            let last_heartbeat: Option<i64> = row.get("last_heartbeat")?;
            Ok(SupervisorLeaseStatus {
                generation: sqlite_u64(generation, "supervisor lease generation")
                    .map_err(|_| rusqlite::Error::InvalidQuery)?,
                supervisor_pid: supervisor_pid.and_then(|pid| u32::try_from(pid).ok()),
                supervisor_socket: row.get("supervisor_socket")?,
                last_heartbeat: last_heartbeat
                    .map(|value| sqlite_u64(value, "supervisor last heartbeat"))
                    .transpose()
                    .map_err(|_| rusqlite::Error::InvalidQuery)?,
                runtime_state: row.get("runtime_state")?,
            })
        },
    )
    .optional()
    .context("failed to load supervisor lease from controller state")
}

/// Record that a supervisor *registered* in the `ready` state at `registered_secs`
/// (`#dispatchreadyselfheal`).
///
/// Distinct from `last_heartbeat`, which every heartbeat refreshes: a heartbeat
/// can come from a supervisor that is about to `execve`, but a registration is
/// only ever made by a process that has just started (or re-entered after its
/// `execve`). A ready registration stamped strictly after an `InFlight`
/// recycle's start is therefore positive evidence that the hot-reload boundary
/// the dispatch-only recycle gate protects is already over.
pub fn stamp_supervisor_ready_registration_in_db(
    conn: &Connection,
    document_id: &str,
    generation: u64,
    registered_secs: u64,
) -> Result<()> {
    conn.execute(
        r#"
        INSERT INTO supervisor_leases (document_id, generation, ready_registered_at)
        VALUES (?1, ?2, ?3)
        ON CONFLICT(document_id, generation) DO UPDATE SET
            ready_registered_at = excluded.ready_registered_at
        "#,
        params![
            document_id,
            sqlite_i64(generation, "generation")?,
            sqlite_i64(registered_secs, "supervisor ready registration timestamp")?,
        ],
    )
    .context("failed to stamp supervisor ready registration")?;
    Ok(())
}

/// The newest `ready` registration recorded for any generation of
/// `document_id`, if one was ever stamped (`#dispatchreadyselfheal`).
pub fn load_supervisor_ready_registered_secs_from_db(
    conn: &Connection,
    document_id: &str,
) -> Result<Option<u64>> {
    let newest: Option<i64> = conn
        .query_row(
            "SELECT MAX(ready_registered_at) FROM supervisor_leases WHERE document_id = ?1",
            params![document_id],
            |row| row.get(0),
        )
        .context("failed to load supervisor ready registration")?;
    newest
        .map(|value| sqlite_u64(value, "supervisor ready registration timestamp"))
        .transpose()
}

pub fn load_dispatch_attempts_from_db(
    conn: &Connection,
    document_id: &str,
) -> Result<Vec<DispatchAttemptStatus>> {
    let mut stmt = conn.prepare(
        r#"
        SELECT
            id,
            generation,
            command_kind,
            accepted_stage,
            failed_stage,
            diagnostic_payload,
            result_status,
            proof_scope,
            dispatch_start_proven,
            timestamp
        FROM dispatch_attempts
        WHERE document_id = ?1
        ORDER BY id DESC
        LIMIT 10
        "#,
    )?;
    let mut attempts = Vec::new();
    for row in stmt.query_map(params![document_id], |row| {
        let receipt_id: i64 = row.get("id")?;
        let generation: i64 = row.get("generation")?;
        let dispatch_start_proven: i64 = row.get("dispatch_start_proven")?;
        let timestamp: i64 = row.get("timestamp")?;
        Ok(DispatchAttemptStatus {
            receipt_id: sqlite_u64(receipt_id, "dispatch receipt id")
                .map_err(|_| rusqlite::Error::InvalidQuery)?,
            generation: sqlite_u64(generation, "dispatch generation")
                .map_err(|_| rusqlite::Error::InvalidQuery)?,
            command_kind: row.get("command_kind")?,
            accepted_stage: row.get("accepted_stage")?,
            failed_stage: row.get("failed_stage")?,
            diagnostic_payload: row.get("diagnostic_payload")?,
            result_status: row.get("result_status")?,
            proof_scope: row.get("proof_scope")?,
            dispatch_start_proven: dispatch_start_proven != 0,
            timestamp: sqlite_u64(timestamp, "dispatch timestamp")
                .map_err(|_| rusqlite::Error::InvalidQuery)?,
        })
    })? {
        attempts.push(row?);
    }
    attempts.reverse();
    Ok(attempts)
}

pub fn load_projection_diagnostics_from_db(
    conn: &Connection,
    document_id: &str,
) -> Result<Vec<ProjectionDiagnosticStatus>> {
    let mut stmt = conn.prepare(
        r#"
        SELECT projection, message, source_generation, intended_hash, retry_status, timestamp
        FROM projection_diagnostics
        WHERE document_id = ?1
        ORDER BY id DESC
        LIMIT 10
        "#,
    )?;
    let mut diagnostics = Vec::new();
    for row in stmt.query_map(params![document_id], |row| {
        let timestamp: i64 = row.get("timestamp")?;
        let source_generation: Option<i64> = row.get("source_generation")?;
        Ok(ProjectionDiagnosticStatus {
            projection: row.get("projection")?,
            message: row.get("message")?,
            source_generation: source_generation
                .map(|generation| sqlite_u64(generation, "projection source generation"))
                .transpose()
                .map_err(|_| rusqlite::Error::InvalidQuery)?,
            intended_hash: row.get("intended_hash")?,
            retry_status: row.get("retry_status")?,
            timestamp: sqlite_u64(timestamp, "projection diagnostic timestamp")
                .map_err(|_| rusqlite::Error::InvalidQuery)?,
        })
    })? {
        diagnostics.push(row?);
    }
    diagnostics.reverse();
    Ok(diagnostics)
}

pub fn load_queue_head_from_db(
    conn: &Connection,
    document_id: &str,
    queue_name: &str,
) -> Result<Option<QueueHeadStatus>> {
    conn.query_row(
        r#"
        SELECT
            document_id,
            queue_name,
            generation,
            head_id,
            prompt,
            state,
            priority,
            selected_at,
            updated_at
        FROM queue_heads
        WHERE document_id = ?1 AND queue_name = ?2
        "#,
        params![document_id, queue_name],
        |row| {
            let generation: Option<i64> = row.get("generation")?;
            let priority: i64 = row.get("priority")?;
            let selected_at: i64 = row.get("selected_at")?;
            let updated_at: i64 = row.get("updated_at")?;
            Ok(QueueHeadStatus {
                document_id: row.get("document_id")?,
                queue_name: row.get("queue_name")?,
                generation: generation
                    .map(|generation| sqlite_u64(generation, "queue head generation"))
                    .transpose()
                    .map_err(|_| rusqlite::Error::InvalidQuery)?,
                head_id: row.get("head_id")?,
                prompt: row.get("prompt")?,
                state: row.get("state")?,
                priority: sqlite_u64(priority, "queue head priority")
                    .map_err(|_| rusqlite::Error::InvalidQuery)?,
                selected_at: sqlite_u64(selected_at, "queue head selected_at")
                    .map_err(|_| rusqlite::Error::InvalidQuery)?,
                updated_at: sqlite_u64(updated_at, "queue head updated_at")
                    .map_err(|_| rusqlite::Error::InvalidQuery)?,
            })
        },
    )
    .optional()
    .context("failed to load queue head from controller state")
}

/// Default bounded lifetime for a document drain whose caller did not provide
/// an explicit expiry. The lease is only eligible to retire at an idle/closed
/// boundary; a live actor or the named queue target keeps the drain effective,
/// so long turns cannot lose their fence merely because wall time advanced.
pub const DEFAULT_QUEUE_DRAIN_LEASE_SECS: u64 = 6 * 60 * 60;

struct QueueControlEffectivenessFacts<'a> {
    scope_kind: &'a str,
    scope_id: &'a str,
    state: &'a str,
    control_generation: Option<u64>,
    target_item_id: Option<&'a str>,
    lease_expires_at: Option<u64>,
    updated_at: u64,
    now: u64,
}

fn queue_control_effectiveness(
    conn: &Connection,
    facts: QueueControlEffectivenessFacts<'_>,
) -> Result<(bool, String)> {
    let QueueControlEffectivenessFacts {
        scope_kind,
        scope_id,
        state,
        control_generation,
        target_item_id,
        lease_expires_at,
        updated_at,
        now,
    } = facts;
    match state {
        "resumed" => return Ok((false, "resumed".to_string())),
        // Pause is operator authority, not a lease. It deliberately survives
        // actor replacement and controller restart until an explicit resume.
        "paused" => return Ok((true, "explicit_pause".to_string())),
        "draining" => {}
        other => return Ok((true, format!("unknown_state_fail_closed:{other}"))),
    }

    let expires_at = lease_expires_at
        .unwrap_or_else(|| updated_at.saturating_add(DEFAULT_QUEUE_DRAIN_LEASE_SECS));
    if scope_kind != "document" {
        let live_actor_count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM documents WHERE actor_state NOT IN ('ready', 'closed', 'blocked')",
            [],
            |row| row.get(0),
        )?;
        if live_actor_count > 0 {
            return Ok((true, "project_drain_actor_live".to_string()));
        }
        return Ok(if now < expires_at {
            (true, "project_drain_lease_active".to_string())
        } else {
            (false, "project_drain_lease_expired".to_string())
        });
    }

    let actor: Option<(u64, String)> = conn
        .query_row(
            "SELECT generation, actor_state FROM documents WHERE document_id = ?1",
            [scope_id],
            |row| {
                let generation: i64 = row.get(0)?;
                Ok((u64::try_from(generation).unwrap_or_default(), row.get(1)?))
            },
        )
        .optional()?;
    if let Some((actor_generation, _)) = actor.as_ref()
        && control_generation.is_some_and(|generation| generation != *actor_generation)
    {
        return Ok((
            false,
            format!(
                "drain_generation_superseded:control={} actor={actor_generation}",
                control_generation.unwrap_or_default()
            ),
        ));
    }

    if let Some(target) = target_item_id {
        // `--until-id` is through-target authority, not merely "while this id
        // is the current head". Keep the drain until the target's own terminal
        // cycle lands, including across restart and actor-absent gaps.
        let target_completed = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM document_cycles \
             WHERE document_id = ?1 AND queue_head_id = ?2 AND updated_at >= ?3 \
             AND (response_commit IS NOT NULL OR state IN ('committed', 'completed', 'closed', 'abandoned'))) ",
            params![scope_id, target, sqlite_i64(updated_at, "queue control updated_at")?],
            |row| row.get::<_, bool>(0),
        )?;
        if target_completed {
            return Ok((false, "drain_target_completed".to_string()));
        }
        let target_is_head = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM queue_heads WHERE document_id = ?1 AND head_id = ?2 AND state NOT IN ('completed', 'closed', 'lost'))",
            params![scope_id, target],
            |row| row.get::<_, bool>(0),
        )?;
        let reason = if actor.is_none() {
            "drain_target_pending_actor_absent"
        } else if target_is_head {
            "drain_target_present_head"
        } else {
            "drain_target_pending_through_target"
        };
        return Ok((true, reason.to_string()));
    }

    let Some((_actor_generation, actor_state)) = actor else {
        return Ok((false, "drain_actor_absent".to_string()));
    };

    // A long-running live turn cannot be retired by time. Starting is also
    // protected because startup may legitimately exceed the nominal lease.
    if !matches!(actor_state.as_str(), "ready" | "closed" | "blocked") {
        return Ok((true, format!("drain_actor_live:{actor_state}")));
    }
    if now < expires_at {
        return Ok((true, "drain_lease_active".to_string()));
    }
    let legacy = if control_generation.is_none() && target_item_id.is_none() {
        "legacy_"
    } else {
        ""
    };
    Ok((false, format!("{legacy}drain_lease_expired_at_idle")))
}

pub fn load_queue_control_from_db(
    conn: &Connection,
    scope_kind: &str,
    scope_id: &str,
) -> Result<Option<QueueControlStatus>> {
    conn.query_row(
        r#"
        SELECT
            id,
            scope_kind,
            scope_id,
            state,
            reason,
            operation_receipt_id,
            actor_generation,
            target_item_id,
            lease_expires_at,
            updated_at
        FROM queue_controls
        WHERE scope_kind = ?1 AND scope_id = ?2
        "#,
        params![scope_kind, scope_id],
        |row| {
            let receipt_id: i64 = row.get("id")?;
            let operation_receipt_id: Option<i64> = row.get("operation_receipt_id")?;
            let actor_generation: Option<i64> = row.get("actor_generation")?;
            let lease_expires_at: Option<i64> = row.get("lease_expires_at")?;
            let updated_at: i64 = row.get("updated_at")?;
            let state: String = row.get("state")?;
            let updated_at = sqlite_u64(updated_at, "queue control updated_at")
                .map_err(|_| rusqlite::Error::InvalidQuery)?;
            let actor_generation = actor_generation
                .map(|value| sqlite_u64(value, "queue control actor generation"))
                .transpose()
                .map_err(|_| rusqlite::Error::InvalidQuery)?;
            let lease_expires_at = lease_expires_at
                .map(|value| sqlite_u64(value, "queue control lease expiry"))
                .transpose()
                .map_err(|_| rusqlite::Error::InvalidQuery)?;
            let target_item_id: Option<String> = row.get("target_item_id")?;
            let (effective, effectiveness_reason) = queue_control_effectiveness(
                conn,
                QueueControlEffectivenessFacts {
                    scope_kind,
                    scope_id,
                    state: &state,
                    control_generation: actor_generation,
                    target_item_id: target_item_id.as_deref(),
                    lease_expires_at,
                    updated_at,
                    now: timestamp_secs(),
                },
            )
            .map_err(|_| rusqlite::Error::InvalidQuery)?;
            Ok(QueueControlStatus {
                receipt_id: sqlite_u64(receipt_id, "queue control receipt id")
                    .map_err(|_| rusqlite::Error::InvalidQuery)?,
                scope_kind: row.get("scope_kind")?,
                scope_id: row.get("scope_id")?,
                state,
                reason: row.get("reason")?,
                operation_receipt_id: operation_receipt_id
                    .map(|value| sqlite_u64(value, "queue control operation receipt id"))
                    .transpose()
                    .map_err(|_| rusqlite::Error::InvalidQuery)?,
                actor_generation,
                target_item_id,
                lease_expires_at,
                effective,
                effectiveness_reason: Some(effectiveness_reason),
                updated_at,
            })
        },
    )
    .optional()
    .context("failed to load queue control from controller state")
}

pub fn load_effective_queue_control_from_db(
    conn: &Connection,
    document_id: &str,
    project_scope_id: &str,
) -> Result<Option<QueueControlStatus>> {
    if let Some(control) = load_queue_control_from_db(conn, "document", document_id)?
        && control.effective
    {
        return Ok(Some(control));
    }
    let project = load_queue_control_from_db(conn, "project", project_scope_id)?;
    Ok(project.filter(|control| control.effective))
}

/// Resolve durable queue control for one document using the same canonical path
/// identity as the controller actor store.
///
/// Route and start admission both call this helper before creating a new
/// route-owned lifecycle. Keeping the path-to-document-id conversion here
/// prevents either boundary from silently consulting a different queue scope.
pub fn load_effective_queue_control_for_path(
    project_root: &Path,
    file: &Path,
) -> Result<Option<QueueControlStatus>> {
    let conn = open_state_db(project_root)?;
    let canonical = file.canonicalize().unwrap_or_else(|_| file.to_path_buf());
    load_effective_queue_control_from_db(
        &conn,
        &canonical.to_string_lossy(),
        &project_root.to_string_lossy(),
    )
}

pub fn load_admin_operations_from_db(
    conn: &Connection,
    document_id: Option<&str>,
    limit: usize,
) -> Result<Vec<AdminOperationStatus>> {
    let limit = i64::try_from(limit.max(1)).context("admin operation limit too large")?;
    let mut operations = Vec::new();
    if let Some(document_id) = document_id {
        let mut stmt = conn.prepare(
            r#"
            SELECT id, operation_kind, document_id, status, diagnostic_payload, timestamp
            FROM admin_operations
            WHERE document_id = ?1
            ORDER BY id DESC
            LIMIT ?2
            "#,
        )?;
        for row in stmt.query_map(params![document_id, limit], admin_operation_from_row)? {
            operations.push(row?);
        }
    } else {
        let mut stmt = conn.prepare(
            r#"
            SELECT id, operation_kind, document_id, status, diagnostic_payload, timestamp
            FROM admin_operations
            ORDER BY id DESC
            LIMIT ?1
            "#,
        )?;
        for row in stmt.query_map(params![limit], admin_operation_from_row)? {
            operations.push(row?);
        }
    }
    operations.reverse();
    Ok(operations)
}

pub fn load_queue_backpressure_from_db(
    conn: &Connection,
    document_id: &str,
    limit: usize,
) -> Result<Vec<QueueBackpressureStatus>> {
    let limit = i64::try_from(limit.max(1)).context("queue backpressure limit too large")?;
    let mut stmt = conn.prepare(
        r#"
        SELECT
            id,
            document_id,
            generation,
            command_kind,
            capacity_class,
            reason,
            dispatch_receipt_id,
            timestamp
        FROM queue_backpressure
        WHERE document_id = ?1
        ORDER BY id DESC
        LIMIT ?2
        "#,
    )?;
    let mut receipts = Vec::new();
    for row in stmt.query_map(params![document_id, limit], |row| {
        let receipt_id: i64 = row.get("id")?;
        let generation: Option<i64> = row.get("generation")?;
        let dispatch_receipt_id: Option<i64> = row.get("dispatch_receipt_id")?;
        let timestamp: i64 = row.get("timestamp")?;
        Ok(QueueBackpressureStatus {
            receipt_id: sqlite_u64(receipt_id, "queue backpressure receipt id")
                .map_err(|_| rusqlite::Error::InvalidQuery)?,
            document_id: row.get("document_id")?,
            generation: generation
                .map(|generation| sqlite_u64(generation, "queue backpressure generation"))
                .transpose()
                .map_err(|_| rusqlite::Error::InvalidQuery)?,
            command_kind: row.get("command_kind")?,
            capacity_class: row.get("capacity_class")?,
            reason: row.get("reason")?,
            dispatch_receipt_id: dispatch_receipt_id
                .map(|receipt_id| sqlite_u64(receipt_id, "queue backpressure dispatch receipt id"))
                .transpose()
                .map_err(|_| rusqlite::Error::InvalidQuery)?,
            timestamp: sqlite_u64(timestamp, "queue backpressure timestamp")
                .map_err(|_| rusqlite::Error::InvalidQuery)?,
        })
    })? {
        receipts.push(row?);
    }
    receipts.reverse();
    Ok(receipts)
}

fn admin_operation_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<AdminOperationStatus> {
    let receipt_id: i64 = row.get("id")?;
    let timestamp: i64 = row.get("timestamp")?;
    Ok(AdminOperationStatus {
        receipt_id: sqlite_u64(receipt_id, "admin operation receipt id")
            .map_err(|_| rusqlite::Error::InvalidQuery)?,
        operation_kind: row.get("operation_kind")?,
        document_id: row.get("document_id")?,
        status: row.get("status")?,
        diagnostic_payload: row.get("diagnostic_payload")?,
        timestamp: sqlite_u64(timestamp, "admin operation timestamp")
            .map_err(|_| rusqlite::Error::InvalidQuery)?,
    })
}

pub fn load_session_operator_status_from_db(
    conn: &Connection,
    document_id: &str,
) -> Result<SessionOperatorStatus> {
    let record = load_actor_record_from_db(conn, document_id)?;
    let supervisor_lease = match &record {
        Some(record) => load_supervisor_lease_from_db(conn, document_id, record.generation)?,
        None => None,
    };
    Ok(SessionOperatorStatus {
        record,
        transitions: load_actor_transitions_from_db(conn, document_id)?,
        supervisor_lease,
        dispatch_attempts: load_dispatch_attempts_from_db(conn, document_id)?,
        projection_diagnostics: load_projection_diagnostics_from_db(conn, document_id)?,
    })
}

// ---------------------------------------------------------------------------
// State-event ledger reads.
// ---------------------------------------------------------------------------

fn state_event_status_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<StateEventStatus> {
    let sequence: i64 = row.get("id")?;
    let document_version: i64 = row.get("document_version")?;
    let timestamp: i64 = row.get("timestamp")?;
    Ok(StateEventStatus {
        sequence: sqlite_u64(sequence, "state event sequence")
            .map_err(|_| rusqlite::Error::InvalidQuery)?,
        event_id: row.get("event_id")?,
        document_hash: row.get("document_hash")?,
        document_version: sqlite_u64(document_version, "state event document version")
            .map_err(|_| rusqlite::Error::InvalidQuery)?,
        domain: row.get("domain")?,
        fact_type: row.get("fact_type")?,
        payload_json: row.get("payload_json")?,
        timestamp: sqlite_u64(timestamp, "state event timestamp")
            .map_err(|_| rusqlite::Error::InvalidQuery)?,
    })
}

pub fn load_state_events_from_db(
    conn: &Connection,
    document_hash: Option<&str>,
) -> Result<Vec<StateEventStatus>> {
    let mut events = Vec::new();
    if let Some(document_hash) = document_hash {
        let mut stmt = conn.prepare(
            r#"
            SELECT id, event_id, document_hash, document_version, domain, fact_type, payload_json, timestamp
            FROM state_events
            WHERE document_hash = ?1
            ORDER BY id
            "#,
        )?;
        for row in stmt.query_map(params![document_hash], state_event_status_from_row)? {
            events.push(row?);
        }
    } else {
        let mut stmt = conn.prepare(
            r#"
            SELECT id, event_id, document_hash, document_version, domain, fact_type, payload_json, timestamp
            FROM state_events
            ORDER BY id
            "#,
        )?;
        for row in stmt.query_map([], state_event_status_from_row)? {
            events.push(row?);
        }
    }
    Ok(events)
}

/// Every state event committed after `after_sequence` (the `id` of the last
/// row a caller already folded), in commit order.
///
/// SQLite serializes writers and `id` is `AUTOINCREMENT`, so ids become visible
/// in increasing order: a reader that folded every row up to `after_sequence`
/// gets exactly the rows it has not seen. This is the cheap, bounded delta a
/// controller durable reload replays under its ingress lock after loading the
/// bulk of the ledger without it (`#refreshmemlockstall`).
pub fn load_state_events_after_from_db(
    conn: &Connection,
    after_sequence: u64,
) -> Result<Vec<StateEventStatus>> {
    let mut stmt = conn.prepare(
        r#"
        SELECT id, event_id, document_hash, document_version, domain, fact_type, payload_json, timestamp
        FROM state_events
        WHERE id > ?1
        ORDER BY id
        "#,
    )?;
    let after = sqlite_i64(after_sequence, "state event sequence")?;
    let mut events = Vec::new();
    for row in stmt.query_map(params![after], state_event_status_from_row)? {
        events.push(row?);
    }
    Ok(events)
}

/// [`load_state_events_after_from_db`] plus the number of rows the ledger still
/// holds at or below `after_sequence`, read in one snapshot.
///
/// `#ctrlstatecpu`: a reader that keeps the fold of every row up to
/// `after_sequence` can extend it with only the returned delta, but only while
/// nothing rewrote that prefix. Ids are `AUTOINCREMENT`, so no row can appear
/// at or below a visible id later; a retention pass or migration that deleted
/// one shows up as a smaller prefix count, and the caller then replays the
/// whole ledger instead. The total comes from a covering index, so the check
/// costs milliseconds on a ledger whose full replay costs seconds.
pub fn load_state_events_after_with_prefix_count_from_db(
    conn: &Connection,
    after_sequence: u64,
) -> Result<(Vec<StateEventStatus>, u64)> {
    // Two reads, no write: a deferred snapshot transaction is correct here and
    // never upgrades, so it cannot hit the `#sqlitebusyupgrade` failure.
    #[allow(clippy::disallowed_methods)]
    let tx = conn.unchecked_transaction()?;
    let total: i64 = tx.query_row("SELECT COUNT(*) FROM state_events", [], |row| row.get(0))?;
    let events = load_state_events_after_from_db(&tx, after_sequence)?;
    tx.commit()?;
    let total = u64::try_from(total.max(0)).unwrap_or(0);
    let suffix = u64::try_from(events.len()).unwrap_or(u64::MAX);
    Ok((events, total.saturating_sub(suffix)))
}

/// The durable sequence (`state_events.id`) of one event, or `None` when the
/// ledger does not hold it.
///
/// `#retiredhandoffapplyrace`: an `INSERT OR IGNORE` that reports "already
/// present" says nothing about whether the caller's projection folded the row.
/// Comparing this sequence with the high-water of the rows a projection folded
/// does: a row at or below it was folded, a row above it was committed by
/// another writer after the projection was loaded.
pub fn state_event_sequence_in_db(conn: &Connection, event_id: &str) -> Result<Option<u64>> {
    conn.query_row(
        "SELECT id FROM state_events WHERE event_id = ?1",
        [event_id],
        |row| row.get::<_, i64>(0),
    )
    .optional()
    .map(|sequence| sequence.map(|sequence| sequence.max(0) as u64))
    .map_err(Into::into)
}

/// The highest `recycle_epoch` any durable supervisor-recycle fact
/// (`requested`/`started`/`settled`) of `document_hash` carries, or `0`.
///
/// `#orphandrainclearflake`: recycle facts have more than one writer. The
/// controller mints them from its live projection, but install fan-out and
/// `request_recycle_for_doc` append `Requested` straight to `state.db`, at an
/// epoch above the document's ledger high-water, while the controller is
/// running. Until a predecessor-write drain folds that row, the controller's
/// projection does not hold its epoch. A `Started` minted from that lagging
/// read sits below the durable request, and the reducer's epoch fence drops it
/// on the next fold. This read is the floor a minted epoch must clear.
pub fn max_supervisor_recycle_epoch_in_db(conn: &Connection, document_hash: &str) -> Result<u64> {
    conn.query_row(
        "SELECT MAX(CAST(json_extract(payload_json, '$.fact.recycle_epoch') AS INTEGER)) \
         FROM state_events \
         WHERE document_hash = ?1 \
           AND fact_type IN ('supervisor_recycle_requested', 'supervisor_recycle_started', 'supervisor_recycle_settled')",
        [document_hash],
        |row| row.get::<_, Option<i64>>(0),
    )
    .map(|epoch| epoch.unwrap_or(0).max(0) as u64)
    .map_err(Into::into)
}

/// Stable key for the PID-scoped editor registration that owns a replay cursor.
///
/// The decimal PID is terminated by a delimiter, so arbitrary editor ids remain
/// collision-free without constraining their existing wire vocabulary.
pub fn state_event_peer_key(registration_pid: u64, editor_id: &str) -> String {
    format!("pid:{registration_pid}:editor:{editor_id}")
}

/// The highest durable version assigned to `document_hash`.
///
/// This is intentionally distinct from the Lazily projection epoch: retention
/// may remove old ledger rows, while `document_version` never renumbers.
pub fn state_event_document_high_water_in_db(
    conn: &Connection,
    document_hash: &str,
) -> Result<u64> {
    let high_water: i64 = conn.query_row(
        "SELECT COALESCE(MAX(document_version), 0) \
         FROM state_events WHERE document_hash = ?1",
        [document_hash],
        |row| row.get(0),
    )?;
    sqlite_u64(high_water, "state event document high-water")
}

/// Advance one registered editor peer's replay acknowledgement monotonically.
///
/// Future acknowledgements are rejected instead of clamped: accepting a cursor
/// the controller never issued would make delete-below-watermark unsafe.
pub fn record_state_event_peer_ack_in_db(
    conn: &Connection,
    document_hash: &str,
    registration_pid: u64,
    editor_id: &str,
    acked_version: u64,
) -> Result<StateEventPeerAck> {
    anyhow::ensure!(
        !document_hash.is_empty(),
        "state-event peer ack requires a document hash"
    );
    anyhow::ensure!(
        !editor_id.is_empty(),
        "state-event peer ack requires an editor id"
    );
    let high_water = state_event_document_high_water_in_db(conn, document_hash)?;
    anyhow::ensure!(
        acked_version <= high_water,
        "state-event peer ack {acked_version} exceeds document high-water {high_water}"
    );

    let peer_key = state_event_peer_key(registration_pid, editor_id);
    let acknowledged_at_secs = timestamp_secs();
    conn.execute(
        r#"
        INSERT INTO state_event_peer_acks (
            document_hash,
            peer_key,
            registration_pid,
            editor_id,
            acked_version,
            acknowledged_at_secs
        )
        VALUES (?1, ?2, ?3, ?4, ?5, ?6)
        ON CONFLICT(document_hash, peer_key) DO UPDATE SET
            registration_pid = excluded.registration_pid,
            editor_id = excluded.editor_id,
            acked_version = excluded.acked_version,
            acknowledged_at_secs = excluded.acknowledged_at_secs
        WHERE excluded.acked_version > state_event_peer_acks.acked_version
        "#,
        params![
            document_hash,
            peer_key,
            sqlite_i64(registration_pid, "state-event peer pid")?,
            editor_id,
            sqlite_i64(acked_version, "state-event peer ack")?,
            sqlite_i64(acknowledged_at_secs, "state-event peer ack timestamp")?,
        ],
    )?;

    conn.query_row(
        r#"
        SELECT
            document_hash,
            peer_key,
            registration_pid,
            editor_id,
            acked_version,
            acknowledged_at_secs
        FROM state_event_peer_acks
        WHERE document_hash = ?1 AND peer_key = ?2
        "#,
        params![document_hash, peer_key],
        |row| {
            let registration_pid: i64 = row.get(2)?;
            let acked_version: i64 = row.get(4)?;
            let acknowledged_at_secs: i64 = row.get(5)?;
            Ok(StateEventPeerAck {
                document_hash: row.get(0)?,
                peer_key: row.get(1)?,
                registration_pid: sqlite_u64(registration_pid, "state-event peer pid")
                    .map_err(|_| rusqlite::Error::InvalidQuery)?,
                editor_id: row.get(3)?,
                acked_version: sqlite_u64(acked_version, "state-event peer ack")
                    .map_err(|_| rusqlite::Error::InvalidQuery)?,
                acknowledged_at_secs: sqlite_u64(
                    acknowledged_at_secs,
                    "state-event peer ack timestamp",
                )
                .map_err(|_| rusqlite::Error::InvalidQuery)?,
            })
        },
    )
    .context("load recorded state-event peer ack")
}

pub fn load_state_event_peer_acks_from_db(
    conn: &Connection,
    document_hash: &str,
) -> Result<Vec<StateEventPeerAck>> {
    let mut stmt = conn.prepare(
        r#"
        SELECT
            document_hash,
            peer_key,
            registration_pid,
            editor_id,
            acked_version,
            acknowledged_at_secs
        FROM state_event_peer_acks
        WHERE document_hash = ?1
        ORDER BY peer_key
        "#,
    )?;
    let rows = stmt.query_map([document_hash], |row| {
        let registration_pid: i64 = row.get(2)?;
        let acked_version: i64 = row.get(4)?;
        let acknowledged_at_secs: i64 = row.get(5)?;
        Ok(StateEventPeerAck {
            document_hash: row.get(0)?,
            peer_key: row.get(1)?,
            registration_pid: sqlite_u64(registration_pid, "state-event peer pid")
                .map_err(|_| rusqlite::Error::InvalidQuery)?,
            editor_id: row.get(3)?,
            acked_version: sqlite_u64(acked_version, "state-event peer ack")
                .map_err(|_| rusqlite::Error::InvalidQuery)?,
            acknowledged_at_secs: sqlite_u64(
                acknowledged_at_secs,
                "state-event peer ack timestamp",
            )
            .map_err(|_| rusqlite::Error::InvalidQuery)?,
        })
    })?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

/// Prune one document's replay ledger below the minimum acknowledgement held by
/// its exact live PID-scoped editor registrations (`#retentionwatermarklive`).
///
/// The controller-owned liveness projection supplies `live_peers`; SQLite never
/// guesses liveness from a PID alone. An exact live registration without an ack
/// contributes zero and therefore pins pruning. Ack rows absent from the live
/// set are removed in the same transaction before the minimum is computed, so a
/// crashed or replaced editor cannot pin the watermark forever. With no live
/// peers there is no replay watermark and no event is deleted; the existing
/// fact-specific count caps remain the bounded-storage backstop.
///
/// Merge-baseline facts use projection-aware retention. An editor cursor
/// acknowledges delivery, not the durability of the current baseline or the
/// history a conditional Git receipt still needs to resolve.
///
/// Rows with `document_version == MIN(acked_version)` are retained. Besides
/// matching delete-*below* semantics, that preserves the document high-water
/// anchor used to assign the next monotonic version.
pub fn prune_state_events_to_live_peer_watermark_in_db(
    conn: &Connection,
    document_hash: &str,
    live_peers: &[(u64, String)],
) -> Result<StateEventWatermarkRetention> {
    anyhow::ensure!(
        !document_hash.is_empty(),
        "state-event watermark retention requires a document hash"
    );

    let live_peer_keys = live_peers
        .iter()
        .map(|(registration_pid, editor_id)| state_event_peer_key(*registration_pid, editor_id))
        .collect::<BTreeSet<_>>();
    // IMMEDIATE, not DEFERRED: this transaction reads the ack rows and then
    // deletes. A deferred read snapshot cannot be upgraded to a writer once any
    // other connection has committed to the WAL since the snapshot began; SQLite
    // answers that upgrade with SQLITE_BUSY at once, without consulting the busy
    // timeout. Taking the write lock up front lets the connection's busy timeout
    // wait out a concurrent writer instead of silently skipping the eviction.
    let transaction =
        rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)
            .context("begin state-event watermark retention transaction")?;
    let acknowledgements = load_state_event_peer_acks_from_db(&transaction, document_hash)?;
    let mut evicted_peer_rows = 0;
    let mut acked_by_peer = BTreeMap::new();

    for acknowledgement in acknowledgements {
        if live_peer_keys.contains(&acknowledgement.peer_key) {
            acked_by_peer.insert(acknowledgement.peer_key, acknowledgement.acked_version);
            continue;
        }
        evicted_peer_rows += transaction.execute(
            "DELETE FROM state_event_peer_acks \
             WHERE document_hash = ?1 AND peer_key = ?2",
            params![document_hash, acknowledgement.peer_key],
        )?;
    }

    let minimum_acked_version = if live_peer_keys.is_empty() {
        None
    } else {
        live_peer_keys
            .iter()
            .map(|peer_key| acked_by_peer.get(peer_key).copied().unwrap_or(0))
            .min()
    };
    let mut deleted_event_rows = 0;
    if let Some(version) = minimum_acked_version.filter(|version| *version > 0) {
        let version = sqlite_i64(version, "state-event live-peer watermark")?;
        loop {
            let deleted = transaction.execute(
                "DELETE FROM state_events \
                 WHERE rowid IN (\
                     SELECT rowid FROM state_events \
                     WHERE document_hash = ?1 AND document_version < ?2 \
                       AND fact_type NOT IN ('document_baseline_checkpointed', \
                                             'document_baseline_cleared', \
                                             'document_baseline_advanced_from_git') \
                     ORDER BY document_version LIMIT 5000\
                 )",
                params![document_hash, version],
            )?;
            deleted_event_rows += deleted;
            if deleted == 0 {
                break;
            }
        }
    }
    transaction
        .commit()
        .context("commit state-event watermark retention transaction")?;

    Ok(StateEventWatermarkRetention {
        live_peer_count: live_peer_keys.len(),
        evicted_peer_rows,
        minimum_acked_version,
        deleted_event_rows,
    })
}

/// Load the durable facts consumed by cycle closeout and proof projections.
///
/// `document_authority_observed` is high-frequency current-document telemetry;
/// it only updates `DocumentProjection::latest_authority` and cannot affect the
/// closeout/proof fields read by `agent-doc-cycle-state-io`. Excluding it keeps
/// idle supervisor polls proportional to lifecycle facts instead of the age of
/// the authority-observation ledger.
pub fn load_state_events_for_cycle_projection_from_db(
    conn: &Connection,
    document_hash: &str,
) -> Result<Vec<StateEventStatus>> {
    let mut stmt = conn.prepare(
        r#"
        SELECT id, event_id, document_hash, document_version, domain, fact_type, payload_json, timestamp
        FROM state_events
        WHERE document_hash = ?1
          AND fact_type <> 'document_authority_observed'
        ORDER BY id
        "#,
    )?;
    let mut events = Vec::new();
    for row in stmt.query_map(params![document_hash], state_event_status_from_row)? {
        events.push(row?);
    }
    Ok(events)
}

/// Load only the two route facts that project a document's starting-actor
/// timeout record.
///
/// Route readiness checks are frequent and need one small per-document
/// projection. Loading the complete project ledger here makes an idle editor
/// poll replay every document and every payload in `state_events`.
const STARTING_ACTOR_TIMEOUT_EVENTS_QUERY: &str = r#"
    SELECT id, event_id, document_hash, document_version, domain, fact_type, payload_json, timestamp
    FROM state_events INDEXED BY state_events_document_hash_fact_type_id
    WHERE document_hash = ?1
      AND fact_type IN (
          'starting_actor_timeout_recorded',
          'starting_actor_timeout_cleared'
      )
    ORDER BY id
"#;

pub fn load_starting_actor_timeout_events_from_db(
    conn: &Connection,
    document_hash: &str,
) -> Result<Vec<StateEventStatus>> {
    let mut stmt = conn.prepare(STARTING_ACTOR_TIMEOUT_EVENTS_QUERY)?;
    let mut events = Vec::new();
    for row in stmt.query_map(params![document_hash], state_event_status_from_row)? {
        events.push(row?);
    }
    Ok(events)
}

/// Count one document's retained `state_events` rows.
///
/// (`#q-c71d106debc4`, dogfood key histreplay) `event_id` is `UNIQUE`, so this
/// equals `EventLedger::document_epoch` over the same rows (the number of
/// accepted, deduped events targeting the document) without reading or parsing
/// a single `payload_json`. The count is answered from the
/// `(document_hash, id)` index; the supervisor startup-miss and recycle writers
/// used to replay the whole document ledger (live `sdk-dev.md`: 38,776 rows /
/// 139MB) only to take this number for their next event id.
pub fn count_state_events_for_document_in_db(
    conn: &Connection,
    document_hash: &str,
) -> Result<u64> {
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM state_events WHERE document_hash = ?1",
        params![document_hash],
        |row| row.get(0),
    )?;
    Ok(u64::try_from(count).unwrap_or(0))
}

/// Load one document's events of the named fact types, in durable append order.
///
/// (`#q-e9483473162d`, dogfood key preflightlag) A reader whose
/// projection field is written by a known, closed set of facts (the
/// superseding checkpoint/clear pairs) folds exactly those rows. Replaying the
/// whole document ledger for them parsed every `payload_json` the document ever
/// accumulated: live `haiven-dev` `sdk-dev.md` carried 34,988 cycle-projection
/// rows / 137MB, so one `load_document_baseline` cost ~330ms, and preflight +
/// commit call it dozens of times per turn.
///
/// The query uses the `(document_hash, fact_type, id)` index; an empty
/// `fact_types` returns no rows.
pub fn load_state_events_by_fact_types_for_document_from_db(
    conn: &Connection,
    document_hash: &str,
    fact_types: &[&str],
) -> Result<Vec<StateEventStatus>> {
    if fact_types.is_empty() {
        return Ok(Vec::new());
    }
    let placeholders = (0..fact_types.len())
        .map(|index| format!("?{}", index + 2))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "SELECT id, event_id, document_hash, document_version, domain, fact_type, payload_json, timestamp \
         FROM state_events INDEXED BY state_events_document_hash_fact_type_id \
         WHERE document_hash = ?1 AND fact_type IN ({placeholders}) \
         ORDER BY id"
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut values: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(fact_types.len() + 1);
    values.push(&document_hash);
    for fact_type in fact_types {
        values.push(fact_type);
    }
    let mut events = Vec::new();
    for row in stmt.query_map(values.as_slice(), state_event_status_from_row)? {
        events.push(row?);
    }
    Ok(events)
}

/// Facts whose reducer arms write only a projection plane the closeout
/// readers never consult, and which carry the bulk of a document's payload
/// bytes: `visible_write_*` observations write only
/// `DocumentStateProjection::visible_write` (live `sdk-dev.md`: 282 rows /
/// 110MB of full document images), and `document_authority_observed` writes
/// only `DocumentProjection::latest_authority` (see
/// [`load_state_events_for_cycle_projection_from_db`]).
pub const CLOSEOUT_IRRELEVANT_HEAVY_FACT_TYPES: &[&str] = &[
    "document_authority_observed",
    "visible_write_commit_candidate_observed",
    "visible_write_materialized_carry_forward_observed",
];

/// Load one document's events except the named fact types, in append order.
///
/// For a reader that projects closeout fields and cannot name the closed set
/// of facts that write them, but can name heavy facts that provably do not.
pub fn load_state_events_excluding_fact_types_for_document_from_db(
    conn: &Connection,
    document_hash: &str,
    excluded_fact_types: &[&str],
) -> Result<Vec<StateEventStatus>> {
    let placeholders = (0..excluded_fact_types.len())
        .map(|index| format!("?{}", index + 2))
        .collect::<Vec<_>>()
        .join(", ");
    let exclusion = if excluded_fact_types.is_empty() {
        String::new()
    } else {
        format!(" AND fact_type NOT IN ({placeholders})")
    };
    let sql = format!(
        "SELECT id, event_id, document_hash, document_version, domain, fact_type, payload_json, timestamp \
         FROM state_events \
         WHERE document_hash = ?1{exclusion} \
         ORDER BY id"
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut values: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(excluded_fact_types.len() + 1);
    values.push(&document_hash);
    for fact_type in excluded_fact_types {
        values.push(fact_type);
    }
    let mut events = Vec::new();
    for row in stmt.query_map(values.as_slice(), state_event_status_from_row)? {
        events.push(row?);
    }
    Ok(events)
}

/// Load a bounded newest-first window of one durable fact type for a document.
///
/// This is intentionally narrower than projection replay: history-aware
/// recovery needs a few prior content-bearing checkpoints, not every fact the
/// document has accumulated.
pub fn load_recent_state_events_by_fact_type_from_db(
    conn: &Connection,
    document_hash: &str,
    fact_type: &str,
    limit: usize,
) -> Result<Vec<StateEventStatus>> {
    let limit = i64::try_from(limit.max(1)).context("state event history limit too large")?;
    let mut stmt = conn.prepare(
        r#"
            SELECT id, event_id, document_hash, document_version, domain, fact_type, payload_json, timestamp
        FROM state_events
        WHERE document_hash = ?1
          AND fact_type = ?2
        ORDER BY id DESC
        LIMIT ?3
        "#,
    )?;
    let mut events = Vec::new();
    for row in stmt.query_map(
        params![document_hash, fact_type, limit],
        state_event_status_from_row,
    )? {
        events.push(row?);
    }
    Ok(events)
}

/// Load one typed fact stream across documents in durable event order.
///
/// Cross-document projections such as session-identity ownership must preserve
/// the controller's global append order; querying each document separately
/// would discard the ordering fact that resolves a collision.
pub fn load_state_events_by_fact_type_from_db(
    conn: &Connection,
    fact_type: &str,
) -> Result<Vec<StateEventStatus>> {
    let mut stmt = conn.prepare(
        r#"
        SELECT id, event_id, document_hash, document_version, domain, fact_type, payload_json, timestamp
        FROM state_events
        WHERE fact_type = ?1
        ORDER BY id
        "#,
    )?;
    let mut events = Vec::new();
    for row in stmt.query_map(params![fact_type], state_event_status_from_row)? {
        events.push(row?);
    }
    Ok(events)
}

/// Durable hydration frontier for detached editor-view ownership (GH #218).
///
/// `editor_view_binding_observed` is a complete superseding snapshot. Return
/// exactly the newest *accepted* row per document, in durable append order, so
/// startup can hydrate every exclusion before accepting a main-layout
/// publication without replaying dead binding history. A stale receipt may be
/// durably appended, so row order alone is not a safe lifecycle fence.
pub const EDITOR_VIEW_BINDING_FACT_TYPE: &str = "editor_view_binding_observed";

pub fn load_latest_editor_view_bindings_from_db(
    conn: &Connection,
) -> Result<Vec<StateEventStatus>> {
    latest_editor_view_bindings(load_state_events_by_fact_type_from_db(
        conn,
        EDITOR_VIEW_BINDING_FACT_TYPE,
    )?)
}

fn latest_editor_view_bindings(events: Vec<StateEventStatus>) -> Result<Vec<StateEventStatus>> {
    let mut latest: BTreeMap<String, (EditorViewBindingProjection, StateEventStatus)> =
        BTreeMap::new();
    for status in events {
        let event: BackboneStateEvent = serde_json::from_str(&status.payload_json)
            .with_context(|| format!("invalid {} payload", EDITOR_VIEW_BINDING_FACT_TYPE))?;
        let StateFact::EditorViewBindingObserved {
            document_hash,
            canonical_path,
            binding_epoch,
            state,
        } = event.fact
        else {
            anyhow::bail!(
                "{} row {} decoded as another fact",
                EDITOR_VIEW_BINDING_FACT_TYPE,
                status.sequence
            );
        };
        if document_hash != status.document_hash || event.event_id != status.event_id {
            anyhow::bail!(
                "{} row {} has mismatched envelope identity",
                EDITOR_VIEW_BINDING_FACT_TYPE,
                status.sequence
            );
        }
        let accept = latest
            .get(&document_hash)
            .is_none_or(|(current, _)| current.accepts(binding_epoch, &state));
        if accept {
            latest.insert(
                document_hash,
                (
                    EditorViewBindingProjection {
                        canonical_path,
                        binding_epoch,
                        state,
                    },
                    status,
                ),
            );
        }
    }
    let mut events = latest
        .into_values()
        .map(|(_, event)| event)
        .collect::<Vec<_>>();
    events.sort_by_key(|event| event.sequence);
    Ok(events)
}

fn prune_editor_view_binding_facts(conn: &Connection) -> Result<()> {
    let events = load_state_events_by_fact_type_from_db(conn, EDITOR_VIEW_BINDING_FACT_TYPE)?;
    let retained = latest_editor_view_bindings(events.clone())?
        .into_iter()
        .map(|event| event.sequence)
        .collect::<BTreeSet<_>>();
    let rowids = events
        .into_iter()
        .filter(|event| !retained.contains(&event.sequence))
        .map(|event| {
            i64::try_from(event.sequence).context("editor view event sequence exceeds SQLite i64")
        })
        .collect::<Result<Vec<_>>>()?;
    for rowids in rowids.chunks(2_000) {
        let tx = crate::immediate_transaction_unchecked(conn)?;
        {
            let mut statement = tx.prepare_cached("DELETE FROM state_events WHERE rowid = ?1")?;
            for rowid in rowids {
                statement.execute([rowid])?;
            }
        }
        tx.commit()?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Actor writes.
// ---------------------------------------------------------------------------

pub fn insert_actor_transition(
    conn: &Connection,
    previous: Option<&ActorRecord>,
    record: &ActorRecord,
) -> Result<i64> {
    conn.execute(
        r#"
        INSERT INTO actor_transitions (
            document_id,
            prior_generation,
            new_generation,
            caller,
            reason,
            old_pane,
            new_pane,
            old_window,
            new_window,
            timestamp
        )
        VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
        "#,
        params![
            record.document_id,
            sqlite_i64(record.last_transition.prior_generation, "prior_generation")?,
            sqlite_i64(record.last_transition.new_generation, "new_generation")?,
            record.last_transition.caller,
            record.last_transition.reason,
            previous.map(|prior| prior.pane_id.as_str()),
            record.pane_id,
            previous.map(|prior| prior.window_id.as_str()),
            record.window_id,
            sqlite_i64(record.last_transition.timestamp, "transition timestamp")?,
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

/// Upsert the authoritative `documents` row for an actor.
///
/// `launch_mode` and `controller_epoch` are the lifted orchestration tendril:
/// the orchestration caller computes them from `read_bootstrap` (launch mode
/// short string + bootstrap epoch) and passes them in. Pass `None`/`None` when
/// no bootstrap state is available.
pub fn upsert_actor_document(
    conn: &Connection,
    record: &ActorRecord,
    transition_id: i64,
    launch_mode: Option<String>,
    controller_epoch: Option<i64>,
) -> Result<()> {
    conn.execute(
        r#"
        INSERT INTO documents (
            document_id,
            canonical_path,
            session_id,
            generation,
            pane_id,
            window_id,
            harness_id,
            actor_state,
            launch_mode,
            controller_epoch,
            last_transition_id
        )
        VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
        ON CONFLICT(document_id) DO UPDATE SET
            canonical_path = excluded.canonical_path,
            session_id = excluded.session_id,
            generation = excluded.generation,
            pane_id = excluded.pane_id,
            window_id = excluded.window_id,
            harness_id = excluded.harness_id,
            actor_state = excluded.actor_state,
            launch_mode = excluded.launch_mode,
            controller_epoch = excluded.controller_epoch,
            last_transition_id = excluded.last_transition_id,
            window_transition_id = NULL
        "#,
        params![
            record.document_id,
            record.document_id,
            record.session_id,
            sqlite_i64(record.generation, "generation")?,
            record.pane_id,
            record.window_id,
            record.harness,
            record.state.as_str(),
            launch_mode,
            controller_epoch,
            transition_id,
        ],
    )?;
    Ok(())
}

pub fn upsert_supervisor_lease_in_db(
    conn: &Connection,
    record: &ActorRecord,
    supervisor_pid: Option<u32>,
    supervisor_socket: Option<&str>,
    runtime_state: &str,
) -> Result<()> {
    conn.execute(
        r#"
        INSERT INTO supervisor_leases (
            document_id,
            generation,
            supervisor_pid,
            supervisor_socket,
            last_heartbeat,
            runtime_state
        )
        VALUES (?1, ?2, ?3, ?4, ?5, ?6)
        ON CONFLICT(document_id, generation) DO UPDATE SET
            supervisor_pid = COALESCE(excluded.supervisor_pid, supervisor_leases.supervisor_pid),
            supervisor_socket = COALESCE(excluded.supervisor_socket, supervisor_leases.supervisor_socket),
            last_heartbeat = excluded.last_heartbeat,
            runtime_state = excluded.runtime_state
        "#,
        params![
            record.document_id,
            sqlite_i64(record.generation, "generation")?,
            supervisor_pid.map(i64::from),
            supervisor_socket,
            sqlite_i64(timestamp_secs(), "supervisor heartbeat timestamp")?,
            runtime_state,
        ],
    )?;
    Ok(())
}

const INSERT_STATE_EVENT_SQL: &str = r#"
        INSERT OR IGNORE INTO state_events (
            event_id,
            document_hash,
            domain,
            fact_type,
            payload_json,
            timestamp,
            document_version
        )
        VALUES (?1, ?2, ?3, ?4, ?5, ?6, (
            SELECT COALESCE(MAX(existing.document_version), 0) + 1
            FROM state_events existing
            WHERE existing.document_hash = ?2
        ))
        "#;

pub fn insert_state_event_in_db(conn: &Connection, event: &StateEventInsert<'_>) -> Result<bool> {
    // `document_version` (`#retentionversion`) is assigned inside the same
    // statement as the insert. SQLite serializes writers, so the `MAX(..) + 1`
    // subquery and the insert cannot interleave with another connection's
    // append — there is no read-modify-write window to lose. It is deliberately
    // NOT a UNIQUE constraint: `INSERT OR IGNORE` targets the `event_id`
    // uniqueness, and a second unique index here could silently drop a
    // legitimate event instead of the intended duplicate.
    let changed = conn.execute(
        INSERT_STATE_EVENT_SQL,
        params![
            event.event_id,
            event.document_hash,
            event.domain,
            event.fact_type,
            event.payload_json,
            sqlite_i64(timestamp_secs(), "state event timestamp")?,
        ],
    )?;
    Ok(changed > 0)
}

/// Append terminal closeout facts only if cycle, actor binding, and inactive
/// turn status still match one observation (`#implementlazilyowned`).
///
/// This is one `lazily::EffectCasCore` epoch over the
/// [`crate::ledger_cas::TerminalTurnLedgerAppend`] adapter: the comparison and
/// the inserts share a single `BEGIN IMMEDIATE` transaction, so actor/turn
/// writers either land first (and supersede the append, writing nothing) or
/// wait until the terminal transition commits.
pub fn insert_state_events_if_terminal_turn_fence_in_db(
    conn: &mut Connection,
    fence: &TerminalTurnFenceCheck<'_>,
    events: &[StateEventInsert<'_>],
) -> Result<FencedStateEventInsert> {
    crate::ledger_cas::append_if_terminal_turn(conn, fence, events)
}

/// Rekey one document's typed state history after a path rename.
///
/// This is a cold-start schema transaction, not a compatibility read path.
/// Every serialized fact is rewritten together with its indexed
/// `document_hash`; filesystem crash projections are deliberately outside this
/// operation and are never consulted.
pub fn rekey_document_state_in_db(
    conn: &Connection,
    old_document_hash: &str,
    new_document_hash: &str,
) -> Result<DocumentStateRekeyReport> {
    rekey_document_state_in_db_with_policy(conn, old_document_hash, new_document_hash, false, None)
}

/// Merge one path lineage into another after an observed filesystem rename.
///
/// Unlike [`rekey_document_state_in_db`], this accepts rows already written
/// under the destination hash. That shape is expected when a VFS rename races
/// preflight: the new-path actor may append a fact before the retained rename
/// projection reaches the controller. The filesystem transition/session UUID
/// is the caller's proof that both hashes are one logical document.
///
/// Replay ordering remains the stable row `id`. Versions are reassigned on the
/// merged lineage and acknowledgements for both path identities are retired so
/// no peer can skip a row solely because it acknowledged the pre-rename
/// numbering.
pub fn merge_document_state_for_path_transition_in_db(
    conn: &Connection,
    old_document_hash: &str,
    new_document_hash: &str,
    old_canonical_path: &str,
    new_canonical_path: &str,
) -> Result<DocumentStateRekeyReport> {
    rekey_document_state_in_db_with_policy(
        conn,
        old_document_hash,
        new_document_hash,
        true,
        Some((old_canonical_path, new_canonical_path)),
    )
}

fn rekey_document_state_in_db_with_policy(
    conn: &Connection,
    old_document_hash: &str,
    new_document_hash: &str,
    allow_destination_history: bool,
    canonical_path_transition: Option<(&str, &str)>,
) -> Result<DocumentStateRekeyReport> {
    if old_document_hash == new_document_hash {
        return Ok(DocumentStateRekeyReport::default());
    }

    // `#sqlitebusyupgrade`: probes and loads the events before rewriting them.
    let tx = crate::immediate_transaction_unchecked(conn).context("begin document state rekey")?;
    let destination_event_count: i64 = tx
        .query_row(
            "SELECT COUNT(*) FROM state_events WHERE document_hash = ?1",
            [new_document_hash],
            |row| row.get(0),
        )
        .context("probe destination document state")?;
    if !allow_destination_history {
        anyhow::ensure!(
            destination_event_count == 0,
            "cannot rekey document state: destination hash already has {destination_event_count} event(s)"
        );
    }

    let event_payloads = {
        let mut statement = tx
            .prepare(
                "SELECT id, event_id, payload_json
                 FROM state_events
                 WHERE document_hash = ?1
                 ORDER BY id",
            )
            .context("prepare document state rekey scan")?;
        statement
            .query_map([old_document_hash], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .context("scan document state for rekey")?
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("collect document state for rekey")?
    };

    for (row_id, event_id, payload_json) in &event_payloads {
        let mut payload: serde_json::Value = serde_json::from_str(payload_json)
            .with_context(|| format!("parse state event {event_id} during document rekey"))?;
        let embedded_hash = payload
            .pointer_mut("/fact/document_hash")
            .with_context(|| {
                format!("state event {event_id} has no fact.document_hash during document rekey")
            })?;
        anyhow::ensure!(
            embedded_hash.as_str() == Some(old_document_hash),
            "state event {event_id} indexed under {old_document_hash} embeds a different document hash"
        );
        *embedded_hash = serde_json::Value::String(new_document_hash.to_string());
        let rewritten = serde_json::to_string(&payload)
            .with_context(|| format!("serialize rekeyed state event {event_id}"))?;
        let changed = tx
            .execute(
                "UPDATE state_events
                 SET document_hash = ?1, payload_json = ?2
                 WHERE id = ?3 AND document_hash = ?4",
                params![new_document_hash, rewritten, row_id, old_document_hash],
            )
            .with_context(|| format!("rekey state event {event_id}"))?;
        anyhow::ensure!(
            changed == 1,
            "state event {event_id} changed concurrently during document rekey"
        );
    }

    // A previous binary could rekey the indexed/embedded document hash while
    // leaving the session-identity fact's canonical path behind. Scan the
    // destination lineage after the hash move so both a fresh rename and an
    // idempotent retry heal that partially converged state.
    if let Some((old_path, new_path)) = canonical_path_transition {
        let destination_payloads = {
            let mut statement = tx
                .prepare(
                    "SELECT id, event_id, payload_json
                     FROM state_events
                     WHERE document_hash = ?1
                     ORDER BY id",
                )
                .context("prepare destination identity path repair scan")?;
            statement
                .query_map([new_document_hash], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                })
                .context("scan destination identity paths")?
                .collect::<rusqlite::Result<Vec<_>>>()
                .context("collect destination identity paths")?
        };
        for (row_id, event_id, payload_json) in destination_payloads {
            let mut payload: serde_json::Value = serde_json::from_str(&payload_json)
                .with_context(|| format!("parse state event {event_id} during path repair"))?;
            if payload
                .pointer("/fact/type")
                .and_then(serde_json::Value::as_str)
                != Some("document_session_identity_observed")
                || payload
                    .pointer("/fact/canonical_path")
                    .and_then(serde_json::Value::as_str)
                    != Some(old_path)
            {
                continue;
            }
            let embedded_path = payload
                .pointer_mut("/fact/canonical_path")
                .expect("identity observation path was just matched");
            *embedded_path = serde_json::Value::String(new_path.to_string());
            let rewritten = serde_json::to_string(&payload)
                .with_context(|| format!("serialize repaired identity event {event_id}"))?;
            let changed = tx
                .execute(
                    "UPDATE state_events
                     SET payload_json = ?1
                     WHERE id = ?2 AND document_hash = ?3",
                    params![rewritten, row_id, new_document_hash],
                )
                .with_context(|| format!("repair identity path in state event {event_id}"))?;
            anyhow::ensure!(
                changed == 1,
                "state event {event_id} changed concurrently during identity path repair"
            );
        }
    }

    if allow_destination_history && !event_payloads.is_empty() {
        let merged_rows = {
            let mut statement = tx
                .prepare(
                    "SELECT id
                     FROM state_events
                     WHERE document_hash = ?1
                     ORDER BY id",
                )
                .context("prepare merged document version scan")?;
            statement
                .query_map([new_document_hash], |row| row.get::<_, i64>(0))
                .context("scan merged document versions")?
                .collect::<rusqlite::Result<Vec<_>>>()
                .context("collect merged document versions")?
        };
        for (offset, row_id) in merged_rows.into_iter().enumerate() {
            let version = u64::try_from(offset.saturating_add(1))
                .context("merged document version exceeds u64")?;
            tx.execute(
                "UPDATE state_events SET document_version = ?1 WHERE id = ?2",
                params![sqlite_i64(version, "merged document version")?, row_id],
            )
            .context("renumber merged document state")?;
        }
    }

    let peer_acknowledgements_retired = tx
        .execute(
            "DELETE FROM state_event_peer_acks
             WHERE document_hash = ?1 OR document_hash = ?2",
            params![old_document_hash, new_document_hash],
        )
        .context("retire path-transition state event acknowledgements")?;
    tx.commit().context("commit document state rekey")?;
    Ok(DocumentStateRekeyReport {
        state_events_rekeyed: event_payloads.len(),
        peer_acknowledgements_retired,
    })
}

/// `#qflood`: is a dispatch already in flight (accepted, not yet consumed) for this
/// document at `generation`? Mirrors the open-dispatch shape the restart reconciler
/// keys on. An open dispatch means the current turn already has work queued/running,
/// so an auto re-fire would only pile a redundant trigger into the busy pane.
pub fn has_open_in_flight_dispatch(
    conn: &Connection,
    document_id: &str,
    generation: u64,
) -> Result<bool> {
    let count: i64 = conn.query_row(
        r#"
        SELECT COUNT(*)
        FROM dispatch_attempts
        WHERE document_id = ?1
          AND generation = ?2
          AND failed_stage IS NULL
          AND COALESCE(result_status, '') IN ('accepted', 'queued', 'running')
          AND dispatch_start_proven = 0
        "#,
        params![document_id, generation as i64],
        |row| row.get(0),
    )?;
    Ok(count > 0)
}

/// Latest unfailed dispatch's `accepted_stage` for this document generation.
///
/// `#steercoalesce` uses this to see whether a live-turn operator reopen is
/// already pending as steering. Failed rows (including a coalesced audit row)
/// do not hide that receipt, and a later real dispatch replaces it.
pub fn latest_unfailed_dispatch_accepted_stage(
    conn: &Connection,
    document_id: &str,
    generation: u64,
) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            r#"
            SELECT accepted_stage
            FROM dispatch_attempts
            WHERE document_id = ?1
              AND generation = ?2
              AND failed_stage IS NULL
            ORDER BY id DESC
            LIMIT 1
            "#,
            params![document_id, generation as i64],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()
        .context("read latest unfailed dispatch accepted stage")?
        .flatten())
}

/// How long a dispatch whose turn was never observed running may pin the
/// project-wide controller recycle gate. The receipt remains in SQLite so a
/// new controller can observe its later start or its terminal outcome.
pub const OPEN_DISPATCH_IN_FLIGHT_HORIZON_SECS: i64 = 30 * 60;

/// An observed running dispatch pins the recycle gate until an authoritative
/// terminal event. Other unproven receipts pin it for the pre-start horizon.
pub fn has_any_open_in_flight_dispatch(conn: &Connection) -> Result<bool> {
    has_any_open_in_flight_dispatch_as_of(conn, timestamp_secs() as i64)
}

/// [`has_any_open_in_flight_dispatch`] with an injectable clock so the staleness
/// horizon is testable without sleeping.
pub fn has_any_open_in_flight_dispatch_as_of(conn: &Connection, now_secs: i64) -> Result<bool> {
    let count: i64 = conn.query_row(
        r#"
        SELECT COUNT(*)
        FROM dispatch_attempts
        WHERE failed_stage IS NULL
          AND COALESCE(result_status, '') IN ('accepted', 'queued', 'running')
          AND dispatch_start_proven = 0
          AND (result_status = 'running' OR timestamp > ?1)
        "#,
        params![now_secs - OPEN_DISPATCH_IN_FLIGHT_HORIZON_SECS],
        |row| row.get(0),
    )?;
    Ok(count > 0)
}

/// How long a dispatch whose turn was never observed to start may still be treated
/// as pre-turn rather than consumed (`#idledispatchstack`).
///
/// A trigger that has been transport-submitted into a pane does NOT start its turn
/// immediately: the harness runs admission first (agent-doc's own `UserPromptSubmit`
/// preflight hook is a measured 15-18s, and Claude Code's default hook timeout is
/// 30s), so the actor projects `Ready` for that whole pre-turn window. Live repro
/// 2026-09-12 on `src/haiven-dev/tasks/fpe.md`: dispatch opened 02:08:33, trigger
/// submitted 02:08:35, actor still idle at 02:09:06 — **33s** — which released the
/// receipt, then the turn finally went busy at 02:09:07 and a duplicate dispatch was
/// admitted at 02:09:12. So the window has to exceed the whole admission budget;
/// this sits above both measurements and far below
/// [`OPEN_DISPATCH_IN_FLIGHT_HORIZON_SECS`], which remains the leak bound.
pub const DISPATCH_PRE_TURN_GRACE_SECS: i64 = 120;

/// `#idledispatchstack`: record that the turn for this document's open dispatches has
/// actually STARTED. Called when the actor transitions to `Busy`, and from the
/// arriving turn's own preflight.
///
/// This is the observation that `dispatch_start_proven` is named for. Before it
/// existed, [`mark_open_dispatches_consumed`] inferred the start from an idle actor,
/// which cannot distinguish "the turn finished" from "the turn has not begun".
/// Promoting the row to `running` makes the distinction durable; `running` is already
/// inside the open-set predicate, so the coalescing and recycle gates see no change.
/// Returns the number of receipts promoted.
///
/// `#dispatchreceiptperturn`: **one turn promotes one receipt.** Two receipts can
/// legitimately be open at once — an operator reopen deliberately bypasses in-flight
/// coalescing — and promoting every open row let a single observed turn vouch for a
/// trigger still sitting unsubmitted in the composer. The receipt a turn belongs to is
/// the oldest open one, because a stacked composer runs its entries in submission
/// order.
///
/// The `NOT EXISTS` guard is what keeps this idempotent, and it is load-bearing rather
/// than defensive. TWO edges promote for the same turn — the `caller=dispatch` `Busy`
/// transition and `mark_dispatch_turn_started_for_file` from preflight — and under the
/// old promote-every-row rule the second was a natural no-op because the first left
/// nothing in `accepted`/`queued`. Narrowed to one row, the second edge would instead
/// promote the NEXT receipt and claim a turn that has not started. A document's actor
/// runs one turn at a time, so an unconsumed `running` receipt means this turn is
/// already accounted for.
///
/// `#clearqueuedliveturn`: operator command receipts (`session_clear`,
/// `session_restart`, ...) share this table but are never a dispatched turn.
/// Promoting the oldest open row let a turn's preflight promote an earlier
/// Clear press's `session_clear` receipt instead of its own dispatch, leaving
/// that dispatch `accepted` for the next turn to claim.
pub fn mark_open_dispatches_turn_started(conn: &Connection, document_id: &str) -> Result<usize> {
    let promoted = conn.execute(
        r#"
        UPDATE dispatch_attempts
        SET result_status = 'running'
        WHERE id = (
            SELECT id
            FROM dispatch_attempts
            WHERE document_id = ?1
              AND failed_stage IS NULL
              AND COALESCE(result_status, '') IN ('accepted', 'queued')
              AND dispatch_start_proven = 0
              AND command_kind NOT LIKE 'session\_%' ESCAPE '\'
            ORDER BY timestamp ASC, id ASC
            LIMIT 1
          )
          AND NOT EXISTS (
            SELECT 1
            FROM dispatch_attempts
            WHERE document_id = ?1
              AND failed_stage IS NULL
              AND COALESCE(result_status, '') = 'running'
              AND dispatch_start_proven = 0
          )
        "#,
        params![document_id],
    )?;
    Ok(promoted)
}

/// GH #232: is a dispatched turn for this document observed
/// RUNNING right now? True only for a receipt promoted to `running` by
/// [`mark_open_dispatches_turn_started`] (the `caller=dispatch` `Busy` edge or the
/// turn's own preflight) and not yet settled by a `Ready` transition — positive
/// evidence that the harness is executing this document's turn, independent of pane redraws and elapsed time.
pub fn has_running_dispatch_turn_as_of(
    conn: &Connection,
    document_id: &str,
    _now_secs: i64,
) -> Result<bool> {
    let count: i64 = conn.query_row(
        r#"
        SELECT COUNT(*)
        FROM dispatch_attempts
        WHERE document_id = ?1
          AND failed_stage IS NULL
          AND COALESCE(result_status, '') = 'running'
          AND dispatch_start_proven = 0
        "#,
        params![document_id],
        |row| row.get(0),
    )?;
    Ok(count > 0)
}

/// `#clearqueuedliveturn`: is a dispatch for this document ACCEPTED but its turn
/// not yet started? True for an `accepted`/`queued` receipt inside
/// [`DISPATCH_PRE_TURN_GRACE_SECS`] — Run Agent Doc was accepted, and the
/// trigger is being submitted or is still passing its `UserPromptSubmit` hooks.
/// A clear typed into the pane in that window races the trigger, so the
/// operator-clear guard queues it behind the dispatched turn instead. Operator
/// commands (`session_*` receipts, e.g. `session_clear` itself) are not
/// dispatches. Bounded by the pre-turn grace so a lost trigger cannot pin it.
pub fn has_pending_dispatch_turn_as_of(
    conn: &Connection,
    document_id: &str,
    now_secs: i64,
) -> Result<bool> {
    let count: i64 = conn.query_row(
        r#"
        SELECT COUNT(*)
        FROM dispatch_attempts
        WHERE document_id = ?1
          AND failed_stage IS NULL
          AND COALESCE(result_status, '') IN ('accepted', 'queued')
          AND dispatch_start_proven = 0
          AND command_kind NOT LIKE 'session\_%' ESCAPE '\'
          AND timestamp > ?2
        "#,
        params![document_id, now_secs - DISPATCH_PRE_TURN_GRACE_SECS],
        |row| row.get(0),
    )?;
    Ok(count > 0)
}

/// `#clearqueuedciflake`: which dispatch receipt proves this document's turn
/// live or about to start, read as ONE snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenDispatchTurn {
    /// A `running` receipt: [`has_running_dispatch_turn_as_of`].
    Running,
    /// An `accepted`/`queued` receipt whose turn has not started:
    /// [`has_pending_dispatch_turn_as_of`].
    Pending,
}

/// `#clearqueuedciflake`: [`has_running_dispatch_turn_as_of`] OR
/// [`has_pending_dispatch_turn_as_of`], answered by one statement. A started
/// turn's preflight promotes its receipt `accepted` -> `running`
/// ([`mark_open_dispatches_turn_started`]) in one UPDATE; asked as two separate
/// reads, that promotion landing between them reads as neither, and an
/// operator clear waiting on the receipt was typed into the turn that had just
/// started (main CI 40485993738). `Running` wins when both match.
pub fn open_dispatch_turn_as_of(
    conn: &Connection,
    document_id: &str,
    now_secs: i64,
) -> Result<Option<OpenDispatchTurn>> {
    let (running, pending): (i64, i64) = conn.query_row(
        r#"
        SELECT
          COALESCE(SUM(
            COALESCE(result_status, '') = 'running'
          ), 0),
          COALESCE(SUM(
            COALESCE(result_status, '') IN ('accepted', 'queued')
            AND command_kind NOT LIKE 'session\_%' ESCAPE '\'
            AND timestamp > ?2
          ), 0)
        FROM dispatch_attempts
        WHERE document_id = ?1
          AND failed_stage IS NULL
          AND dispatch_start_proven = 0
        "#,
        params![document_id, now_secs - DISPATCH_PRE_TURN_GRACE_SECS],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok(if running > 0 {
        Some(OpenDispatchTurn::Running)
    } else if pending > 0 {
        Some(OpenDispatchTurn::Pending)
    } else {
        None
    })
}

/// `#clearqueuedliveturn`: does this document have an open (accepted, queued or
/// running, unsettled) dispatch accepted AFTER `after_secs` and at or before
/// `at_or_before_secs`? A deferred operator clear asks this when a newer prompt
/// appears on its pane: a dispatch the operator started BEFORE pressing Clear
/// (Run Agent Doc, then Clear) but after the clear's own turn started is not
/// "a newer prompt that continued the conversation" — the clear belongs after
/// that turn. The lower bound excludes the clear's own turn's dispatch.
/// Operator command receipts (`session_*`) are not dispatches. Bounded by
/// [`OPEN_DISPATCH_IN_FLIGHT_HORIZON_SECS`].
pub fn has_open_dispatch_accepted_between(
    conn: &Connection,
    document_id: &str,
    after_secs: i64,
    at_or_before_secs: i64,
    now_secs: i64,
) -> Result<bool> {
    let count: i64 = conn.query_row(
        r#"
        SELECT COUNT(*)
        FROM dispatch_attempts
        WHERE document_id = ?1
          AND failed_stage IS NULL
          AND COALESCE(result_status, '') IN ('accepted', 'queued', 'running')
          AND dispatch_start_proven = 0
          AND command_kind NOT LIKE 'session\_%' ESCAPE '\'
          AND timestamp > ?2
          AND timestamp <= ?3
          AND (result_status = 'running' OR timestamp > ?4)
        "#,
        params![
            document_id,
            after_secs,
            at_or_before_secs,
            now_secs - OPEN_DISPATCH_IN_FLIGHT_HORIZON_SECS
        ],
        |row| row.get(0),
    )?;
    Ok(count > 0)
}

/// `#clearqueuedliveturn`: when the oldest dispatch that currently proves a
/// turn live or pending was accepted — a `running` receipt inside the in-flight
/// horizon or an `accepted`/`queued` one inside the pre-turn grace. Operator
/// feedback for a queued clear cites its age, so a receipt that has outlived
/// its turn is visible instead of silently holding every press.
pub fn oldest_open_dispatch_turn_at(
    conn: &Connection,
    document_id: &str,
    now_secs: i64,
) -> Result<Option<i64>> {
    Ok(conn.query_row(
        r#"
        SELECT MIN(timestamp)
        FROM dispatch_attempts
        WHERE document_id = ?1
          AND failed_stage IS NULL
          AND dispatch_start_proven = 0
          AND command_kind NOT LIKE 'session\_%' ESCAPE '\'
          AND (
            (COALESCE(result_status, '') = 'running' AND timestamp > ?2)
            OR (COALESCE(result_status, '') IN ('accepted', 'queued') AND timestamp > ?3)
          )
        "#,
        params![
            document_id,
            now_secs - OPEN_DISPATCH_IN_FLIGHT_HORIZON_SECS,
            now_secs - DISPATCH_PRE_TURN_GRACE_SECS
        ],
        |row| row.get::<_, Option<i64>>(0),
    )?)
}

/// `#sdkclearwedge`: settle the `running` receipts whose turn the harness proved
/// ended without a `Ready` transition — an operator interrupt or a prompt
/// abandoned before it was persisted retires the turn-active lease, but a
/// route dispatch never moves the actor, so its receipt (promoted to `running`
/// by the turn's own preflight) would otherwise read as a live turn
/// ([`has_running_dispatch_turn_as_of`]) for the whole in-flight horizon and
/// keep refusing operator clears. Only receipts dispatched at or before
/// `turn_started_at` (the retired lease's heartbeat) are settled: a newer
/// dispatch belongs to a newer turn. Returns the number settled.
pub fn settle_running_dispatch_turns_started_at_or_before(
    conn: &Connection,
    document_id: &str,
    turn_started_at: i64,
) -> Result<usize> {
    let settled = conn.execute(
        r#"
        UPDATE dispatch_attempts
        SET dispatch_start_proven = 1
        WHERE document_id = ?1
          AND failed_stage IS NULL
          AND COALESCE(result_status, '') = 'running'
          AND dispatch_start_proven = 0
          AND timestamp <= ?2
        "#,
        params![document_id, turn_started_at],
    )?;
    Ok(settled)
}

/// `#codexclearwedge`: settle the dispatch receipt of a turn the harness proved
/// ended without a `Ready` transition (interrupt, abandoned or withdrawn
/// prompt), bounded by `turn_started_at` (the retired lease's
/// `UserPromptSubmit` heartbeat).
///
/// The `running` receipts go first
/// ([`settle_running_dispatch_turns_started_at_or_before`]). When none was
/// promoted, the turn ended before its preflight ran: Claude Code runs
/// preflight inside `UserPromptSubmit`, but a Codex turn runs it from the
/// model's first tool call, so an operator Ctrl+C one second after the prompt
/// landed (live 2026-10-12, `tasks/software/lazily.md` pane %121) left the
/// receipt `accepted`. That receipt kept the `dispatch_turn_pending` evidence
/// live for the whole [`DISPATCH_PRE_TURN_GRACE_SECS`], so every Clear press
/// re-queued behind a turn that was already over and the clear only ran when
/// the grace expired. The lease proves that turn started, so its receipt is
/// settled here: exactly ONE (`#dispatchreceiptperturn`), the oldest open
/// non-operator receipt accepted at or before the lease. A second stacked
/// trigger, or one accepted after the lease, belongs to a later turn and is
/// untouched. Returns the number settled.
pub fn settle_harness_ended_dispatch_turn_at_or_before(
    conn: &Connection,
    document_id: &str,
    turn_started_at: i64,
) -> Result<usize> {
    let running =
        settle_running_dispatch_turns_started_at_or_before(conn, document_id, turn_started_at)?;
    if running > 0 {
        return Ok(running);
    }
    let pending = conn.execute(
        r#"
        UPDATE dispatch_attempts
        SET dispatch_start_proven = 1
        WHERE id = (
            SELECT id
            FROM dispatch_attempts
            WHERE document_id = ?1
              AND failed_stage IS NULL
              AND COALESCE(result_status, '') IN ('accepted', 'queued')
              AND dispatch_start_proven = 0
              AND command_kind NOT LIKE 'session\_%' ESCAPE '\'
              AND timestamp <= ?2
            ORDER BY timestamp ASC, id ASC
            LIMIT 1
          )
        "#,
        params![document_id, turn_started_at],
    )?;
    Ok(pending)
}

/// GH #317: settle the dispatch receipt whose
/// trigger agent-doc withdrew from the harness composer before it was ever
/// submitted as a turn.
///
/// Live 2026-10-20 (agent-loop, pane %50, Claude Code): Run Agent Doc typed the
/// trigger at 01:58:24 (`proof_scope=transport_only`) but it never became a
/// turn: no `UserPromptSubmit`, so no turn-active lease, no preflight
/// promotion and no `dispatch_turn_started`. Clear Session Context's
/// `#cancelturnprompt` step withdrew the leftover trigger from the composer
/// (`outcome=withdrawn lease=kept reason=no_abandoned_snapshot_for_lease`),
/// and then refused that same clear as `harness_turn_live
/// evidence=dispatch_turn_pending`: the receipt stayed `accepted`, and
/// nothing but the [`DISPATCH_PRE_TURN_GRACE_SECS`] sweep would ever settle
/// it. Every Clear press re-queued behind a turn that could no longer start.
///
/// The withdrawal is the proof: the exact trigger sat idle in the composer and
/// is gone, so its turn will never run. Exactly ONE receipt is settled
/// (`#dispatchreceiptperturn`): the oldest open, never-started, non-operator
/// receipt accepted at or before `withdrawn_at`. A `running` receipt belongs
/// to a turn that did start and is untouched, as is a stacked receipt beyond
/// the first. Returns the number settled.
pub fn settle_withdrawn_unsubmitted_dispatch_turn_at_or_before(
    conn: &Connection,
    document_id: &str,
    withdrawn_at: i64,
) -> Result<usize> {
    Ok(conn.execute(
        r#"
        UPDATE dispatch_attempts
        SET dispatch_start_proven = 1
        WHERE id = (
            SELECT id
            FROM dispatch_attempts
            WHERE document_id = ?1
              AND failed_stage IS NULL
              AND COALESCE(result_status, '') IN ('accepted', 'queued')
              AND dispatch_start_proven = 0
              AND command_kind NOT LIKE 'session\_%' ESCAPE '\'
              AND timestamp <= ?2
            ORDER BY timestamp ASC, id ASC
            LIMIT 1
          )
        "#,
        params![document_id, withdrawn_at],
    )?)
}

/// `#clearqueuedliveturn`: settle the `running` receipts of every document whose
/// actor runs in `pane_id`, dispatched at or before `turn_started_at`, because
/// the harness's own turn-end hook (`Stop` / `SessionStart` → `turn-status
/// idle`) proved that pane's turn over.
///
/// A route dispatch never moves the actor (`#dispatchturnstartreceipt`): its
/// receipt is promoted to `running` by the turn's own preflight and, with the
/// actor already `Ready`, no `Ready` edge ever arrives to settle it
/// ([`mark_open_dispatches_consumed`]). Before this settle, a route-dispatched
/// turn that ENDED NORMALLY kept reading as live
/// ([`has_running_dispatch_turn_as_of`]) for the whole
/// [`OPEN_DISPATCH_IN_FLIGHT_HORIZON_SECS`]: an operator clear queued behind it
/// (`operator_live_turn_deferred_clear`) waited out that horizon instead of the
/// turn end, and a fresh Clear press after the turn was still treated as
/// live-turn.
///
/// The hook knows its pane, not its document; the actor table (`documents`)
/// maps one to the other. `turn_started_at` is the retired lease's
/// `UserPromptSubmit` second, so a receipt dispatched after the ended turn
/// started — a newer turn's — is never settled. Returns the number settled.
pub fn settle_running_dispatch_turns_for_pane_started_at_or_before(
    conn: &Connection,
    pane_id: &str,
    turn_started_at: i64,
) -> Result<usize> {
    let settled = conn.execute(
        r#"
        UPDATE dispatch_attempts
        SET dispatch_start_proven = 1
        WHERE document_id IN (SELECT document_id FROM documents WHERE pane_id = ?1)
          AND failed_stage IS NULL
          AND COALESCE(result_status, '') = 'running'
          AND dispatch_start_proven = 0
          AND timestamp <= ?2
        "#,
        params![pane_id, turn_started_at],
    )?;
    Ok(settled)
}

/// `#infraclearsession`: [`settle_harness_ended_dispatch_turn_at_or_before`] for
/// every document whose actor runs in `pane_id` (`documents.pane_id`).
///
/// The turn-end edges that know only a pane — the turn-active lease retirement
/// (whichever reader observes the harness interrupt record first) and the
/// `turn-status idle` hook — settle the ended turn's dispatch receipt here.
/// Settling only `running` receipts on those edges left a Codex turn
/// interrupted before its preflight (which a Codex turn runs from its first
/// tool call) with its receipt still `accepted`: live 2026-10-12, haiven-dev
/// `tasks/infra.md` pane %152, receipt 3486 accepted 15:05:59, Codex
/// `turn_aborted` 15:06:03, lease retired silently by a non-clear reader, and
/// every Clear press until the next dispatch re-queued on
/// `evidence=dispatch_turn_pending`. Per document: the `running` receipts
/// first, else exactly one — the oldest open non-operator receipt accepted at
/// or before `turn_started_at` (`#dispatchreceiptperturn`). Returns the number
/// settled.
pub fn settle_harness_ended_dispatch_turn_for_pane_at_or_before(
    conn: &Connection,
    pane_id: &str,
    turn_started_at: i64,
) -> Result<usize> {
    let document_ids: Vec<String> = conn
        .prepare("SELECT document_id FROM documents WHERE pane_id = ?1")?
        .query_map(params![pane_id], |row| row.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    let mut settled = 0;
    for document_id in document_ids {
        settled +=
            settle_harness_ended_dispatch_turn_at_or_before(conn, &document_id, turn_started_at)?;
    }
    Ok(settled)
}

/// `#qflood`: mark every open in-flight dispatch for this document consumed. Called
/// when the actor transitions to `Ready`, keeping the open-dispatch set accurate for
/// the next busy episode's coalescing and for restart recovery. Returns the number of
/// receipts released.
///
/// `#idledispatchstack`: "actor is Ready" is NOT by itself proof that a dispatch was
/// consumed. A `Ready` projection covers both post-turn idle and the pre-turn idle of
/// a trigger that is submitted but has not started — collapsing them released a
/// receipt seconds before its own turn began, and the idle watch then stacked a second
/// trigger into the same composer. A row is consumed when its turn was actually
/// observed (`running`, set by [`mark_open_dispatches_turn_started`]); a row with no
/// observed turn is held for [`DISPATCH_PRE_TURN_GRACE_SECS`] and only then released,
/// so a genuinely lost trigger still cannot wedge the per-generation coalescing gate
/// (which, unlike the recycle gate, has no staleness horizon of its own).
pub fn mark_open_dispatches_consumed(conn: &Connection, document_id: &str) -> Result<usize> {
    mark_open_dispatches_consumed_as_of(conn, document_id, timestamp_secs() as i64)
}

/// [`mark_open_dispatches_consumed`] with an injectable clock so the pre-turn grace is
/// testable without sleeping.
pub fn mark_open_dispatches_consumed_as_of(
    conn: &Connection,
    document_id: &str,
    now_secs: i64,
) -> Result<usize> {
    // `#dispatchreceiptperturn`: one `Ready` ends one turn, so it settles exactly the
    // receipt whose turn was observed — never a second receipt that is still waiting
    // its own turn in the composer.
    let settled = conn.execute(
        r#"
        UPDATE dispatch_attempts
        SET dispatch_start_proven = 1
        WHERE id = (
            SELECT id
            FROM dispatch_attempts
            WHERE document_id = ?1
              AND failed_stage IS NULL
              AND COALESCE(result_status, '') = 'running'
              AND dispatch_start_proven = 0
            ORDER BY timestamp ASC, id ASC
            LIMIT 1
          )
        "#,
        params![document_id],
    )?;
    // The settle above already marked its row proven, so it cannot be counted twice
    // by the sweep.
    let swept = sweep_open_dispatches_past_pre_turn_grace_as_of(conn, document_id, now_secs)?;
    Ok(settled + swept)
}

/// The leak-bound half of [`mark_open_dispatches_consumed_as_of`], with no turn
/// settlement: release open receipts whose turns never started, older than
/// [`DISPATCH_PRE_TURN_GRACE_SECS`].
///
/// The pre-turn grace is a leak bound, not a turn settlement: a trigger that never
/// started is lost, not pending, and every such row is swept together so one cannot
/// wedge the per-generation coalescing gate (which has no staleness horizon of its
/// own). `#queuedclearflake`: a `Ready` lifecycle write onto an actor that was
/// already `Ready` ended no turn, so it runs only this sweep.
pub fn sweep_open_dispatches_past_pre_turn_grace_as_of(
    conn: &Connection,
    document_id: &str,
    now_secs: i64,
) -> Result<usize> {
    Ok(conn.execute(
        r#"
        UPDATE dispatch_attempts
        SET dispatch_start_proven = 1
        WHERE document_id = ?1
          AND failed_stage IS NULL
          AND COALESCE(result_status, '') IN ('accepted', 'queued')
          AND dispatch_start_proven = 0
          AND timestamp <= ?2
        "#,
        params![document_id, now_secs - DISPATCH_PRE_TURN_GRACE_SECS],
    )?)
}

/// How long an applied dispatch request key is remembered. Far beyond any
/// retransmit horizon (the controller RPC retries once; a recycle handoff waits
/// up to minutes), yet bounded so the table cannot grow without limit.
pub const DISPATCH_REQUEST_KEY_RETENTION_SECS: i64 = 7 * 24 * 60 * 60;

/// `#netadv5` R8: the recorded outcome of an applied dispatch request key.
pub fn load_dispatch_request_outcome(
    conn: &Connection,
    document_id: &str,
    request_key: &str,
) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT outcome_json FROM dispatch_request_keys WHERE document_id = ?1 AND request_key = ?2",
            params![document_id, request_key],
            |row| row.get::<_, String>(0),
        )
        .optional()?)
}

/// `#netadv5` R8: record the outcome of an applied dispatch request key. The
/// first writer wins (`INSERT OR IGNORE`), so a racing duplicate can never
/// overwrite the original outcome. Expired keys are pruned on the way.
pub fn record_dispatch_request_outcome(
    conn: &Connection,
    document_id: &str,
    request_key: &str,
    outcome_json: &str,
) -> Result<()> {
    let now = sqlite_i64(timestamp_secs(), "dispatch request key timestamp")?;
    conn.execute(
        "DELETE FROM dispatch_request_keys WHERE timestamp < ?1",
        params![now.saturating_sub(DISPATCH_REQUEST_KEY_RETENTION_SECS)],
    )?;
    conn.execute(
        "INSERT OR IGNORE INTO dispatch_request_keys (document_id, request_key, outcome_json, timestamp) VALUES (?1, ?2, ?3, ?4)",
        params![document_id, request_key, outcome_json, now],
    )?;
    Ok(())
}

pub fn insert_dispatch_attempt_in_db(
    conn: &Connection,
    attempt: &DispatchAttemptInsert<'_>,
) -> Result<u64> {
    conn.execute(
        r#"
        INSERT INTO dispatch_attempts (
            document_id,
            generation,
            command_kind,
            accepted_stage,
            failed_stage,
            diagnostic_payload,
            result_status,
            proof_scope,
            dispatch_start_proven,
            timestamp
        )
        VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
        "#,
        params![
            attempt.document_id,
            sqlite_i64(attempt.generation, "generation")?,
            attempt.command_kind,
            attempt.accepted_stage,
            attempt.failed_stage,
            attempt.diagnostic_payload,
            attempt.result_status,
            attempt.proof_scope,
            if attempt.dispatch_start_proven {
                1_i64
            } else {
                0_i64
            },
            sqlite_i64(timestamp_secs(), "dispatch attempt timestamp")?,
        ],
    )?;
    sqlite_u64(conn.last_insert_rowid(), "dispatch receipt id")
}

/// Delete accepted-only receipts only after restart reconciliation has
/// durably materialized the exact receipt id as a crash-recovery marker.
///
/// The marker is the bounded audit record; retaining both rows made every
/// restart replay the same terminal receipts forever. Failed and start-proven
/// attempts are not eligible, nor is any receipt whose marker write failed.
pub fn compact_reconciled_dispatch_attempts_in_db(conn: &Connection) -> Result<usize> {
    let mut deleted_total = 0;
    loop {
        let deleted = conn
            .execute(
                r#"
                DELETE FROM dispatch_attempts
                WHERE id IN (
                    SELECT attempt.id
                    FROM dispatch_attempts AS attempt
                    WHERE attempt.failed_stage IS NULL
                      AND COALESCE(attempt.result_status, '') IN ('accepted', 'queued', 'running')
                      AND (
                          COALESCE(attempt.proof_scope, '') = 'accepted_only'
                          OR attempt.dispatch_start_proven = 0
                      )
                      AND EXISTS (
                          SELECT 1
                          FROM crash_recovery_markers AS marker
                          WHERE marker.marker_kind = 'dispatch_receipt_reconcile'
                            AND marker.dedupe_key =
                                'dispatch_receipt_reconcile:receipt:' || attempt.id
                      )
                    LIMIT 5000
                )
                "#,
                [],
            )
            .context("compact reconciled accepted-only dispatch receipts")?;
        deleted_total += deleted;
        if deleted == 0 {
            break;
        }
    }
    Ok(deleted_total)
}

pub fn insert_projection_diagnostic(
    conn: &Connection,
    projection: &str,
    document_id: &str,
    message: &str,
) -> Result<()> {
    insert_projection_diagnostic_with_metadata(
        conn,
        &ProjectionDiagnosticInsert {
            projection,
            document_id,
            message,
            source_generation: None,
            intended_hash: None,
            retry_status: "retry_pending",
        },
    )
}

pub fn insert_projection_diagnostic_with_metadata(
    conn: &Connection,
    diagnostic: &ProjectionDiagnosticInsert<'_>,
) -> Result<()> {
    conn.execute(
        r#"
        INSERT INTO projection_diagnostics (
            projection,
            document_id,
            message,
            source_generation,
            intended_hash,
            retry_status,
            timestamp
        )
        VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
        "#,
        params![
            diagnostic.projection,
            diagnostic.document_id,
            diagnostic.message,
            diagnostic
                .source_generation
                .map(|generation| sqlite_i64(generation, "projection source generation"))
                .transpose()?,
            diagnostic.intended_hash,
            diagnostic.retry_status,
            sqlite_i64(timestamp_secs(), "projection diagnostic timestamp")?
        ],
    )?;
    Ok(())
}

fn evict_cross_document_actor_pane_bindings_tx(
    conn: &Connection,
    owner_document_id: &str,
    pane_id: &str,
    caller: &str,
    timestamp: u64,
    launch_mode: Option<String>,
    controller_epoch: Option<i64>,
) -> Result<Vec<String>> {
    if pane_id.is_empty() {
        return Ok(Vec::new());
    }
    let store = load_actor_store_from_db(conn)?;
    let mut evicted = Vec::new();
    for prior in store.values() {
        if prior.document_id == owner_document_id || prior.pane_id != pane_id {
            continue;
        }
        let mut next = prior.clone();
        next.state = ActorState::Closed;
        next.pane_id.clear();
        next.window_id.clear();
        next.last_transition = ActorLastTransition {
            caller: caller.to_string(),
            reason: format!("evicted_cross_document_pane owner={owner_document_id} pane={pane_id}"),
            timestamp,
            prior_generation: prior.generation,
            new_generation: prior.generation,
        };
        let transition_id = insert_actor_transition(conn, Some(prior), &next)?;
        upsert_actor_document(
            conn,
            &next,
            transition_id,
            launch_mode.clone(),
            controller_epoch,
        )?;
        evicted.push(prior.document_id.clone());
    }
    Ok(evicted)
}

/// Run the compare-and-swap actor write transaction.
///
/// Mirrors the prior `project_controller::store_actor_record` transaction body:
/// load the previous record, enforce the optional CAS expectation, reject
/// generation regressions, recover cross-document pane aliases, insert the
/// transition, then upsert the document row using the lifted
/// `launch_mode`/`controller_epoch` bootstrap tendril.
pub fn store_actor_record_tx(
    conn: &mut Connection,
    expected_prior_generation: Option<u64>,
    record: &ActorRecord,
    launch_mode: Option<String>,
    controller_epoch: Option<i64>,
) -> Result<ActorStoreWrite> {
    store_actor_record_in_tx(
        conn,
        expected_prior_generation,
        record,
        launch_mode,
        controller_epoch,
        None,
    )
    .map(|(write, _)| write)
}

/// `#syncbindingfence`: [`store_actor_record_tx`] fenced on the exact write the
/// caller decided against, not only its generation.
///
/// The generation compare-and-swap misses every commit that keeps the
/// generation (see [`ActorRevision`]), so a binding writer that decided from a
/// `Ready` projection would bind over an owner's `Busy` written in between.
/// This fails with the same `generation compare-and-swap failed` error when the
/// row's `last_transition_id` moved, so callers re-decide on either race.
pub fn store_actor_record_fenced_tx(
    conn: &mut Connection,
    expected_prior_generation: u64,
    expected_prior_revision: ActorRevision,
    record: &ActorRecord,
    launch_mode: Option<String>,
    controller_epoch: Option<i64>,
) -> Result<ActorStoreWrite> {
    crate::ledger_cas::store_actor_record_if_generation(
        conn,
        crate::ledger_cas::ActorGenerationAuthority {
            generation: expected_prior_generation,
            revision: expected_prior_revision,
        },
        crate::ledger_cas::ActorRecordStore {
            record: record.clone(),
            launch_mode,
            controller_epoch,
            lifecycle_as_of: None,
        },
    )
    .map(|(write, _)| write)
}

/// `#queuedclearflake`: [`store_actor_record_tx`] for a controller lifecycle
/// transition. A `Ready` record also releases the dispatch receipt that turn
/// consumed ([`mark_open_dispatches_consumed_as_of`]) in the SAME transaction
/// that projects `actor_state = 'ready'`, and returns how many were released.
///
/// The two used to be separate commits: the `documents` row read `ready` while
/// the release was still pending. Anything that observed `ready` and then
/// started the next turn — a route dispatch, whose preflight promotes its own
/// receipt to `running` without moving the actor — had that NEW receipt
/// released by the old `Ready` edge, so a Clear pressed in the new turn found
/// no live-turn evidence and typed `/clear` into the running turn. With one
/// transaction, every reader that sees `ready` also sees the release, and a
/// receipt promoted after it belongs to the next turn and stays `running`.
///
/// Only a transition INTO `Ready` ends a turn. A `Ready` written onto an actor
/// that is already `Ready` releases only receipts past the pre-turn grace
/// ([`sweep_open_dispatches_past_pre_turn_grace_as_of`]): a route-dispatched turn
/// runs with the actor `Ready` throughout, so a repeated `Ready` during it (a
/// supervisor `idle_pane_reconcile` racing its own slow startup `prompt_ready`)
/// would otherwise release the running turn's receipt.
pub fn store_actor_lifecycle_record_tx(
    conn: &mut Connection,
    expected_prior_generation: Option<u64>,
    record: &ActorRecord,
    launch_mode: Option<String>,
    controller_epoch: Option<i64>,
    now_secs: i64,
) -> Result<(ActorStoreWrite, usize)> {
    store_actor_record_in_tx(
        conn,
        expected_prior_generation,
        record,
        launch_mode,
        controller_epoch,
        Some(now_secs),
    )
}

/// `#bindingcallersaudit`: [`store_actor_lifecycle_record_tx`] fenced on the
/// exact write the caller decided against, not only its generation.
///
/// A projection-evidence lifecycle write (the route promoting a `Starting`
/// actor it saw at a ready prompt, recovering a starting-timeout `Blocked`, or
/// marking a `Starting` actor `Blocked` after its ready wait timed out) decides
/// from an earlier read. The owner's same-generation `Busy`/`Ready` committed
/// in between keeps the generation, so a generation fence alone lets the stale
/// decision land over it, and a `Ready` landing over a `Busy` also releases
/// that running turn's dispatch receipt. This fails with the same
/// `generation compare-and-swap failed` error as [`store_actor_record_fenced_tx`].
pub fn store_actor_lifecycle_record_fenced_tx(
    conn: &mut Connection,
    expected_prior_generation: u64,
    expected_prior_revision: ActorRevision,
    record: &ActorRecord,
    launch_mode: Option<String>,
    controller_epoch: Option<i64>,
    now_secs: i64,
) -> Result<(ActorStoreWrite, usize)> {
    crate::ledger_cas::store_actor_record_if_generation(
        conn,
        crate::ledger_cas::ActorGenerationAuthority {
            generation: expected_prior_generation,
            revision: expected_prior_revision,
        },
        crate::ledger_cas::ActorRecordStore {
            record: record.clone(),
            launch_mode,
            controller_epoch,
            lifecycle_as_of: Some(now_secs),
        },
    )
}

fn store_actor_record_in_tx(
    conn: &mut Connection,
    expected_prior_generation: Option<u64>,
    record: &ActorRecord,
    launch_mode: Option<String>,
    controller_epoch: Option<i64>,
    lifecycle_as_of: Option<i64>,
) -> Result<(ActorStoreWrite, usize)> {
    // This transaction reads the current actor generation before writing the
    // replacement record. A deferred SQLite transaction can let two starters
    // acquire read snapshots and then fail one read-to-write upgrade with
    // SQLITE_BUSY immediately; busy_timeout cannot resolve that upgrade
    // deadlock. Reserve the writer slot before reading so concurrent starts
    // serialize through the configured busy timeout instead.
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let previous = load_actor_record_from_db(&tx, &record.document_id)?;
    let prior_generation = previous
        .as_ref()
        .map(|prior| prior.generation)
        .unwrap_or(record.last_transition.prior_generation);
    if let Some(expected) = expected_prior_generation
        && prior_generation != expected
    {
        anyhow::bail!(
            "controller actor generation compare-and-swap failed for {}: expected {}, found {}",
            record.document_id,
            expected,
            prior_generation
        );
    }
    let written = apply_actor_record_write_in_tx(
        &tx,
        previous.as_ref(),
        prior_generation,
        record,
        launch_mode,
        controller_epoch,
        lifecycle_as_of,
    )?;
    tx.commit()?;
    Ok(written)
}

/// The writes of one accepted actor-record transaction, run inside the caller's
/// transaction after its comparison (`store_actor_record_in_tx`'s generation
/// check, or the Lazily actor-generation adapter's
/// [`crate::ledger_cas::ActorGenerationWrite`] comparator): reject a
/// generation regression, recover cross-document pane aliases, insert the
/// transition, upsert the document row, and release the dispatch receipts a
/// `Ready` edge ends. The caller commits.
pub(crate) fn apply_actor_record_write_in_tx(
    tx: &Connection,
    previous: Option<&ActorRecord>,
    prior_generation: u64,
    record: &ActorRecord,
    launch_mode: Option<String>,
    controller_epoch: Option<i64>,
    lifecycle_as_of: Option<i64>,
) -> Result<(ActorStoreWrite, usize)> {
    if record.generation < prior_generation {
        anyhow::bail!(
            "controller actor generation regression for {}: attempted {}, current {}",
            record.document_id,
            record.generation,
            prior_generation
        );
    }
    // The runtime can decide while the actor is still live, then lose ownership
    // to a same-generation close before the effect reaches this transaction.
    // Test the existing transaction's prior row before any write or receipt release.
    if lifecycle_as_of.is_some()
        && previous
            .is_some_and(|prior| !prior.permits_lifecycle_state(record.generation, record.state))
    {
        anyhow::bail!(
            "controller lifecycle transition refused for {}: actor generation {} is closed",
            record.document_id,
            record.generation
        );
    }
    // Lifecycle requests carry no geometry. The durable actor may already know
    // about a pane move that the controller's cached record has yet to see.
    let with_durable_window = previous
        .filter(|prior| {
            lifecycle_as_of.is_some()
                && prior.generation == record.generation
                && prior.session_id == record.session_id
                && prior.pane_id == record.pane_id
                && prior.window_id != record.window_id
        })
        .map(|prior| {
            let mut record = record.clone();
            record.window_id.clone_from(&prior.window_id);
            record
        });
    let record = with_durable_window.as_ref().unwrap_or(record);
    let evicted_document_ids = if record.state != ActorState::Closed {
        evict_cross_document_actor_pane_bindings_tx(
            tx,
            &record.document_id,
            &record.pane_id,
            &record.last_transition.caller,
            record.last_transition.timestamp,
            launch_mode.clone(),
            controller_epoch,
        )?
    } else {
        Vec::new()
    };
    let transition_id = insert_actor_transition(tx, previous, record)?;
    upsert_actor_document(tx, record, transition_id, launch_mode, controller_epoch)?;
    // `#queuedclearflake`: only a transition INTO `Ready` ends a turn. A `Ready`
    // re-asserted onto a `Ready` actor (a supervisor `idle_pane_reconcile` racing
    // its own slow startup `prompt_ready`, or any repeat) ended nothing: the actor
    // never left `Ready`, which is also exactly the state a route-dispatched turn
    // runs in. Settling there released that running turn's receipt. It keeps the
    // pre-turn-grace leak sweep only.
    let release_ready_dispatches_as_of =
        lifecycle_as_of.filter(|_| record.state == ActorState::Ready);
    let released_dispatches = match (release_ready_dispatches_as_of, previous) {
        (None, _) => 0,
        (Some(now_secs), Some(prior)) if prior.state == ActorState::Ready => {
            sweep_open_dispatches_past_pre_turn_grace_as_of(tx, &record.document_id, now_secs)?
        }
        (Some(now_secs), _) => {
            mark_open_dispatches_consumed_as_of(tx, &record.document_id, now_secs)?
        }
    };
    Ok((
        ActorStoreWrite {
            record: record.clone(),
            evicted_document_ids,
        },
        released_dispatches,
    ))
}

/// `#actorprune`: hard-delete a dead actor record and its history/lease rows.
///
/// `close_stale_starting_actors` only TRANSITIONS `Starting` actors to `Closed`;
/// nothing removes long-dead `Closed` rows, so the `documents` projection (and
/// `admin list`) grows without bound. This removes the `documents` row plus its
/// `actor_transitions` history and `supervisor_leases` rows for one document_id
/// in a single transaction. Returns the number of `documents` rows removed (0 or
/// 1).
pub fn delete_actor_document_tx(conn: &mut Connection, document_id: &str) -> Result<usize> {
    let tx = crate::immediate_transaction(conn)?;
    let removed = delete_actor_document_rows_in_tx(&tx, document_id)?;
    tx.commit()?;
    Ok(removed)
}

/// Delete `document_id`'s `documents` row with its `actor_transitions` history
/// and `supervisor_leases` rows inside the caller's transaction. Returns the
/// number of `documents` rows removed (0 or 1).
pub(crate) fn delete_actor_document_rows_in_tx(
    tx: &Connection,
    document_id: &str,
) -> Result<usize> {
    tx.execute(
        "DELETE FROM actor_transitions WHERE document_id = ?1",
        params![document_id],
    )?;
    tx.execute(
        "DELETE FROM supervisor_leases WHERE document_id = ?1",
        params![document_id],
    )?;
    Ok(tx.execute(
        "DELETE FROM documents WHERE document_id = ?1",
        params![document_id],
    )?)
}

/// `#controllerclosefence`: [`delete_actor_document_tx`] fenced on the exact
/// write the caller decided against.
///
/// The `#actorprune` sweep decides a record is long-dead from one read and
/// deletes it later. A start that re-opens the document in between (a fresh
/// `Starting` row, a lease) would otherwise be deleted with it. This fails with
/// the same `generation compare-and-swap failed` error as
/// [`store_actor_record_fenced_tx`] when the row's revision moved, and deletes
/// nothing.
pub fn delete_actor_document_fenced_tx(
    conn: &mut Connection,
    document_id: &str,
    expected_prior_generation: u64,
    expected_prior_revision: ActorRevision,
) -> Result<usize> {
    crate::ledger_cas::delete_actor_document_if_generation(
        conn,
        document_id,
        crate::ledger_cas::ActorGenerationAuthority {
            generation: expected_prior_generation,
            revision: expected_prior_revision,
        },
    )
}

// ---------------------------------------------------------------------------
// Control-plane durable facts.
// ---------------------------------------------------------------------------

pub fn upsert_queue_head_in_db(
    conn: &Connection,
    document_id: &str,
    queue_name: &str,
    head_id: Option<&str>,
    prompt: &str,
    state: &str,
) -> Result<()> {
    let now = sqlite_i64(timestamp_secs(), "queue head timestamp")?;
    conn.execute(
        r#"
        INSERT INTO queue_heads (
            document_id,
            queue_name,
            head_id,
            prompt,
            state,
            selected_at,
            updated_at
        )
        VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)
        ON CONFLICT(document_id, queue_name) DO UPDATE SET
            head_id = excluded.head_id,
            prompt = excluded.prompt,
            state = excluded.state,
            updated_at = excluded.updated_at
        "#,
        params![document_id, queue_name, head_id, prompt, state, now],
    )?;
    Ok(())
}

/// Provenance of a queue head (`#fr79`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueHeadSource {
    /// The binary created this head by mirroring a backlog item. If its backlog
    /// id later vanishes, the head is real drift and may be struck.
    BacklogMirror,
}

impl QueueHeadSource {
    pub fn label(self) -> &'static str {
        match self {
            QueueHeadSource::BacklogMirror => "backlog_mirror",
        }
    }
}

/// Record that the backlog mirror created these queue head identities.
///
/// Idempotent and additive: re-recording an identity only refreshes its
/// timestamp. Nothing here ever marks a head operator-authored — that is the
/// DEFAULT, expressed as the absence of a row (see the table comment).
pub fn record_mirrored_queue_heads_in_db(
    conn: &Connection,
    document_id: &str,
    head_identities: &[String],
) -> Result<()> {
    if head_identities.is_empty() {
        return Ok(());
    }
    let now = sqlite_i64(timestamp_secs(), "queue head provenance timestamp")?;
    for identity in head_identities {
        conn.execute(
            r#"
            INSERT INTO queue_head_provenance (
                document_id,
                head_identity,
                source,
                recorded_at
            )
            VALUES (?1, ?2, ?3, ?4)
            ON CONFLICT(document_id, head_identity) DO UPDATE SET
                recorded_at = excluded.recorded_at
            "#,
            params![
                document_id,
                identity,
                QueueHeadSource::BacklogMirror.label(),
                now
            ],
        )?;
    }
    Ok(())
}

/// Head identities this document's backlog mirror is known to have created.
///
/// An identity absent from this set has UNKNOWN provenance and must be treated
/// as operator-authored — never struck (`#qauthorder`).
pub fn load_mirrored_queue_head_identities_from_db(
    conn: &Connection,
    document_id: &str,
) -> Result<std::collections::HashSet<String>> {
    let mut stmt = conn.prepare(
        "SELECT head_identity FROM queue_head_provenance \
         WHERE document_id = ?1 AND source = ?2",
    )?;
    let rows = stmt.query_map(
        params![document_id, QueueHeadSource::BacklogMirror.label()],
        |row| row.get::<_, String>(0),
    )?;
    let mut out = std::collections::HashSet::new();
    for row in rows {
        out.insert(row?);
    }
    Ok(out)
}

pub fn upsert_queue_control_in_db(
    conn: &Connection,
    control: &QueueControlInsert<'_>,
) -> Result<QueueControlStatus> {
    let now = sqlite_i64(timestamp_secs(), "queue control timestamp")?;
    conn.execute(
        r#"
        INSERT INTO queue_controls (
            scope_kind,
            scope_id,
            state,
            reason,
            operation_receipt_id,
            actor_generation,
            target_item_id,
            lease_expires_at,
            updated_at
        )
        VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
        ON CONFLICT(scope_kind, scope_id) DO UPDATE SET
            state = excluded.state,
            reason = excluded.reason,
            operation_receipt_id = excluded.operation_receipt_id,
            actor_generation = excluded.actor_generation,
            target_item_id = excluded.target_item_id,
            lease_expires_at = excluded.lease_expires_at,
            updated_at = excluded.updated_at
        "#,
        params![
            control.scope_kind,
            control.scope_id,
            control.state,
            control.reason,
            control
                .operation_receipt_id
                .map(|receipt_id| sqlite_i64(receipt_id, "queue control operation receipt id"))
                .transpose()?,
            control
                .actor_generation
                .map(|generation| sqlite_i64(generation, "queue control actor generation"))
                .transpose()?,
            control.target_item_id,
            control
                .lease_expires_at
                .map(|expires| sqlite_i64(expires, "queue control lease expiry"))
                .transpose()?,
            now
        ],
    )?;
    load_queue_control_from_db(conn, control.scope_kind, control.scope_id)?
        .context("missing queue control after upsert")
}

pub fn insert_queue_backpressure_in_db(
    conn: &Connection,
    backpressure: &QueueBackpressureInsert<'_>,
) -> Result<QueueBackpressureStatus> {
    conn.execute(
        r#"
        INSERT INTO queue_backpressure (
            document_id,
            generation,
            command_kind,
            capacity_class,
            reason,
            dispatch_receipt_id,
            timestamp
        )
        VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
        "#,
        params![
            backpressure.document_id,
            backpressure
                .generation
                .map(|generation| sqlite_i64(generation, "queue backpressure generation"))
                .transpose()?,
            backpressure.command_kind,
            backpressure.capacity_class,
            backpressure.reason,
            backpressure
                .dispatch_receipt_id
                .map(|receipt_id| sqlite_i64(receipt_id, "queue backpressure dispatch receipt id"))
                .transpose()?,
            sqlite_i64(timestamp_secs(), "queue backpressure timestamp")?
        ],
    )?;
    let receipt_id = sqlite_u64(conn.last_insert_rowid(), "queue backpressure receipt id")?;
    Ok(QueueBackpressureStatus {
        receipt_id,
        document_id: backpressure.document_id.to_string(),
        generation: backpressure.generation,
        command_kind: backpressure.command_kind.to_string(),
        capacity_class: backpressure.capacity_class.to_string(),
        reason: backpressure.reason.to_string(),
        dispatch_receipt_id: backpressure.dispatch_receipt_id,
        timestamp: timestamp_secs(),
    })
}

pub fn upsert_document_cycle_state_in_db(
    conn: &Connection,
    document_id: &str,
    cycle_id: &str,
    state: &str,
    queue_head_id: Option<&str>,
    response_commit: Option<&str>,
) -> Result<()> {
    conn.execute(
        r#"
        INSERT INTO document_cycles (
            document_id,
            cycle_id,
            state,
            queue_head_id,
            response_commit,
            updated_at
        )
        VALUES (?1, ?2, ?3, ?4, ?5, ?6)
        ON CONFLICT(document_id, cycle_id) DO UPDATE SET
            state = excluded.state,
            queue_head_id = excluded.queue_head_id,
            response_commit = excluded.response_commit,
            updated_at = excluded.updated_at
        "#,
        params![
            document_id,
            cycle_id,
            state,
            queue_head_id,
            response_commit,
            sqlite_i64(timestamp_secs(), "document cycle timestamp")?
        ],
    )?;
    Ok(())
}

pub fn commit_session_actor_closeout_in_db(
    conn: &mut Connection,
    closeout: &SessionActorCloseoutCommit<'_>,
) -> Result<()> {
    let now = sqlite_i64(timestamp_secs(), "session actor closeout timestamp")?;
    let tx = crate::immediate_transaction(conn)?;

    if let Some(prompt) = closeout.queue_head_prompt {
        tx.execute(
            r#"
            INSERT INTO queue_heads (
                document_id,
                queue_name,
                head_id,
                prompt,
                state,
                selected_at,
                updated_at
            )
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)
            ON CONFLICT(document_id, queue_name) DO UPDATE SET
                head_id = excluded.head_id,
                prompt = excluded.prompt,
                state = excluded.state,
                updated_at = excluded.updated_at
            "#,
            params![
                closeout.document_id,
                closeout.queue_name,
                closeout.queue_head_id,
                prompt,
                closeout.queue_head_state,
                now
            ],
        )?;
    }

    tx.execute(
        r#"
        INSERT INTO document_cycles (
            document_id,
            cycle_id,
            state,
            queue_head_id,
            response_commit,
            updated_at
        )
        VALUES (?1, ?2, ?3, ?4, ?5, ?6)
        ON CONFLICT(document_id, cycle_id) DO UPDATE SET
            state = excluded.state,
            queue_head_id = excluded.queue_head_id,
            response_commit = excluded.response_commit,
            updated_at = excluded.updated_at
        "#,
        params![
            closeout.document_id,
            closeout.cycle_id,
            closeout.cycle_state,
            closeout.queue_head_id,
            closeout.response_commit,
            now
        ],
    )?;

    for mutation in &closeout.mutations {
        tx.execute(
            r#"
            INSERT INTO pending_mutations (
                document_id,
                cycle_id,
                item_id,
                mutation_kind,
                status,
                recorded_at
            )
            VALUES (?1, ?2, ?3, ?4, ?5, ?6)
            ON CONFLICT(document_id, cycle_id, item_id, mutation_kind) DO UPDATE SET
                status = excluded.status,
                recorded_at = excluded.recorded_at
            "#,
            params![
                closeout.document_id,
                closeout.cycle_id,
                mutation.item_id,
                mutation.mutation_kind,
                mutation.status,
                now
            ],
        )?;
    }

    tx.commit()?;
    Ok(())
}

pub fn insert_admin_operation_in_db(
    conn: &Connection,
    operation_kind: &str,
    document_id: Option<&str>,
    status: &str,
    diagnostic_payload: Option<&str>,
) -> Result<u64> {
    conn.execute(
        r#"
        INSERT INTO admin_operations (
            operation_kind,
            document_id,
            status,
            diagnostic_payload,
            timestamp
        )
        VALUES (?1, ?2, ?3, ?4, ?5)
        "#,
        params![
            operation_kind,
            document_id,
            status,
            diagnostic_payload,
            sqlite_i64(timestamp_secs(), "admin operation timestamp")?
        ],
    )?;
    sqlite_u64(conn.last_insert_rowid(), "admin operation receipt id")
}

pub fn insert_crash_recovery_marker_in_db(
    conn: &Connection,
    marker_kind: &str,
    document_id: Option<&str>,
    generation: Option<u64>,
    status: &str,
    diagnostic_payload: Option<&str>,
) -> Result<()> {
    conn.execute(
        r#"
        INSERT INTO crash_recovery_markers (
            marker_kind,
            document_id,
            generation,
            status,
            diagnostic_payload,
            timestamp
        )
        VALUES (?1, ?2, ?3, ?4, ?5, ?6)
        "#,
        params![
            marker_kind,
            document_id,
            generation
                .map(|value| sqlite_i64(value, "crash recovery marker generation"))
                .transpose()?,
            status,
            diagnostic_payload,
            sqlite_i64(timestamp_secs(), "crash recovery marker timestamp")?
        ],
    )?;
    Ok(())
}

pub fn upsert_crash_recovery_marker_in_db(
    conn: &Connection,
    marker_kind: &str,
    dedupe_key: &str,
    document_id: Option<&str>,
    generation: Option<u64>,
    status: &str,
    diagnostic_payload: Option<&str>,
) -> Result<()> {
    let generation = generation
        .map(|value| sqlite_i64(value, "crash recovery marker generation"))
        .transpose()?;
    let timestamp = sqlite_i64(timestamp_secs(), "crash recovery marker timestamp")?;
    let updated = conn.execute(
        r#"
        UPDATE crash_recovery_markers
        SET document_id = ?3,
            generation = ?4,
            status = ?5,
            diagnostic_payload = ?6,
            timestamp = ?7
        WHERE marker_kind = ?1
          AND dedupe_key = ?2
        "#,
        params![
            marker_kind,
            dedupe_key,
            document_id,
            generation,
            status,
            diagnostic_payload,
            timestamp
        ],
    )?;
    if updated > 0 {
        return Ok(());
    }
    let inserted = conn.execute(
        r#"
        INSERT OR IGNORE INTO crash_recovery_markers (
            marker_kind,
            dedupe_key,
            document_id,
            generation,
            status,
            diagnostic_payload,
            timestamp
        )
        VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
        "#,
        params![
            marker_kind,
            dedupe_key,
            document_id,
            generation,
            status,
            diagnostic_payload,
            timestamp
        ],
    )?;
    if inserted == 0 {
        conn.execute(
            r#"
            UPDATE crash_recovery_markers
            SET document_id = ?3,
                generation = ?4,
                status = ?5,
                diagnostic_payload = ?6,
                timestamp = ?7
            WHERE marker_kind = ?1
              AND dedupe_key = ?2
            "#,
            params![
                marker_kind,
                dedupe_key,
                document_id,
                generation,
                status,
                diagnostic_payload,
                timestamp
            ],
        )?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Controller bootstrap state.
// ---------------------------------------------------------------------------

pub fn load_controller_bootstrap_json_from_db(
    conn: &Connection,
    scope: &str,
) -> Result<Option<String>> {
    conn.query_row(
        "SELECT bootstrap_json FROM controller_bootstrap WHERE scope = ?1",
        params![scope],
        |row| row.get(0),
    )
    .optional()
    .context("failed to load controller bootstrap from sqlite")
}

/// Read the controller bootstrap of a project this process does not own,
/// without initializing that project's ledger (`#flakyreceipthelpers` foreign bootstrap read).
///
/// [`open_state_db`] runs schema setup and, on a process's first open of each
/// database, the whole `state_events` retention pass. A cross-project sweep
/// (`reap_orphaned_preparing_controllers_all_projects`, run by every
/// preflight's auto-gc) only needs one bootstrap row from each root that has a
/// `--handoff-state preparing` controller, but opening through the normal
/// initializer made every short-lived `agent-doc` process run retention over
/// those other projects' ledgers: with five live preparing controllers on the
/// host (one root's state.db at 380MB), each preflight/finalize in an unrelated
/// project spent most of its time in that retention's `json_extract`
/// self-joins, and a test project's CLI wrote to the operator's real ledgers.
/// This read-only open never creates, migrates, or prunes; a missing database
/// or a database without the bootstrap table reads as no bootstrap.
pub fn load_controller_bootstrap_json_read_only(
    project_root: &Path,
    scope: &str,
) -> Result<Option<String>> {
    anyhow::ensure!(
        !state_db_connections_forbidden_for_process(),
        "SQLite state connections are forbidden in this process; use the Project Controller projection/command plane"
    );
    let path = state_db_path(project_root);
    if !path.exists() {
        return Ok(None);
    }
    let conn = Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("failed to open {} read-only", path.display()))?;
    conn.busy_timeout(STATE_DB_BUSY_TIMEOUT)?;
    let has_table: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'controller_bootstrap')",
            [],
            |row| row.get(0),
        )
        .context("failed to probe controller_bootstrap table")?;
    if !has_table {
        return Ok(None);
    }
    load_controller_bootstrap_json_from_db(&conn, scope)
}

pub fn store_controller_bootstrap_json_in_db(
    conn: &Connection,
    scope: &str,
    bootstrap_json: &str,
) -> Result<()> {
    conn.execute(
        r#"
        INSERT INTO controller_bootstrap (scope, bootstrap_json, updated_at)
        VALUES (?1, ?2, ?3)
        ON CONFLICT(scope) DO UPDATE SET
            bootstrap_json = excluded.bootstrap_json,
            updated_at = excluded.updated_at
        "#,
        params![
            scope,
            bootstrap_json,
            sqlite_i64(timestamp_secs(), "controller bootstrap timestamp")?
        ],
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Layout state.
// ---------------------------------------------------------------------------

pub fn load_layout_state_from_db(conn: &Connection, scope: &str) -> Result<Vec<String>> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT columns_json FROM layout_states WHERE scope = ?1",
            params![scope],
            |row| row.get(0),
        )
        .optional()?;
    match raw {
        Some(raw) => serde_json::from_str(&raw).context("failed to parse layout state from sqlite"),
        None => Ok(Vec::new()),
    }
}

pub fn store_layout_state_in_db(conn: &Connection, scope: &str, columns: &[String]) -> Result<()> {
    let columns_json = serde_json::to_string(columns)?;
    conn.execute(
        r#"
        INSERT INTO layout_states (scope, columns_json, updated_at)
        VALUES (?1, ?2, ?3)
        ON CONFLICT(scope) DO UPDATE SET
            columns_json = excluded.columns_json,
            updated_at = excluded.updated_at
        "#,
        params![
            scope,
            columns_json,
            sqlite_i64(timestamp_secs(), "layout state timestamp")?
        ],
    )?;
    Ok(())
}

pub fn layout_scope_exists(conn: &Connection, scope: &str) -> Result<bool> {
    let exists: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM layout_states WHERE scope = ?1",
            params![scope],
            |row| row.get(0),
        )
        .optional()?;
    Ok(exists.is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lease(holder: &str, pid: u32) -> CoordinationLeaseRecord {
        CoordinationLeaseRecord {
            scope_kind: "queue_mutation".to_string(),
            scope_id: "doc".to_string(),
            holder: holder.to_string(),
            holder_pid: Some(pid),
            heartbeat_secs: 1,
        }
    }

    fn state_db_wal_bytes(root: &Path) -> Option<u64> {
        let mut wal = state_db_path(root).into_os_string();
        wal.push("-wal");
        std::fs::metadata(PathBuf::from(wal))
            .ok()
            .map(|meta| meta.len())
    }

    /// `#admissionleasechurn`: while the deferral is held, a short-lived
    /// writer's close is not the last close, so it neither checkpoints nor
    /// deletes the WAL (each of which cost syncs). The deferred checkpoint runs
    /// once, when the deferral itself closes.
    #[test]
    fn close_checkpoint_deferral_keeps_the_wal_across_short_lived_writers() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        drop(open_state_db(dir.path())?);

        // Baseline: the last close checkpoints and removes the WAL.
        upsert_coordination_lease_in_db(&open_state_db(dir.path())?, &lease("a", 1))?;
        assert_eq!(state_db_wal_bytes(dir.path()), None);

        let deferral = defer_state_db_close_checkpoints(dir.path())?
            .expect("an existing WAL state.db can defer close checkpoints");
        for holder in ["b", "c", "d"] {
            upsert_coordination_lease_in_db(&open_state_db(dir.path())?, &lease(holder, 1))?;
            assert!(
                state_db_wal_bytes(dir.path()).is_some_and(|bytes| bytes > 0),
                "a writer closing under the deferral must not checkpoint away the WAL"
            );
        }
        drop(deferral);
        assert_eq!(
            state_db_wal_bytes(dir.path()),
            None,
            "dropping the deferral runs the one deferred checkpoint"
        );
        let conn = open_state_db(dir.path())?;
        assert_eq!(
            load_coordination_lease_from_db(&conn, "queue_mutation", "doc")?
                .map(|lease| lease.holder),
            Some("d".to_string()),
            "every commit made under the deferral is durable"
        );
        Ok(())
    }

    #[test]
    fn close_checkpoint_deferral_never_creates_a_state_db() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        assert!(defer_state_db_close_checkpoints(dir.path())?.is_none());
        assert!(!state_db_path(dir.path()).exists());
        assert!(!dir.path().join(".agent-doc").exists());
        Ok(())
    }

    #[test]
    fn publish_unless_keeps_an_accepted_holder_and_replaces_any_other() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        let conn = open_state_db(dir.path())?;
        let before = state_db_io_counters();
        assert_eq!(
            publish_coordination_lease_unless_in_db(&conn, &lease("first", 7), |_| true)?,
            None,
            "an absent row is published"
        );
        let kept = publish_coordination_lease_unless_in_db(&conn, &lease("second", 8), |row| {
            row.holder == "first"
        })?;
        assert_eq!(kept.map(|row| row.holder), Some("first".to_string()));
        assert_eq!(
            publish_coordination_lease_unless_in_db(&conn, &lease("third", 9), |_| false)?,
            None,
            "a rejected row is replaced in the same transaction"
        );
        let row = load_coordination_lease_from_db(&conn, "queue_mutation", "doc")?.unwrap();
        assert_eq!((row.holder.as_str(), row.holder_pid), ("third", Some(9)));
        assert_eq!(
            state_db_io_counters().since(before).lease_writes,
            2,
            "a kept holder writes nothing"
        );
        Ok(())
    }

    #[test]
    fn starting_actor_timeout_read_uses_document_fact_type_index() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        let conn = open_state_db(dir.path())?;
        let mut stmt = conn.prepare(&format!(
            "EXPLAIN QUERY PLAN {STARTING_ACTOR_TIMEOUT_EVENTS_QUERY}"
        ))?;
        let details = stmt
            .query_map(["doc-a"], |row| row.get::<_, String>(3))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        assert!(
            details
                .iter()
                .any(|detail| detail.contains("state_events_document_hash_fact_type_id")),
            "starting-actor timeout lookup must use the document/fact-type index: {details:?}"
        );
        Ok(())
    }

    /// `#flakyreceipthelpers` foreign bootstrap read: reading another project's bootstrap never
    /// creates, initializes, or writes that project's ledger.
    #[test]
    fn foreign_bootstrap_read_never_initializes_the_ledger() -> Result<()> {
        let missing = tempfile::tempdir()?;
        assert_eq!(
            load_controller_bootstrap_json_read_only(missing.path(), "controller")?,
            None
        );
        assert!(
            !state_db_path(missing.path()).exists(),
            "a missing ledger stays missing"
        );

        let bare = tempfile::tempdir()?;
        std::fs::create_dir_all(bare.path().join(".agent-doc"))?;
        Connection::open(state_db_path(bare.path()))?
            .execute_batch("CREATE TABLE unrelated (id INTEGER)")?;
        assert_eq!(
            load_controller_bootstrap_json_read_only(bare.path(), "controller")?,
            None,
            "a ledger without the bootstrap table has no bootstrap"
        );
        let tables: i64 = Connection::open(state_db_path(bare.path()))?.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(tables, 1, "the read must not create the schema");

        let owned = tempfile::tempdir()?;
        {
            let conn = open_state_db(owned.path())?;
            store_controller_bootstrap_json_in_db(&conn, "controller", "{\"pid\":7}")?;
        }
        let before = std::fs::read(state_db_path(owned.path()))?;
        assert_eq!(
            load_controller_bootstrap_json_read_only(owned.path(), "controller")?.as_deref(),
            Some("{\"pid\":7}")
        );
        assert_eq!(
            std::fs::read(state_db_path(owned.path()))?,
            before,
            "the read leaves the ledger byte-identical"
        );
        Ok(())
    }

    #[test]
    fn terminal_turn_fence_loses_to_activation_at_pre_cas_barrier() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let document_id = "tasks/fenced.md";
        let document_hash = "fenced-document-hash";
        let cycle_id = "cycle-before-activation";
        let actor = ActorRecord {
            document_id: document_id.to_string(),
            session_id: "session-fenced".to_string(),
            generation: 7,
            pane_id: "%77".to_string(),
            window_id: "@7".to_string(),
            harness: "codex".to_string(),
            state: ActorState::Ready,
            last_transition: ActorLastTransition {
                caller: "test".to_string(),
                reason: "initial_binding".to_string(),
                timestamp: 100,
                prior_generation: 6,
                new_generation: 7,
            },
        };
        let conn = open_state_db(dir.path())?;
        let transition = insert_actor_transition(&conn, None, &actor)?;
        upsert_actor_document(&conn, &actor, transition, None, None)?;
        let checkpoint = serde_json::json!({
            "event_id": "checkpoint-before-activation",
            "fact": {
                "type": "turn_intent_checkpointed",
                "document_hash": document_hash,
                "cycle_id": cycle_id,
                "checkpoint_sequence": 1,
                "state_sha256": "state",
                "state_json": "{}"
            }
        })
        .to_string();
        insert_state_event_in_db(
            &conn,
            &StateEventInsert {
                event_id: "checkpoint-before-activation",
                document_hash,
                domain: "closeout",
                fact_type: "turn_intent_checkpointed",
                payload_json: &checkpoint,
            },
        )?;
        drop(conn);

        // The caller has completed its final non-atomic observation here. Hold
        // it at the pre-CAS barrier while the turn-active writer commits first.
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let writer_barrier = barrier.clone();
        let project_root = dir.path().to_path_buf();
        let writer = std::thread::spawn(move || -> Result<()> {
            writer_barrier.wait();
            let conn = open_state_db(&project_root)?;
            upsert_coordination_lease_in_db(
                &conn,
                &CoordinationLeaseRecord {
                    scope_kind: "turn_active".to_string(),
                    scope_id: "%77".to_string(),
                    holder: "%77".to_string(),
                    holder_pid: Some(std::process::id()),
                    heartbeat_secs: 200,
                },
            )
        });
        barrier.wait();
        writer.join().expect("activation writer")?;

        let terminal = serde_json::json!({
            "event_id": "terminal-after-activation",
            "fact": {
                "type": "commit_observed",
                "document_hash": document_hash,
                "cycle_id": cycle_id,
                "commit": "deadbeef"
            }
        })
        .to_string();
        let mut conn = open_state_db(dir.path())?;
        let outcome = insert_state_events_if_terminal_turn_fence_in_db(
            &mut conn,
            &TerminalTurnFenceCheck {
                document_id,
                document_hash,
                expected_cycle_id: cycle_id,
                session_id: Some("session-fenced"),
                pane_id: Some("%77"),
                generation: Some(7),
                active_after_secs: 150,
                liveness_policy: TerminalTurnLivenessPolicy::RequireInactive,
            },
            &[StateEventInsert {
                event_id: "terminal-after-activation",
                document_hash,
                domain: "closeout",
                fact_type: "commit_observed",
                payload_json: &terminal,
            }],
        )?;

        assert_eq!(outcome, FencedStateEventInsert::FenceChanged);
        assert!(
            load_state_events_from_db(&conn, Some(document_hash))?
                .iter()
                .all(|event| event.event_id != "terminal-after-activation"),
            "activation at the barrier must win and leave the cycle open",
        );
        Ok(())
    }

    #[test]
    fn stale_health_writer_cannot_rearm_a_recycle_attempted_episode() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let conn = open_state_db(dir.path())?;
        let stale_writer = EditorTransportHealthRecord {
            document_hash: "doc-wedge".to_string(),
            session_id: "session-a".to_string(),
            consecutive_timeouts: 2,
            degraded: true,
            recycle_attempted: false,
            last_delivery_id: Some("delivery-2".to_string()),
            last_transport: "socket_ipc".to_string(),
            updated_at_secs: 10,
            consecutive_rejections: 0,
        };
        upsert_editor_transport_health_in_db(&conn, &stale_writer)?;

        let mut latch_writer = stale_writer.clone();
        latch_writer.recycle_attempted = true;
        upsert_editor_transport_health_in_db(&conn, &latch_writer)?;

        // A concurrent delivery worker that read before the latch can finish
        // afterward. Its stale false must not regress the once-per-episode bit.
        upsert_editor_transport_health_in_db(&conn, &stale_writer)?;
        assert!(
            load_editor_transport_health_from_db(&conn, "doc-wedge")?
                .expect("health row")
                .recycle_attempted
        );

        // A different session is a new episode and may start unattempted.
        let mut next_session = stale_writer;
        next_session.session_id = "session-b".to_string();
        upsert_editor_transport_health_in_db(&conn, &next_session)?;
        assert!(
            !load_editor_transport_health_from_db(&conn, "doc-wedge")?
                .expect("replacement health row")
                .recycle_attempted
        );
        Ok(())
    }

    /// A corrupt state db must fail with recovery steps attached, not a bare
    /// `database disk image is malformed`. Corruption took down every command
    /// on the project and the error said nothing about what to do.
    #[test]
    fn corrupt_state_db_open_reports_recovery_steps() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let db = state_db_path(root);
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        // A file that is definitively not a SQLite database.
        std::fs::write(&db, b"this is not a sqlite database, not even close").unwrap();

        let error = open_state_db(root).expect_err("a non-database file must fail to open");
        assert!(
            is_state_db_corruption_error(&error),
            "must classify as corruption: {error:#}"
        );
        let rendered = format!("{error:#}");
        assert!(
            rendered.contains("state db is corrupt"),
            "must name the fault: {rendered}"
        );
        assert!(
            rendered.contains("agent-doc admin detect") && rendered.contains("agent-doc fix"),
            "must name the recovery commands: {rendered}"
        );
        assert!(
            rendered.contains("Preserve the corrupt copy"),
            "must tell the operator to keep the evidence: {rendered}"
        );
    }

    /// The guidance must point at the real db, not a guessed path.
    #[test]
    fn corruption_guidance_names_the_actual_state_db_path() {
        let root = Path::new("/w/project");
        let guidance = state_db_corruption_guidance(root);
        assert!(
            guidance.contains(&state_db_path(root).display().to_string()),
            "guidance must name the db path: {guidance}"
        );
        assert_eq!(
            project_root_for_state_db_path(&state_db_path(root)),
            root,
            "project root must round-trip from the state db path"
        );
    }

    /// A busy/locked db is retryable and must NOT be misreported as corruption.
    #[test]
    fn lock_errors_are_not_classified_as_corruption() {
        let locked = anyhow::Error::new(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(5), // SQLITE_BUSY
            None,
        ));
        assert!(!is_state_db_corruption_error(&locked));
        assert!(is_state_db_lock_error(&locked));
    }

    /// `#adopenfast`: the second open of the same path must skip schema
    /// convergence, and a path this process has never converged must not
    /// inherit another path's memo.
    #[test]
    fn repeat_open_skips_schema_convergence_but_still_converges_each_new_path() -> Result<()> {
        // Unique temp paths are the cache key, so no global reset is needed —
        // and a reset would race the other tests in this process.
        let dir = tempfile::TempDir::new()?;
        let first = dir.path().join("first");
        let second = dir.path().join("second");

        let path = state_db_path(&first);
        assert!(
            !schema_already_converged(&path),
            "no memo before first open"
        );
        let conn = open_state_db(&first)?;
        drop(conn);
        assert!(
            schema_already_converged(&path),
            "first open must record convergence for this path"
        );

        // A repeat open reuses the memo and must still hand back a usable,
        // fully-converged connection.
        let reopened = open_state_db(&first)?;
        let documents: i64 =
            reopened.query_row("SELECT COUNT(*) FROM documents", [], |row| row.get(0))?;
        assert_eq!(documents, 0);

        // The memo covers the *shape* only. Row-level convergence must still
        // run on every open, because another process can append a retired event
        // variant after we first converged this path. Simulate that: rewind the
        // retirement migration and plant a legacy fact, then reopen.
        reopened.execute(
            "DELETE FROM state_schema_migrations WHERE migration_id = ?1",
            [RETIRE_PENDING_RESPONSE_FACTS_MIGRATION],
        )?;
        reopened.execute(
            "INSERT INTO state_events
                 (event_id, document_hash, domain, fact_type, payload_json, timestamp)
             VALUES ('legacy-1', 'doc', 'response', 'pending_response_captured', '{}', 0)",
            [],
        )?;
        drop(reopened);

        let after_reopen = open_state_db(&first)?;
        let legacy: i64 = after_reopen.query_row(
            "SELECT COUNT(*) FROM state_events WHERE fact_type = 'pending_response_captured'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(
            legacy, 0,
            "a memoized-shape reopen must still retire removed event variants"
        );
        drop(after_reopen);

        // A different database is a different key: it must converge on its own.
        assert!(!schema_already_converged(&state_db_path(&second)));
        let other = open_state_db(&second)?;
        let documents: i64 =
            other.query_row("SELECT COUNT(*) FROM documents", [], |row| row.get(0))?;
        assert_eq!(documents, 0);
        assert!(schema_already_converged(&state_db_path(&second)));
        Ok(())
    }

    /// `#sdkeventlane`: accepting one event must not inherit whole-ledger
    /// maintenance. A controller initializes the database before serving; an
    /// older process may then append a version-zero row. The normal open repairs
    /// it, while the ingress open deliberately leaves it for background/normal
    /// maintenance so it cannot hold the controller's global event mutex.
    #[test]
    fn event_ingress_open_skips_row_convergence_after_initialization() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        let root = dir.path();
        let conn = open_state_db(root)?;
        conn.execute(
            "INSERT INTO state_events
                 (event_id, document_hash, document_version, domain, fact_type, payload_json, timestamp)
             VALUES ('older-writer-event', 'doc', 0, 'document', 'document_authority_observed', '{}', 0)",
            [],
        )?;
        drop(conn);

        let ingress = open_state_db_for_event_ingress(root)?;
        let ingress_version: i64 = ingress.query_row(
            "SELECT document_version FROM state_events WHERE event_id = 'older-writer-event'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(
            ingress_version, 0,
            "latency-sensitive ingress must not run whole-ledger row convergence"
        );
        drop(ingress);

        let maintained = open_state_db(root)?;
        let maintained_version: i64 = maintained.query_row(
            "SELECT document_version FROM state_events WHERE event_id = 'older-writer-event'",
            [],
            |row| row.get(0),
        )?;
        assert!(
            maintained_version > 0,
            "the normal open still owns automatic row convergence"
        );
        Ok(())
    }

    #[test]
    fn concurrent_state_db_schema_initializers_converge_without_replacing_authority() -> Result<()>
    {
        let dir = tempfile::TempDir::new()?;
        let project_root = std::sync::Arc::new(dir.path().to_path_buf());
        let workers = 16;
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(workers));
        let handles = (0..workers)
            .map(|_| {
                let project_root = std::sync::Arc::clone(&project_root);
                let barrier = std::sync::Arc::clone(&barrier);
                std::thread::spawn(move || -> Result<()> {
                    barrier.wait();
                    let conn = open_state_db(&project_root)?;
                    let documents: i64 =
                        conn.query_row("SELECT COUNT(*) FROM documents", [], |row| row.get(0))?;
                    anyhow::ensure!(documents == 0, "new state authority must be empty");
                    Ok(())
                })
            })
            .collect::<Vec<_>>();

        for handle in handles {
            handle
                .join()
                .expect("concurrent state-db initializer must not panic")?;
        }

        assert!(state_db_path(&project_root).is_file());
        let state_files = std::fs::read_dir(project_root.join(".agent-doc"))?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<std::io::Result<Vec<_>>>()?;
        assert!(
            state_files.iter().all(|name| {
                matches!(
                    name.to_str(),
                    Some("state.db" | "state.db-wal" | "state.db-shm")
                )
            }),
            "concurrent initialization must not replace or quarantine authority: {state_files:?}"
        );
        Ok(())
    }

    #[test]
    fn store_actor_record_waits_for_concurrent_writer_before_reading_cas_state() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        let mut lock_conn = open_state_db(dir.path())?;
        let mut store_conn = open_state_db(dir.path())?;
        store_conn.busy_timeout(std::time::Duration::from_secs(2))?;

        let writer =
            lock_conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let record = ActorRecord {
            document_id: "tasks/concurrent-start.md".to_string(),
            session_id: "session-concurrent-start".to_string(),
            generation: 1,
            pane_id: "%41".to_string(),
            window_id: "@41".to_string(),
            harness: "codex".to_string(),
            state: ActorState::Ready,
            last_transition: ActorLastTransition {
                caller: "test".to_string(),
                reason: "concurrent_start".to_string(),
                timestamp: timestamp_secs(),
                prior_generation: 0,
                new_generation: 1,
            },
        };
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let store = std::thread::spawn(move || -> Result<()> {
            started_tx
                .send(())
                .expect("start signal receiver remains live");
            store_actor_record_tx(&mut store_conn, None, &record, None, None)?;
            Ok(())
        });

        started_rx.recv()?;
        std::thread::sleep(std::time::Duration::from_millis(100));
        writer.commit()?;
        store.join().expect("store thread must not panic")?;

        let verify = open_state_db(dir.path())?;
        assert!(load_actor_record_from_db(&verify, "tasks/concurrent-start.md")?.is_some());
        Ok(())
    }

    #[test]
    fn open_state_db_fails_closed_without_replacing_a_corrupt_authority() -> Result<()> {
        // state.db owns the state-machine ledger. A corrupt image must remain in
        // place for explicit recovery; normal opens cannot erase captured intent
        // by manufacturing an empty authority.
        let dir = tempfile::TempDir::new()?;
        let root = dir.path();
        std::fs::create_dir_all(root.join(".agent-doc"))?;
        let path = state_db_path(root);
        let corrupt = b"this is not a sqlite database at all\n";
        std::fs::write(&path, corrupt)?;

        let err = open_state_db(root).unwrap_err().to_string();
        assert!(err.contains("refusing automatic replacement"), "{err}");
        assert_eq!(std::fs::read(&path)?, corrupt);
        assert_eq!(
            std::fs::read_dir(root.join(".agent-doc"))?.count(),
            1,
            "normal open must not create a replacement or quarantine sidecar"
        );
        Ok(())
    }

    #[test]
    fn open_state_db_transactionally_retires_removed_state_event_variants() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        let root = dir.path();
        std::fs::create_dir_all(root.join(".agent-doc"))?;
        let legacy = Connection::open(state_db_path(root))?;
        legacy.execute_batch(
            r#"
            CREATE TABLE state_events (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                event_id TEXT NOT NULL UNIQUE,
                document_hash TEXT NOT NULL,
                domain TEXT NOT NULL,
                fact_type TEXT NOT NULL,
                payload_json TEXT NOT NULL,
                timestamp INTEGER NOT NULL
            );
            INSERT INTO state_events (
                event_id, document_hash, domain, fact_type, payload_json, timestamp
            ) VALUES
                ('legacy-captured', 'doc-hash', 'closeout', 'pending_response_captured', '{}', 1),
                ('legacy-cleared', 'doc-hash', 'closeout', 'pending_response_cleared', '{}', 2),
                ('current-captured', 'doc-hash', 'closeout', 'response_captured', '{}', 3);
            "#,
        )?;
        drop(legacy);

        let conn = open_state_db(root)?;
        let remaining: Vec<String> = conn
            .prepare("SELECT fact_type FROM state_events ORDER BY id")?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        assert_eq!(remaining, vec!["response_captured"]);
        assert_eq!(
            conn.query_row(
                "SELECT COUNT(*) FROM state_schema_migrations WHERE migration_id = ?1",
                [RETIRE_PENDING_RESPONSE_FACTS_MIGRATION],
                |row| row.get::<_, i64>(0),
            )?,
            1
        );

        initialize_state_db(&conn)?;
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM state_events", [], |row| row
                .get::<_, i64>(0))?,
            1,
            "reopening the canonical schema must leave current facts intact"
        );
        Ok(())
    }

    #[test]
    fn session_actor_closeout_mutations_filter_empty_ids_and_preserve_status_order() {
        let pending_done_ids = vec!["done-1".to_string(), String::new(), "done-2".to_string()];
        let pending_gated_ids = vec![String::new(), "gated-1".to_string()];
        let pending_kept_open_ids = vec!["kept-1".to_string(), String::new()];
        let reaped_pending_ids = vec![String::new(), "reaped-1".to_string()];

        let mutations = session_actor_closeout_mutations(
            &pending_done_ids,
            &pending_gated_ids,
            &pending_kept_open_ids,
            &reaped_pending_ids,
        );

        assert_eq!(
            mutations,
            vec![
                SessionActorCloseoutMutation {
                    item_id: "done-1",
                    mutation_kind: "backlog_completion",
                    status: "done",
                },
                SessionActorCloseoutMutation {
                    item_id: "done-2",
                    mutation_kind: "backlog_completion",
                    status: "done",
                },
                SessionActorCloseoutMutation {
                    item_id: "gated-1",
                    mutation_kind: "backlog_completion",
                    status: "gated",
                },
                SessionActorCloseoutMutation {
                    item_id: "kept-1",
                    mutation_kind: "backlog_completion",
                    status: "kept_open",
                },
                SessionActorCloseoutMutation {
                    item_id: "reaped-1",
                    mutation_kind: "backlog_completion",
                    status: "reaped",
                },
            ]
        );
    }

    // `#dispatchgateleak`: an unproven dispatch row is only cleared by
    // `mark_open_dispatches_consumed` on an actor `Ready` transition, so a killed
    // pane / crashed harness leaves it open forever. Because the gate is
    // project-wide, ONE leaked row pinned the controller's idle self-recycle false
    // for every document — live repro 2026-07-18: 18 rows aged 34-50h kept a stale
    // `controller serve` alive across two days, so a freshly-installed binary could
    // never be promoted.
    /// `#netadv5` R8: the first applied outcome per key wins and survives;
    /// a racing duplicate cannot overwrite it.
    #[test]
    fn dispatch_request_key_records_first_outcome_durably() -> Result<()> {
        let conn = Connection::open_in_memory()?;
        initialize_state_db(&conn)?;
        assert_eq!(load_dispatch_request_outcome(&conn, "doc", "k1")?, None);
        record_dispatch_request_outcome(&conn, "doc", "k1", "{\"first\":1}")?;
        record_dispatch_request_outcome(&conn, "doc", "k1", "{\"second\":2}")?;
        assert_eq!(
            load_dispatch_request_outcome(&conn, "doc", "k1")?.as_deref(),
            Some("{\"first\":1}")
        );
        assert_eq!(load_dispatch_request_outcome(&conn, "other", "k1")?, None);
        Ok(())
    }

    #[test]
    fn stale_unproven_dispatch_does_not_pin_the_recycle_gate() -> Result<()> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(
            r#"
            CREATE TABLE dispatch_attempts (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                document_id TEXT NOT NULL,
                generation INTEGER NOT NULL,
                command_kind TEXT NOT NULL,
                accepted_stage TEXT,
                failed_stage TEXT,
                diagnostic_payload TEXT,
                result_status TEXT,
                proof_scope TEXT,
                dispatch_start_proven INTEGER NOT NULL DEFAULT 0,
                timestamp INTEGER NOT NULL
            );
            "#,
        )?;
        let now = 1_000_000i64;
        let insert = |ts: i64| -> Result<()> {
            conn.execute(
                "INSERT INTO dispatch_attempts \
                 (document_id, generation, command_kind, result_status, dispatch_start_proven, timestamp) \
                 VALUES ('doc', 1, 'run', 'accepted', 0, ?1)",
                [ts],
            )?;
            Ok(())
        };

        // Leaked row well past the horizon must NOT pin the gate.
        insert(now - OPEN_DISPATCH_IN_FLIGHT_HORIZON_SECS - 1)?;
        assert!(
            !has_any_open_in_flight_dispatch_as_of(&conn, now)?,
            "a dispatch older than the in-flight horizon is leaked state, not in-flight work"
        );

        // A genuinely in-flight dispatch inside the horizon still pins it.
        insert(now - 5)?;
        assert!(
            has_any_open_in_flight_dispatch_as_of(&conn, now)?,
            "a recent unproven dispatch must still block the controller idle self-recycle"
        );
        Ok(())
    }

    /// `#idledispatchstack`: `Ready` is ambiguous — it is both post-turn idle and the
    /// pre-turn idle of a trigger that is submitted but has not started. Live repro
    /// 2026-09-12 on `tasks/fpe.md`: receipt opened 02:08:33, trigger submitted
    /// 02:08:35, actor still idle at 02:09:06 (33s) which released it, turn went busy
    /// 02:09:07, duplicate dispatch admitted 02:09:12.
    #[test]
    fn a_ready_projection_does_not_consume_a_dispatch_whose_turn_never_started() -> Result<()> {
        let conn = dispatch_attempts_fixture()?;
        let now = 1_000_000i64;
        // The 2026-09-12 timings, to the second.
        insert_open_dispatch(&conn, "doc", now - 33, "accepted")?;

        assert_eq!(
            mark_open_dispatches_consumed_as_of(&conn, "doc", now)?,
            0,
            "a 33s-old receipt with no observed turn is pre-turn, not consumed"
        );
        assert!(
            has_open_in_flight_dispatch(&conn, "doc", 1)?,
            "the receipt must keep blocking a duplicate dispatch into the same composer"
        );

        // The turn then starts, runs, and ends — the normal sequence still releases.
        assert_eq!(mark_open_dispatches_turn_started(&conn, "doc")?, 1);
        assert_eq!(
            mark_open_dispatches_consumed_as_of(&conn, "doc", now)?,
            1,
            "an observed turn reaching Ready consumes its receipt immediately"
        );
        assert!(!has_open_in_flight_dispatch(&conn, "doc", 1)?);
        Ok(())
    }

    /// GH #232: only an observed, unsettled turn counts as a
    /// running dispatch turn. A terminal receipt ends this observation;
    /// elapsed time cannot turn it into a pre-start or settled receipt.
    #[test]
    fn running_dispatch_turn_survives_the_pre_start_horizon() -> Result<()> {
        let conn = dispatch_attempts_fixture()?;
        let now = 1_000_000i64;
        insert_open_dispatch(&conn, "doc", now - 5, "accepted")?;
        assert!(
            !has_running_dispatch_turn_as_of(&conn, "doc", now)?,
            "a pre-turn receipt is not a running turn"
        );

        assert_eq!(mark_open_dispatches_turn_started(&conn, "doc")?, 1);
        assert!(has_running_dispatch_turn_as_of(&conn, "doc", now)?);
        assert!(
            !has_running_dispatch_turn_as_of(&conn, "other-doc", now)?,
            "another document's running turn does not count"
        );
        assert!(
            has_running_dispatch_turn_as_of(
                &conn,
                "doc",
                now + OPEN_DISPATCH_IN_FLIGHT_HORIZON_SECS + 10
            )?,
            "a running receipt survives the pre-start horizon"
        );
        let late = now + OPEN_DISPATCH_IN_FLIGHT_HORIZON_SECS + 10;
        assert_eq!(
            open_dispatch_turn_as_of(&conn, "doc", late)?,
            Some(OpenDispatchTurn::Running)
        );
        assert!(has_any_open_in_flight_dispatch_as_of(&conn, late)?);
        assert_eq!(
            sweep_open_dispatches_past_pre_turn_grace_as_of(&conn, "doc", late)?,
            0
        );

        assert_eq!(mark_open_dispatches_consumed_as_of(&conn, "doc", late)?, 1);
        assert!(
            !has_running_dispatch_turn_as_of(&conn, "doc", now)?,
            "a Ready-settled turn is no longer running"
        );
        Ok(())
    }

    /// `#sdkclearwedge` replay (haiven-dev `tasks/sdk.md`, receipt 3327): a route
    /// `dispatch_only_reopen` at 04:30:20 was promoted to `running` by the turn's
    /// preflight at 04:30:21; the operator cancelled before the prompt persisted
    /// and the actor never left `Ready`, so no `Ready` edge could settle it. The
    /// harness-proven turn end settles exactly the receipts dispatched at or
    /// before the retired lease, never a newer turn's.
    #[test]
    fn harness_proven_turn_end_settles_only_its_own_running_receipt() -> Result<()> {
        let conn = dispatch_attempts_fixture()?;
        let dispatched = 1_791_693_020i64;
        let lease_written = dispatched + 1;
        insert_open_dispatch(&conn, "doc", dispatched, "accepted")?;
        assert_eq!(mark_open_dispatches_turn_started(&conn, "doc")?, 1);
        assert!(has_running_dispatch_turn_as_of(
            &conn,
            "doc",
            dispatched + 60
        )?);

        insert_open_dispatch(&conn, "other-doc", dispatched, "accepted")?;
        assert_eq!(mark_open_dispatches_turn_started(&conn, "other-doc")?, 1);

        // A lease older than the dispatch belongs to an earlier turn.
        assert_eq!(
            settle_running_dispatch_turns_started_at_or_before(&conn, "doc", dispatched - 1)?,
            0
        );
        assert_eq!(
            settle_running_dispatch_turns_started_at_or_before(&conn, "doc", lease_written)?,
            1
        );
        assert!(!has_running_dispatch_turn_as_of(
            &conn,
            "doc",
            dispatched + 60
        )?);
        assert!(
            has_running_dispatch_turn_as_of(&conn, "other-doc", dispatched + 60)?,
            "another document's running turn is untouched"
        );
        assert_eq!(
            settle_running_dispatch_turns_started_at_or_before(&conn, "doc", lease_written)?,
            0,
            "idempotent"
        );
        Ok(())
    }

    /// `#codexclearwedge` replay (agent-loop `tasks/software/lazily.md`, pane
    /// %121, 2026-10-12): Run Agent Doc's `dispatch_only_reopen` was accepted at
    /// 09:58:08, Codex's `UserPromptSubmit` hook wrote the lease at 09:58:13 and
    /// the operator pressed Ctrl+C at 09:58:14, before the turn's preflight
    /// promoted the receipt. The guard retired the lease with
    /// `settled_dispatches=0`, and the still-`accepted` receipt held
    /// `dispatch_turn_pending` until the 120s pre-turn grace expired. The
    /// harness-ended settle must take that receipt, and only that one.
    #[test]
    fn harness_ended_turn_settles_its_unpromoted_receipt() -> Result<()> {
        let conn = dispatch_attempts_fixture()?;
        let dispatched = 1_791_799_088i64;
        let lease_written = dispatched + 5;
        insert_open_dispatch(&conn, "doc", dispatched, "accepted")?;
        // A second stacked trigger accepted before the lease, and one after.
        insert_open_dispatch(&conn, "doc", dispatched + 1, "accepted")?;
        insert_open_dispatch(&conn, "doc", lease_written + 1, "accepted")?;
        // An operator command receipt is never a dispatched turn.
        conn.execute(
            "INSERT INTO dispatch_attempts \
             (document_id, generation, command_kind, result_status, dispatch_start_proven, timestamp) \
             VALUES ('doc', 1, 'session_clear', 'accepted', 0, ?1)",
            params![dispatched - 1],
        )?;
        let now = lease_written + 7;
        assert!(has_pending_dispatch_turn_as_of(&conn, "doc", now)?);
        assert!(!has_running_dispatch_turn_as_of(&conn, "doc", now)?);

        // A lease older than every dispatch belongs to an earlier turn.
        assert_eq!(
            settle_harness_ended_dispatch_turn_at_or_before(&conn, "doc", dispatched - 2)?,
            0
        );
        assert_eq!(
            settle_harness_ended_dispatch_turn_at_or_before(&conn, "doc", lease_written)?,
            1,
            "one turn settles one receipt"
        );
        let open: Vec<(String, i64)> = conn
            .prepare(
                "SELECT command_kind, timestamp FROM dispatch_attempts \
                 WHERE document_id = 'doc' AND dispatch_start_proven = 0 ORDER BY timestamp",
            )?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<std::result::Result<_, _>>()?;
        assert_eq!(
            open,
            vec![
                ("session_clear".to_string(), dispatched - 1),
                ("run".to_string(), dispatched + 1),
                ("run".to_string(), lease_written + 1),
            ],
            "only the oldest dispatch at or before the lease is settled"
        );

        // When the turn's preflight DID promote a receipt, that receipt is the
        // turn's and no pending one is taken with it.
        let conn = dispatch_attempts_fixture()?;
        insert_open_dispatch(&conn, "doc", dispatched, "accepted")?;
        assert_eq!(mark_open_dispatches_turn_started(&conn, "doc")?, 1);
        insert_open_dispatch(&conn, "doc", dispatched + 1, "accepted")?;
        assert_eq!(
            settle_harness_ended_dispatch_turn_at_or_before(&conn, "doc", lease_written)?,
            1
        );
        assert!(!has_running_dispatch_turn_as_of(&conn, "doc", now)?);
        assert!(
            has_pending_dispatch_turn_as_of(&conn, "doc", now)?,
            "the stacked trigger behind the running turn stays pending"
        );
        Ok(())
    }

    /// GH #317 replay (agent-loop, pane %50, 2026-10-20): Run Agent Doc's
    /// `dispatch_only_reopen` was accepted at 01:58:23 and its trigger typed at
    /// 01:58:24, but it never became a turn. Clear Session Context withdrew the
    /// trigger from the composer at 01:58:32 and was still refused on
    /// `dispatch_turn_pending`, because nothing settled the never-started
    /// receipt. The withdrawal settles it — exactly one, never a running turn's.
    #[test]
    fn a_withdrawn_unsubmitted_trigger_settles_its_pending_receipt() -> Result<()> {
        let conn = dispatch_attempts_fixture()?;
        let accepted = 1_792_461_503i64; // 2026-10-20 01:58:23Z
        let withdrawn_at = accepted + 9;
        insert_open_dispatch(&conn, "doc", accepted, "accepted")?;
        // An operator command receipt (the clear itself) is never a dispatch.
        conn.execute(
            "INSERT INTO dispatch_attempts \
             (document_id, generation, command_kind, result_status, dispatch_start_proven, timestamp) \
             VALUES ('doc', 6, 'session_clear', 'accepted', 0, ?1)",
            params![accepted + 2],
        )?;
        insert_open_dispatch(&conn, "other-doc", accepted, "accepted")?;
        assert!(has_pending_dispatch_turn_as_of(&conn, "doc", withdrawn_at)?);

        // A withdrawal older than every dispatch settles nothing.
        assert_eq!(
            settle_withdrawn_unsubmitted_dispatch_turn_at_or_before(&conn, "doc", accepted - 1)?,
            0
        );
        assert_eq!(
            settle_withdrawn_unsubmitted_dispatch_turn_at_or_before(&conn, "doc", withdrawn_at)?,
            1
        );
        assert!(
            !has_pending_dispatch_turn_as_of(&conn, "doc", withdrawn_at + 4)?,
            "the next Clear press no longer reads dispatch_turn_pending"
        );
        assert_eq!(
            oldest_open_dispatch_turn_at(&conn, "doc", withdrawn_at + 4)?,
            None
        );
        assert!(
            has_pending_dispatch_turn_as_of(&conn, "other-doc", withdrawn_at)?,
            "another document's dispatch is untouched"
        );
        assert_eq!(
            settle_withdrawn_unsubmitted_dispatch_turn_at_or_before(&conn, "doc", withdrawn_at)?,
            0,
            "idempotent: the operator receipt is never taken"
        );

        // One withdrawal settles one receipt: a stacked second trigger stays
        // pending, and a turn that did start (`running`) is never settled here.
        let conn = dispatch_attempts_fixture()?;
        insert_open_dispatch(&conn, "doc", accepted, "accepted")?;
        insert_open_dispatch(&conn, "doc", accepted + 1, "accepted")?;
        assert_eq!(
            settle_withdrawn_unsubmitted_dispatch_turn_at_or_before(&conn, "doc", withdrawn_at)?,
            1
        );
        assert!(has_pending_dispatch_turn_as_of(&conn, "doc", withdrawn_at)?);
        let conn = dispatch_attempts_fixture()?;
        insert_open_dispatch(&conn, "doc", accepted, "accepted")?;
        assert_eq!(mark_open_dispatches_turn_started(&conn, "doc")?, 1);
        assert_eq!(
            settle_withdrawn_unsubmitted_dispatch_turn_at_or_before(&conn, "doc", withdrawn_at)?,
            0
        );
        assert!(has_running_dispatch_turn_as_of(&conn, "doc", withdrawn_at)?);
        Ok(())
    }

    /// A promoted row stays inside the open set, so neither gate changes meaning while
    /// the turn runs.
    #[test]
    fn a_running_dispatch_still_pins_both_in_flight_gates() -> Result<()> {
        let conn = dispatch_attempts_fixture()?;
        let now = 1_000_000i64;
        insert_open_dispatch(&conn, "doc", now - 5, "accepted")?;
        assert_eq!(mark_open_dispatches_turn_started(&conn, "doc")?, 1);

        assert!(has_open_in_flight_dispatch(&conn, "doc", 1)?);
        assert!(has_any_open_in_flight_dispatch_as_of(&conn, now)?);
        Ok(())
    }

    /// `#idledispatchstack`: the hold must be bounded. Unlike the project-wide recycle
    /// gate, `has_open_in_flight_dispatch` has no staleness horizon of its own, so a
    /// trigger that is genuinely lost (killed pane, crashed harness) would otherwise
    /// block every later dispatch for that document forever — a wedge strictly worse
    /// than the duplicate it prevents.
    #[test]
    fn a_lost_trigger_is_released_once_past_the_pre_turn_grace() -> Result<()> {
        let conn = dispatch_attempts_fixture()?;
        let now = 1_000_000i64;
        insert_open_dispatch(
            &conn,
            "doc",
            now - DISPATCH_PRE_TURN_GRACE_SECS - 1,
            "accepted",
        )?;

        assert_eq!(
            mark_open_dispatches_consumed_as_of(&conn, "doc", now)?,
            1,
            "a receipt past the pre-turn grace with no observed turn is lost, not pending"
        );
        assert!(!has_open_in_flight_dispatch(&conn, "doc", 1)?);
        Ok(())
    }

    /// A dispatch into an already-busy actor is recorded `queued`, and that shape needs
    /// the same turn-start promotion as `accepted`.
    #[test]
    fn a_queued_dispatch_is_promoted_by_an_observed_turn_too() -> Result<()> {
        let conn = dispatch_attempts_fixture()?;
        let now = 1_000_000i64;
        insert_open_dispatch(&conn, "doc", now - 10, "queued")?;

        assert_eq!(mark_open_dispatches_consumed_as_of(&conn, "doc", now)?, 0);
        assert_eq!(mark_open_dispatches_turn_started(&conn, "doc")?, 1);
        assert_eq!(mark_open_dispatches_consumed_as_of(&conn, "doc", now)?, 1);
        Ok(())
    }

    /// Turn-start promotion is document-scoped: a concurrent pane's turn must not
    /// vouch for another document's pre-turn receipt.
    #[test]
    fn turn_start_promotion_does_not_cross_documents() -> Result<()> {
        let conn = dispatch_attempts_fixture()?;
        let now = 1_000_000i64;
        insert_open_dispatch(&conn, "doc-a", now - 20, "accepted")?;
        insert_open_dispatch(&conn, "doc-b", now - 20, "accepted")?;

        assert_eq!(mark_open_dispatches_turn_started(&conn, "doc-a")?, 1);
        assert_eq!(
            mark_open_dispatches_consumed_as_of(&conn, "doc-b", now)?,
            0,
            "doc-b's receipt has no observed turn of its own"
        );
        assert_eq!(mark_open_dispatches_consumed_as_of(&conn, "doc-a", now)?, 1);
        Ok(())
    }

    /// An already-consumed or failed receipt is never re-promoted or re-released.
    #[test]
    fn turn_start_and_consume_ignore_closed_receipts() -> Result<()> {
        let conn = dispatch_attempts_fixture()?;
        let now = 1_000_000i64;
        conn.execute(
            "INSERT INTO dispatch_attempts \
             (document_id, generation, command_kind, result_status, dispatch_start_proven, timestamp) \
             VALUES ('doc', 1, 'run', 'accepted', 1, ?1)",
            [now - 5],
        )?;
        conn.execute(
            "INSERT INTO dispatch_attempts \
             (document_id, generation, command_kind, failed_stage, result_status, dispatch_start_proven, timestamp) \
             VALUES ('doc', 1, 'run', 'submit', 'accepted', 0, ?1)",
            [now - 5],
        )?;

        assert_eq!(mark_open_dispatches_turn_started(&conn, "doc")?, 0);
        assert_eq!(mark_open_dispatches_consumed_as_of(&conn, "doc", now)?, 0);
        Ok(())
    }

    /// `#dispatchreceiptperturn`: two receipts can legitimately be open at once — an
    /// operator reopen deliberately bypasses in-flight coalescing — and one observed
    /// turn used to promote AND release both, vouching for a trigger still sitting
    /// unsubmitted in the composer. Each transition must settle exactly the receipt it
    /// belongs to.
    #[test]
    fn one_observed_turn_settles_exactly_one_of_two_open_receipts() -> Result<()> {
        let conn = dispatch_attempts_fixture()?;
        let now = 1_000_000i64;
        insert_open_dispatch(&conn, "doc", now - 20, "accepted")?;
        insert_open_dispatch(&conn, "doc", now - 10, "accepted")?;

        // The first turn starts. Only the older receipt — the one whose trigger a
        // stacked composer runs first — records a live turn.
        assert_eq!(mark_open_dispatches_turn_started(&conn, "doc")?, 1);
        assert_eq!(receipt_status(&conn, 1)?, "running");
        assert_eq!(
            receipt_status(&conn, 2)?,
            "accepted",
            "the reopen's receipt has no turn of its own yet"
        );

        // It ends. Only that receipt is released; the reopen still blocks a duplicate
        // dispatch into the same composer.
        assert_eq!(mark_open_dispatches_consumed_as_of(&conn, "doc", now)?, 1);
        assert!(receipt_proven(&conn, 1)?);
        assert!(
            !receipt_proven(&conn, 2)?,
            "a turn that never ran must not release the reopen's receipt"
        );
        assert!(has_open_in_flight_dispatch(&conn, "doc", 1)?);

        // The reopen's own turn then starts and ends on its own receipt.
        assert_eq!(mark_open_dispatches_turn_started(&conn, "doc")?, 1);
        assert_eq!(receipt_status(&conn, 2)?, "running");
        assert_eq!(mark_open_dispatches_consumed_as_of(&conn, "doc", now)?, 1);
        assert!(receipt_proven(&conn, 2)?);
        assert!(!has_open_in_flight_dispatch(&conn, "doc", 1)?);
        Ok(())
    }

    /// Two edges promote for the SAME turn: the `caller=dispatch` `Busy` transition
    /// and `mark_dispatch_turn_started_for_file` from the turn's own preflight
    /// (`#dispatchturnstartreceipt`). Promoting every open row made the second a
    /// natural no-op; narrowed to one receipt it would instead promote the NEXT one
    /// and claim a turn that has not started. The idempotence has to be deliberate.
    #[test]
    fn a_second_promotion_edge_for_the_same_turn_promotes_nothing() -> Result<()> {
        let conn = dispatch_attempts_fixture()?;
        let now = 1_000_000i64;
        insert_open_dispatch(&conn, "doc", now - 20, "accepted")?;
        insert_open_dispatch(&conn, "doc", now - 10, "accepted")?;

        assert_eq!(mark_open_dispatches_turn_started(&conn, "doc")?, 1);
        assert_eq!(
            mark_open_dispatches_turn_started(&conn, "doc")?,
            0,
            "the turn is already accounted for by a live receipt"
        );
        assert_eq!(
            receipt_status(&conn, 2)?,
            "accepted",
            "a second promotion edge must not start the next receipt's turn"
        );
        Ok(())
    }

    /// A state ledger written by a pre-`#dispatchreceiptperturn` binary can already
    /// hold TWO `running` rows for one document, because promote-every-row is exactly
    /// what put them there. An upgraded binary reading that ledger must still settle
    /// one receipt per `Ready`, or it inherits the same over-release on the first turn
    /// after the upgrade.
    #[test]
    fn a_legacy_ledger_with_two_running_receipts_releases_one_per_ready() -> Result<()> {
        let conn = dispatch_attempts_fixture()?;
        let now = 1_000_000i64;
        insert_open_dispatch(&conn, "doc", now - 20, "running")?;
        insert_open_dispatch(&conn, "doc", now - 10, "running")?;

        assert_eq!(
            mark_open_dispatches_consumed_as_of(&conn, "doc", now)?,
            1,
            "one Ready ends one turn, whatever the ledger inherited"
        );
        assert!(receipt_proven(&conn, 1)?);
        assert!(!receipt_proven(&conn, 2)?);

        assert_eq!(mark_open_dispatches_consumed_as_of(&conn, "doc", now)?, 1);
        assert!(receipt_proven(&conn, 2)?);
        Ok(())
    }

    /// The leak bound is a sweep, not a turn settlement: several lost triggers are
    /// released together so none can wedge the per-generation coalescing gate, which
    /// has no staleness horizon of its own.
    #[test]
    fn the_pre_turn_grace_sweep_still_releases_every_lost_trigger_at_once() -> Result<()> {
        let conn = dispatch_attempts_fixture()?;
        let now = 1_000_000i64;
        let stale = now - DISPATCH_PRE_TURN_GRACE_SECS - 1;
        insert_open_dispatch(&conn, "doc", stale, "accepted")?;
        insert_open_dispatch(&conn, "doc", stale, "queued")?;

        assert_eq!(
            mark_open_dispatches_consumed_as_of(&conn, "doc", now)?,
            2,
            "every receipt past the pre-turn grace is lost, not pending"
        );
        assert!(!has_open_in_flight_dispatch(&conn, "doc", 1)?);
        Ok(())
    }

    /// A settled receipt must not also be counted by the staleness sweep in the same
    /// call — the two arms write the same column.
    #[test]
    fn a_stale_running_receipt_is_released_exactly_once() -> Result<()> {
        let conn = dispatch_attempts_fixture()?;
        let now = 1_000_000i64;
        insert_open_dispatch(
            &conn,
            "doc",
            now - DISPATCH_PRE_TURN_GRACE_SECS - 1,
            "running",
        )?;

        assert_eq!(mark_open_dispatches_consumed_as_of(&conn, "doc", now)?, 1);
        assert_eq!(mark_open_dispatches_consumed_as_of(&conn, "doc", now)?, 0);
        Ok(())
    }

    /// `#clearqueuedliveturn`: the harness turn-end hook settles the `running`
    /// receipt of the document whose actor runs in that pane — and nothing
    /// else: not a receipt dispatched after the ended turn started, not another
    /// pane's document, not a receipt whose turn never started.
    #[test]
    fn a_pane_turn_end_settles_only_that_panes_started_receipts() -> Result<()> {
        let conn = dispatch_attempts_fixture()?;
        conn.execute_batch(
            r#"
            CREATE TABLE documents (document_id TEXT PRIMARY KEY, pane_id TEXT NOT NULL);
            INSERT INTO documents (document_id, pane_id) VALUES ('doc', '%149'), ('other', '%7');
            "#,
        )?;
        let turn_started_at = 1_000_000i64;
        insert_open_dispatch(&conn, "doc", turn_started_at - 5, "running")?; // 1: this turn
        insert_open_dispatch(&conn, "doc", turn_started_at + 5, "running")?; // 2: a newer turn
        insert_open_dispatch(&conn, "doc", turn_started_at - 5, "accepted")?; // 3: never started
        insert_open_dispatch(&conn, "other", turn_started_at - 5, "running")?; // 4: other pane

        assert!(has_running_dispatch_turn_as_of(
            &conn,
            "doc",
            turn_started_at
        )?);
        assert_eq!(
            settle_running_dispatch_turns_for_pane_started_at_or_before(
                &conn,
                "%149",
                turn_started_at
            )?,
            1
        );
        assert!(receipt_proven(&conn, 1)?);
        assert!(
            !receipt_proven(&conn, 2)?,
            "a newer turn's receipt stays live"
        );
        assert!(
            !receipt_proven(&conn, 3)?,
            "an unstarted trigger is not this turn"
        );
        assert!(
            !receipt_proven(&conn, 4)?,
            "another pane's turn did not end"
        );
        assert_eq!(
            settle_running_dispatch_turns_for_pane_started_at_or_before(
                &conn,
                "%149",
                turn_started_at
            )?,
            0,
            "idempotent"
        );
        assert_eq!(
            settle_running_dispatch_turns_for_pane_started_at_or_before(
                &conn,
                "%404",
                turn_started_at
            )?,
            0,
            "a pane no actor owns settles nothing"
        );
        Ok(())
    }

    /// `#infraclearsession`: the pane-scoped harness-ended settle takes, per
    /// document whose actor runs in that pane, the `running` receipts first,
    /// else exactly the oldest unpromoted non-operator receipt at or before the
    /// ended turn's lease — never a newer turn's, an operator command's, or
    /// another pane's.
    #[test]
    fn a_pane_harness_ended_turn_settles_one_receipt_per_document() -> Result<()> {
        let conn = dispatch_attempts_fixture()?;
        conn.execute_batch(
            r#"
            CREATE TABLE documents (document_id TEXT PRIMARY KEY, pane_id TEXT NOT NULL);
            INSERT INTO documents (document_id, pane_id) VALUES ('doc', '%152'), ('other', '%7');
            "#,
        )?;
        let lease = 1_791_817_559i64;
        insert_open_dispatch(&conn, "doc", lease - 1, "accepted")?; // 1: this turn's, unpromoted
        insert_open_dispatch(&conn, "doc", lease, "accepted")?; // 2: stacked behind it
        insert_open_dispatch(&conn, "doc", lease + 40, "accepted")?; // 3: a newer turn
        insert_open_dispatch(&conn, "other", lease - 1, "accepted")?; // 4: other pane
        conn.execute(
            "INSERT INTO dispatch_attempts \
             (document_id, generation, command_kind, result_status, dispatch_start_proven, timestamp) \
             VALUES ('doc', 1, 'session_clear', 'accepted', 0, ?1)",
            params![lease - 2],
        )?; // 5: an operator command

        assert_eq!(
            settle_harness_ended_dispatch_turn_for_pane_at_or_before(&conn, "%152", lease)?,
            1
        );
        assert!(receipt_proven(&conn, 1)?);
        assert!(!receipt_proven(&conn, 2)?, "one turn settles one receipt");
        assert!(!receipt_proven(&conn, 3)?, "a newer turn's receipt stays");
        assert!(
            !receipt_proven(&conn, 4)?,
            "another pane's turn did not end"
        );
        assert!(
            !receipt_proven(&conn, 5)?,
            "an operator command is no dispatch"
        );

        // A promoted receipt is the turn's; no pending one is taken with it.
        assert_eq!(mark_open_dispatches_turn_started(&conn, "doc")?, 1);
        assert_eq!(
            settle_harness_ended_dispatch_turn_for_pane_at_or_before(&conn, "%152", lease)?,
            1
        );
        assert!(receipt_proven(&conn, 2)?);
        assert!(!receipt_proven(&conn, 3)?);
        assert_eq!(
            settle_harness_ended_dispatch_turn_for_pane_at_or_before(&conn, "%404", lease)?,
            0,
            "a pane no actor owns settles nothing"
        );
        Ok(())
    }

    /// `#clearqueuedliveturn`: an accepted dispatch whose turn has not started
    /// is pending inside the pre-turn grace only; operator command receipts and
    /// started or settled receipts are not pending dispatches.
    #[test]
    fn a_pending_dispatch_is_an_accepted_unstarted_trigger_inside_the_grace() -> Result<()> {
        let conn = dispatch_attempts_fixture()?;
        let now = 1_000_000i64;
        assert!(!has_pending_dispatch_turn_as_of(&conn, "doc", now)?);
        conn.execute(
            "INSERT INTO dispatch_attempts (document_id, generation, command_kind, result_status, dispatch_start_proven, timestamp) \
             VALUES ('doc', 1, 'session_clear', 'accepted', 0, ?1)",
            params![now - 1],
        )?;
        assert!(
            !has_pending_dispatch_turn_as_of(&conn, "doc", now)?,
            "an operator clear's own receipt is not a dispatch"
        );
        insert_open_dispatch(&conn, "doc", now - 3, "accepted")?;
        assert!(has_pending_dispatch_turn_as_of(&conn, "doc", now)?);
        assert!(
            !has_pending_dispatch_turn_as_of(&conn, "doc", now + DISPATCH_PRE_TURN_GRACE_SECS)?,
            "a trigger that never started is lost after the pre-turn grace"
        );
        assert_eq!(mark_open_dispatches_turn_started(&conn, "doc")?, 1);
        assert!(
            !has_pending_dispatch_turn_as_of(&conn, "doc", now)?,
            "a started turn is running, not pending"
        );
        Ok(())
    }

    /// `#clearqueuedciflake`: the one-snapshot read agrees with the running and
    /// pending reads at every receipt state, so a turn's `accepted` ->
    /// `running` promotion is seen as one or the other, never as neither.
    #[test]
    fn open_dispatch_turn_reads_running_or_pending_in_one_snapshot() -> Result<()> {
        let conn = dispatch_attempts_fixture()?;
        let now = 1_000_000i64;
        let agrees = |now: i64| -> Result<Option<OpenDispatchTurn>> {
            let snapshot = open_dispatch_turn_as_of(&conn, "doc", now)?;
            let expected = if has_running_dispatch_turn_as_of(&conn, "doc", now)? {
                Some(OpenDispatchTurn::Running)
            } else if has_pending_dispatch_turn_as_of(&conn, "doc", now)? {
                Some(OpenDispatchTurn::Pending)
            } else {
                None
            };
            assert_eq!(snapshot, expected, "at now={now}");
            Ok(snapshot)
        };
        assert_eq!(agrees(now)?, None);
        conn.execute(
            "INSERT INTO dispatch_attempts (document_id, generation, command_kind, result_status, dispatch_start_proven, timestamp) \
             VALUES ('doc', 1, 'session_clear', 'accepted', 0, ?1)",
            params![now - 1],
        )?;
        assert_eq!(agrees(now)?, None, "an operator clear's own receipt");
        insert_open_dispatch(&conn, "doc", now - 3, "accepted")?;
        assert_eq!(agrees(now)?, Some(OpenDispatchTurn::Pending));
        assert_eq!(
            agrees(now + DISPATCH_PRE_TURN_GRACE_SECS)?,
            None,
            "a trigger that never started is lost after the pre-turn grace"
        );
        assert_eq!(mark_open_dispatches_turn_started(&conn, "doc")?, 1);
        assert_eq!(agrees(now)?, Some(OpenDispatchTurn::Running));
        assert_eq!(
            agrees(now + DISPATCH_PRE_TURN_GRACE_SECS)?,
            Some(OpenDispatchTurn::Running),
            "a running turn outlives the pre-turn grace"
        );
        assert_eq!(
            agrees(now + OPEN_DISPATCH_IN_FLIGHT_HORIZON_SECS)?,
            Some(OpenDispatchTurn::Running),
            "an observed turn keeps its receipt until it ends"
        );
        insert_open_dispatch(&conn, "doc", now - 2, "accepted")?;
        assert_eq!(
            agrees(now)?,
            Some(OpenDispatchTurn::Running),
            "running wins over a newer accepted dispatch"
        );
        assert!(open_dispatch_turn_as_of(&conn, "other-doc", now)?.is_none());
        Ok(())
    }

    /// `#clearqueuedliveturn`: Clear → Run Agent Doc. The turn's preflight
    /// promotes the dispatch it belongs to, never the older Clear press's
    /// operator-command receipt.
    #[test]
    fn a_turn_start_never_promotes_an_operator_command_receipt() -> Result<()> {
        let conn = dispatch_attempts_fixture()?;
        let now = 1_000_000i64;
        conn.execute(
            "INSERT INTO dispatch_attempts (document_id, generation, command_kind, result_status, dispatch_start_proven, timestamp) \
             VALUES ('doc', 1, 'session_clear', 'accepted', 0, ?1)",
            params![now - 30],
        )?;
        insert_open_dispatch(&conn, "doc", now - 3, "accepted")?;
        assert_eq!(mark_open_dispatches_turn_started(&conn, "doc")?, 1);
        assert_eq!(receipt_status(&conn, 1)?, "accepted");
        assert_eq!(receipt_status(&conn, 2)?, "running");
        Ok(())
    }

    #[test]
    fn an_open_dispatch_between_the_turn_start_and_the_press_is_found() -> Result<()> {
        let conn = dispatch_attempts_fixture()?;
        let now = 1_000_000i64;
        insert_open_dispatch(&conn, "doc", now - 10, "running")?;
        assert!(has_open_dispatch_accepted_between(
            &conn,
            "doc",
            now - 11,
            now - 10,
            now
        )?);
        assert!(
            !has_open_dispatch_accepted_between(&conn, "doc", now - 11, now - 11, now)?,
            "accepted after the press"
        );
        assert!(
            !has_open_dispatch_accepted_between(&conn, "doc", now - 10, now, now)?,
            "the clear's own turn's dispatch is excluded"
        );
        assert_eq!(
            settle_running_dispatch_turns_started_at_or_before(&conn, "doc", now)?,
            1
        );
        assert!(
            !has_open_dispatch_accepted_between(&conn, "doc", now - 11, now, now)?,
            "a settled dispatch is not open"
        );
        Ok(())
    }

    #[test]
    fn the_oldest_open_dispatch_turn_is_reported_for_operator_feedback() -> Result<()> {
        let conn = dispatch_attempts_fixture()?;
        let now = 1_000_000i64;
        assert_eq!(oldest_open_dispatch_turn_at(&conn, "doc", now)?, None);
        insert_open_dispatch(&conn, "doc", now - 600, "running")?;
        insert_open_dispatch(&conn, "doc", now - 5, "accepted")?;
        insert_open_dispatch(
            &conn,
            "doc",
            now - DISPATCH_PRE_TURN_GRACE_SECS - 1,
            "accepted",
        )?;
        assert_eq!(
            oldest_open_dispatch_turn_at(&conn, "doc", now)?,
            Some(now - 600)
        );
        Ok(())
    }

    fn receipt_status(conn: &Connection, id: i64) -> Result<String> {
        Ok(conn.query_row(
            "SELECT COALESCE(result_status, '') FROM dispatch_attempts WHERE id = ?1",
            [id],
            |row| row.get(0),
        )?)
    }

    fn receipt_proven(conn: &Connection, id: i64) -> Result<bool> {
        let proven: i64 = conn.query_row(
            "SELECT dispatch_start_proven FROM dispatch_attempts WHERE id = ?1",
            [id],
            |row| row.get(0),
        )?;
        Ok(proven == 1)
    }

    fn dispatch_attempts_fixture() -> Result<Connection> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(
            r#"
            CREATE TABLE dispatch_attempts (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                document_id TEXT NOT NULL,
                generation INTEGER NOT NULL,
                command_kind TEXT NOT NULL,
                accepted_stage TEXT,
                failed_stage TEXT,
                diagnostic_payload TEXT,
                result_status TEXT,
                proof_scope TEXT,
                dispatch_start_proven INTEGER NOT NULL DEFAULT 0,
                timestamp INTEGER NOT NULL
            );
            "#,
        )?;
        Ok(conn)
    }

    fn insert_open_dispatch(
        conn: &Connection,
        document_id: &str,
        timestamp: i64,
        result_status: &str,
    ) -> Result<()> {
        conn.execute(
            "INSERT INTO dispatch_attempts \
             (document_id, generation, command_kind, result_status, dispatch_start_proven, timestamp) \
             VALUES (?1, 1, 'run', ?2, 0, ?3)",
            params![document_id, result_status, timestamp],
        )?;
        Ok(())
    }

    // `#authorityfactretention`: `document_authority_observed` is pure telemetry
    // that only updates `latest_authority`. The hot read paths already exclude it,
    // but nothing bounded the TABLE — live repro 2026-07-18 had 170,215 of 176,268
    // rows (96.6%) as this fact, a 416MB table in a 477MB state.db.
    #[test]
    fn authority_observation_prune_caps_telemetry_and_keeps_durable_facts() -> Result<()> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(
            r#"
            CREATE TABLE state_events (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                event_id TEXT NOT NULL,
                document_hash TEXT NOT NULL,
                domain TEXT NOT NULL,
                fact_type TEXT NOT NULL,
                payload_json TEXT NOT NULL,
                timestamp INTEGER NOT NULL
            );
            "#,
        )?;
        for i in 0..50 {
            conn.execute(
                "INSERT INTO state_events (event_id, document_hash, domain, fact_type, payload_json, timestamp) \
                 VALUES (?1, 'doc', 'document', 'document_authority_observed', '{}', 0)",
                [format!("authority-{i}")],
            )?;
        }
        // Durable lifecycle facts are interleaved and must survive untouched.
        for i in 0..3 {
            conn.execute(
                "INSERT INTO state_events (event_id, document_hash, domain, fact_type, payload_json, timestamp) \
                 VALUES (?1, 'doc', 'document', 'response_captured', '{}', 0)",
                [format!("captured-{i}")],
            )?;
        }

        prune_document_authority_observations_to(&conn, 10)?;

        let observations: i64 = conn.query_row(
            "SELECT COUNT(*) FROM state_events WHERE fact_type = 'document_authority_observed'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(
            observations, 10,
            "telemetry must be capped to the retention limit"
        );

        let durable: i64 = conn.query_row(
            "SELECT COUNT(*) FROM state_events WHERE fact_type = 'response_captured'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(
            durable, 3,
            "retention must never drop durable lifecycle facts"
        );

        // The NEWEST observations are the ones kept — `latest_authority` reads the tail.
        let newest: String = conn.query_row(
            "SELECT event_id FROM state_events \
             WHERE fact_type = 'document_authority_observed' ORDER BY id DESC LIMIT 1",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(newest, "authority-49");

        // Idempotent: a second pass over an already-capped table is a no-op.
        prune_document_authority_observations_to(&conn, 10)?;
        let after: i64 = conn.query_row(
            "SELECT COUNT(*) FROM state_events WHERE fact_type = 'document_authority_observed'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(after, 10);
        Ok(())
    }

    #[test]
    fn ensure_column_tolerates_duplicate_column_after_race() -> Result<()> {
        let conn = Connection::open_in_memory()?;
        conn.execute(
            "CREATE TABLE projection_diagnostics (id INTEGER PRIMARY KEY, intended_hash TEXT)",
            [],
        )?;
        let err = conn
            .execute(
                "ALTER TABLE projection_diagnostics ADD COLUMN intended_hash TEXT",
                [],
            )
            .unwrap_err();
        assert!(sqlite_duplicate_column_error(&err));
        ensure_column(
            &conn,
            "projection_diagnostics",
            "intended_hash",
            "intended_hash TEXT",
        )
    }

    #[test]
    fn document_state_rekey_updates_index_and_embedded_fact_atomically() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        let conn = open_state_db(dir.path())?;
        let payload = serde_json::json!({
            "event_id": "baseline:old",
            "fact": {
                "type": "document_baseline_checkpointed",
                "document_hash": "old-document-hash",
                "generation": 1,
                "content_hash": "content-hash",
                "content": "baseline"
            }
        })
        .to_string();
        insert_state_event_in_db(
            &conn,
            &StateEventInsert {
                event_id: "baseline:old",
                document_hash: "old-document-hash",
                domain: "document",
                fact_type: "document_baseline_checkpointed",
                payload_json: &payload,
            },
        )?;
        conn.execute(
            "INSERT INTO state_event_peer_acks (
                document_hash, peer_key, registration_pid, editor_id,
                acked_version, acknowledged_at_secs
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params!["old-document-hash", "peer", 42, "editor", 1, 10],
        )?;

        let report = rekey_document_state_in_db(&conn, "old-document-hash", "new-document-hash")?;

        assert_eq!(
            report,
            DocumentStateRekeyReport {
                state_events_rekeyed: 1,
                peer_acknowledgements_retired: 1,
            }
        );
        let row = load_state_events_from_db(&conn, Some("new-document-hash"))?
            .pop()
            .expect("rekeyed event");
        let rewritten: serde_json::Value = serde_json::from_str(&row.payload_json)?;
        assert_eq!(row.document_hash, "new-document-hash");
        assert_eq!(
            rewritten
                .pointer("/fact/document_hash")
                .and_then(|v| v.as_str()),
            Some("new-document-hash")
        );
        assert!(load_state_events_from_db(&conn, Some("old-document-hash"))?.is_empty());
        let old_peer_count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM state_event_peer_acks WHERE document_hash = ?1",
            ["old-document-hash"],
            |row| row.get(0),
        )?;
        assert_eq!(old_peer_count, 0);
        Ok(())
    }

    #[test]
    fn document_state_rekey_refuses_to_merge_split_histories() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        let conn = open_state_db(dir.path())?;
        for (event_id, document_hash) in [("old-event", "old-hash"), ("new-event", "new-hash")] {
            let payload = serde_json::json!({
                "event_id": event_id,
                "fact": {
                    "type": "document_baseline_cleared",
                    "document_hash": document_hash,
                    "generation": 1
                }
            })
            .to_string();
            insert_state_event_in_db(
                &conn,
                &StateEventInsert {
                    event_id,
                    document_hash,
                    domain: "document",
                    fact_type: "document_baseline_cleared",
                    payload_json: &payload,
                },
            )?;
        }

        let error = rekey_document_state_in_db(&conn, "old-hash", "new-hash")
            .expect_err("split histories must not merge");

        assert!(error.to_string().contains("destination hash already has"));
        assert_eq!(load_state_events_from_db(&conn, Some("old-hash"))?.len(), 1);
        assert_eq!(load_state_events_from_db(&conn, Some("new-hash"))?.len(), 1);
        Ok(())
    }

    #[test]
    fn path_transition_merges_raced_destination_history_and_retires_acks() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        let conn = open_state_db(dir.path())?;
        for (event_id, document_hash, generation) in [
            ("old-event", "old-hash", 1_u64),
            ("new-event", "new-hash", 2_u64),
        ] {
            let payload = if event_id == "old-event" {
                serde_json::json!({
                    "event_id": event_id,
                    "fact": {
                        "type": "document_session_identity_observed",
                        "document_hash": document_hash,
                        "canonical_path": "/project/tasks/old.md",
                        "session_id": "rename-session"
                    }
                })
            } else {
                serde_json::json!({
                    "event_id": event_id,
                    "fact": {
                        "type": "document_baseline_cleared",
                        "document_hash": document_hash,
                        "generation": generation
                    }
                })
            }
            .to_string();
            insert_state_event_in_db(
                &conn,
                &StateEventInsert {
                    event_id,
                    document_hash,
                    domain: "document",
                    fact_type: "document_baseline_cleared",
                    payload_json: &payload,
                },
            )?;
            record_state_event_peer_ack_in_db(
                &conn,
                document_hash,
                generation,
                &format!("editor-{generation}"),
                1,
            )?;
        }

        let report = merge_document_state_for_path_transition_in_db(
            &conn,
            "old-hash",
            "new-hash",
            "/project/tasks/old.md",
            "/project/tasks/new.md",
        )?;

        assert_eq!(report.state_events_rekeyed, 1);
        assert_eq!(report.peer_acknowledgements_retired, 2);
        assert!(load_state_events_from_db(&conn, Some("old-hash"))?.is_empty());
        let merged = load_state_events_from_db(&conn, Some("new-hash"))?;
        assert_eq!(
            merged
                .iter()
                .map(|event| (event.event_id.as_str(), event.document_version))
                .collect::<Vec<_>>(),
            vec![("old-event", 1), ("new-event", 2)],
            "stable ledger row order must define the merged version sequence",
        );
        let rewritten: serde_json::Value = serde_json::from_str(&merged[0].payload_json)?;
        assert_eq!(
            rewritten
                .pointer("/fact/document_hash")
                .and_then(serde_json::Value::as_str),
            Some("new-hash"),
        );
        assert_eq!(
            rewritten
                .pointer("/fact/canonical_path")
                .and_then(serde_json::Value::as_str),
            Some("/project/tasks/new.md"),
            "durable session identity ownership must follow the rename",
        );
        assert!(load_state_event_peer_acks_from_db(&conn, "old-hash")?.is_empty());
        assert!(load_state_event_peer_acks_from_db(&conn, "new-hash")?.is_empty());
        Ok(())
    }

    #[test]
    fn path_transition_retry_repairs_identity_path_already_on_destination_hash() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        let conn = open_state_db(dir.path())?;
        let payload = serde_json::json!({
            "event_id": "partially-rekeyed-identity",
            "fact": {
                "type": "document_session_identity_observed",
                "document_hash": "new-hash",
                "canonical_path": "/project/tasks/old.md",
                "session_id": "rename-session"
            }
        })
        .to_string();
        insert_state_event_in_db(
            &conn,
            &StateEventInsert {
                event_id: "partially-rekeyed-identity",
                document_hash: "new-hash",
                domain: "document",
                fact_type: "document_session_identity_observed",
                payload_json: &payload,
            },
        )?;

        let report = merge_document_state_for_path_transition_in_db(
            &conn,
            "old-hash",
            "new-hash",
            "/project/tasks/old.md",
            "/project/tasks/new.md",
        )?;

        assert_eq!(report.state_events_rekeyed, 0);
        let events = load_state_events_from_db(&conn, Some("new-hash"))?;
        let repaired: serde_json::Value = serde_json::from_str(&events[0].payload_json)?;
        assert_eq!(
            repaired
                .pointer("/fact/canonical_path")
                .and_then(serde_json::Value::as_str),
            Some("/project/tasks/new.md"),
        );
        Ok(())
    }

    /// `#queuedclearflake`: a `Ready` lifecycle write releases the observed
    /// turn's dispatch receipt inside the transaction that projects `ready`, and
    /// a receipt promoted after it belongs to the next turn and stays `running`.
    /// Other state writes (and the plain [`store_actor_record_tx`]) release
    /// nothing.
    #[test]
    fn ready_lifecycle_write_releases_its_turns_receipt_in_the_same_transaction() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        let mut conn = open_state_db(dir.path())?;
        let mut record = ActorRecord {
            document_id: "tasks/clear.md".to_string(),
            session_id: "session-clear".to_string(),
            generation: 1,
            pane_id: "%0".to_string(),
            window_id: "@1".to_string(),
            harness: "claude".to_string(),
            state: ActorState::Busy,
            last_transition: ActorLastTransition {
                caller: "supervisor".to_string(),
                reason: "test".to_string(),
                timestamp: timestamp_secs(),
                prior_generation: 1,
                new_generation: 1,
            },
        };
        let now = timestamp_secs() as i64;
        let dispatch = |conn: &Connection| -> Result<()> {
            insert_dispatch_attempt_in_db(
                conn,
                &DispatchAttemptInsert {
                    document_id: "tasks/clear.md",
                    generation: 1,
                    command_kind: "dispatch_only_reopen",
                    accepted_stage: Some("ready"),
                    failed_stage: None,
                    diagnostic_payload: "route dispatch",
                    result_status: "accepted",
                    proof_scope: "accepted_only",
                    dispatch_start_proven: false,
                },
            )?;
            assert_eq!(
                mark_open_dispatches_turn_started(conn, "tasks/clear.md")?,
                1
            );
            Ok(())
        };

        // Turn A runs; a Busy write releases nothing.
        dispatch(&conn)?;
        let (_, released) =
            store_actor_lifecycle_record_tx(&mut conn, None, &record, None, None, now)?;
        assert_eq!(released, 0, "a Busy write releases nothing");
        assert!(has_running_dispatch_turn_as_of(
            &conn,
            "tasks/clear.md",
            now
        )?);

        // Turn A ends: the Ready write releases its receipt before it commits.
        record.state = ActorState::Ready;
        let (write, released) =
            store_actor_lifecycle_record_tx(&mut conn, Some(1), &record, None, None, now)?;
        assert_eq!(write.record.state, ActorState::Ready);
        assert_eq!(
            released, 1,
            "the Ready edge releases the ended turn's receipt"
        );
        assert!(!has_running_dispatch_turn_as_of(
            &conn,
            "tasks/clear.md",
            now
        )?);

        // Turn B (a route dispatch: the actor stays `Ready`) starts on the
        // observed `ready`: nothing of A's edge is left to release B's receipt,
        // and a plain actor write never releases one.
        dispatch(&conn)?;
        store_actor_record_tx(&mut conn, Some(1), &record, None, None)?;
        assert!(
            has_running_dispatch_turn_as_of(&conn, "tasks/clear.md", now)?,
            "the next turn's receipt stays running"
        );
        // A repeated `Ready` (Ready -> Ready) ended no turn: B stays running.
        let (_, released) =
            store_actor_lifecycle_record_tx(&mut conn, Some(1), &record, None, None, now)?;
        assert_eq!(released, 0, "a repeated Ready ends no turn");
        assert!(has_running_dispatch_turn_as_of(
            &conn,
            "tasks/clear.md",
            now
        )?);
        let past_grace = now + DISPATCH_PRE_TURN_GRACE_SECS + 1;
        let (_, released) =
            store_actor_lifecycle_record_tx(&mut conn, Some(1), &record, None, None, past_grace)?;
        assert_eq!(
            released, 0,
            "a Ready reassertion still ends no running turn after the grace"
        );
        assert!(has_running_dispatch_turn_as_of(
            &conn,
            "tasks/clear.md",
            past_grace
        )?);
        Ok(())
    }

    /// `#bindingcallersaudit`: a route `Ready` decided from a `Starting` read
    /// and landing after the owner's same-generation `Busy` turn start must fail
    /// the revision fence, and must not release the running turn's receipt (a
    /// `Ready` over a non-`Ready` record ends the turn and releases it).
    #[test]
    fn fenced_lifecycle_ready_over_a_newer_owner_busy_fails_and_keeps_the_running_receipt()
    -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        let mut conn = open_state_db(dir.path())?;
        let doc = "tasks/fenced-lifecycle.md";
        let actor = |state: ActorState, caller: &str| ActorRecord {
            document_id: doc.to_string(),
            session_id: "session-fenced".to_string(),
            generation: 2,
            pane_id: "%5".to_string(),
            window_id: "@1".to_string(),
            harness: "codex".to_string(),
            state,
            last_transition: ActorLastTransition {
                caller: caller.to_string(),
                reason: "test".to_string(),
                timestamp: timestamp_secs(),
                prior_generation: 2,
                new_generation: 2,
            },
        };
        let now = timestamp_secs() as i64;
        store_actor_record_tx(
            &mut conn,
            None,
            &actor(ActorState::Starting, "start"),
            None,
            None,
        )?;
        let (_, decided) = load_actor_record_with_revision_from_db(&conn, doc)?;

        // The owner's turn starts after the route's decision: Busy, same generation.
        insert_dispatch_attempt_in_db(
            &conn,
            &DispatchAttemptInsert {
                document_id: doc,
                generation: 2,
                command_kind: "supervisor_inject",
                accepted_stage: Some("ready"),
                failed_stage: None,
                diagnostic_payload: "owner dispatch",
                result_status: "accepted",
                proof_scope: "accepted_only",
                dispatch_start_proven: false,
            },
        )?;
        store_actor_lifecycle_record_tx(
            &mut conn,
            Some(2),
            &actor(ActorState::Busy, "dispatch"),
            None,
            None,
            now,
        )?;
        assert_eq!(mark_open_dispatches_turn_started(&conn, doc)?, 1);

        let err = store_actor_lifecycle_record_fenced_tx(
            &mut conn,
            2,
            decided,
            &actor(ActorState::Ready, "route"),
            None,
            None,
            now,
        )
        .expect_err("a route Ready fenced on the pre-Busy revision must fail");
        assert!(
            err.to_string()
                .contains("generation compare-and-swap failed"),
            "callers re-decide on the CAS error: {err}"
        );
        let stored = load_actor_record_from_db(&conn, doc)?.unwrap();
        assert_eq!(stored.state, ActorState::Busy);
        assert_eq!(stored.last_transition.caller, "dispatch");
        assert!(
            has_running_dispatch_turn_as_of(&conn, doc, now)?,
            "the refused Ready must not release the running turn's receipt"
        );

        // Fenced on the current revision, the same write commits.
        let (_, current) = load_actor_record_with_revision_from_db(&conn, doc)?;
        let (write, released) = store_actor_lifecycle_record_fenced_tx(
            &mut conn,
            2,
            current,
            &actor(ActorState::Ready, "supervisor"),
            None,
            None,
            now,
        )?;
        assert_eq!(write.record.state, ActorState::Ready);
        assert_eq!(released, 1, "a fenced Ready that wins still ends the turn");
        Ok(())
    }

    /// `#syncbindingfence`: same-generation writes exist (lifecycle, same-pane
    /// projection, harness writeback, cross-document eviction), so a fence on the
    /// generation alone misses them. Every actor write path must move the row's
    /// revision, and a write fenced on a stale revision must fail with the
    /// generation compare-and-swap error callers re-decide on.
    #[test]
    fn every_actor_write_moves_the_revision_and_a_stale_revision_fence_fails() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        let mut conn = open_state_db(dir.path())?;
        let actor =
            |document_id: &str, pane_id: &str, state: ActorState, caller: &str| ActorRecord {
                document_id: document_id.to_string(),
                session_id: format!("session-{document_id}"),
                generation: 3,
                pane_id: pane_id.to_string(),
                window_id: "@1".to_string(),
                harness: "claude".to_string(),
                state,
                last_transition: ActorLastTransition {
                    caller: caller.to_string(),
                    reason: "test".to_string(),
                    timestamp: timestamp_secs(),
                    prior_generation: 3,
                    new_generation: 3,
                },
            };
        let revision = |conn: &Connection, document_id: &str| {
            load_actor_record_with_revision_from_db(conn, document_id).map(|(_, revision)| revision)
        };
        assert_eq!(revision(&conn, "doc")?, ActorRevision::ABSENT);

        let ready = actor("doc", "%1", ActorState::Ready, "route");
        store_actor_record_tx(&mut conn, None, &ready, None, None)?;
        let (loaded, decided) = load_actor_record_with_revision_from_db(&conn, "doc")?;
        assert_eq!(loaded.as_ref(), Some(&ready));
        assert!(decided.last_transition_id.is_some());

        // A same-generation owner transition (plain and lifecycle write paths).
        let busy = actor("doc", "%1", ActorState::Busy, "supervisor");
        store_actor_record_tx(&mut conn, Some(3), &busy, None, None)?;
        let after_busy = revision(&conn, "doc")?;
        assert_ne!(
            after_busy, decided,
            "a same-generation write moves the revision"
        );
        store_actor_lifecycle_record_tx(&mut conn, Some(3), &busy, None, None, 0)?;
        let after_lifecycle = revision(&conn, "doc")?;
        assert_ne!(after_lifecycle, after_busy);

        // A cross-document pane eviction rewrites `doc` at the same generation.
        store_actor_record_tx(
            &mut conn,
            None,
            &actor("other", "%1", ActorState::Ready, "start"),
            None,
            None,
        )?;
        let after_eviction = revision(&conn, "doc")?;
        assert_ne!(
            after_eviction, after_lifecycle,
            "an eviction moves the revision"
        );
        assert_eq!(
            load_actor_record_from_db(&conn, "doc")?.unwrap().generation,
            3,
            "the eviction kept the generation, so only the revision shows it"
        );

        // The generation still matches what the projection decided against;
        // the revision does not, so the fenced write fails and changes nothing.
        let err = store_actor_record_fenced_tx(
            &mut conn,
            3,
            decided,
            &actor("doc", "%2", ActorState::Ready, "route"),
            None,
            None,
        )
        .expect_err("a write fenced on a superseded revision must fail");
        assert!(
            err.to_string()
                .contains("generation compare-and-swap failed"),
            "callers re-decide on this error: {err}"
        );
        assert_eq!(revision(&conn, "doc")?, after_eviction);

        // Fenced on the current revision, the write lands.
        store_actor_record_fenced_tx(
            &mut conn,
            3,
            after_eviction,
            &actor("doc", "%2", ActorState::Ready, "route"),
            None,
            None,
        )?;
        assert_eq!(
            load_actor_record_from_db(&conn, "doc")?.unwrap().pane_id,
            "%2"
        );
        Ok(())
    }

    #[test]
    fn actor_lifecycle_keeps_corrected_window_even_when_the_controller_cached_the_old_one()
    -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        let mut conn = open_state_db(dir.path())?;
        let mut actor = ActorRecord {
            document_id: "doc".to_string(),
            session_id: "session".to_string(),
            generation: 1,
            pane_id: "%1".to_string(),
            window_id: "@1".to_string(),
            harness: "codex".to_string(),
            state: ActorState::Starting,
            last_transition: ActorLastTransition {
                caller: "start".to_string(),
                reason: "session_start".to_string(),
                timestamp: 1,
                prior_generation: 0,
                new_generation: 1,
            },
        };
        store_actor_record_tx(&mut conn, None, &actor, Some("active".to_string()), Some(2))?;
        let (_, revision) = load_actor_record_with_revision_from_db(&conn, "doc")?;
        let expected = crate::ledger_cas::ActorGenerationAuthority {
            generation: 1,
            revision,
        };
        crate::ledger_cas::write_if_actor_generation(
            &mut conn,
            "doc",
            expected,
            crate::ledger_cas::ActorGenerationMutation::CorrectWindow {
                window: "@5".to_string(),
                caller: "route".to_string(),
                reason: "pre_dispatch_window_refresh".to_string(),
                timestamp: 2,
            },
        )?;
        let (moved, moved_revision) = load_actor_record_with_revision_from_db(&conn, "doc")?;
        let moved = moved.unwrap();
        assert_eq!(moved.last_transition, actor.last_transition);

        actor.state = ActorState::Busy;
        actor.last_transition.caller = "supervisor".to_string();
        actor.last_transition.reason = "turn_started".to_string();
        let stale =
            store_actor_lifecycle_record_fenced_tx(&mut conn, 1, revision, &actor, None, None, 3);
        assert!(stale.is_err_and(|error| crate::ledger_cas::actor_generation_superseded(&error)));

        let (write, _) =
            store_actor_lifecycle_record_tx(&mut conn, Some(1), &actor, None, None, 3)?;
        let (stored, stored_revision) = load_actor_record_with_revision_from_db(&conn, "doc")?;
        actor.window_id = "@5".to_string();
        assert_eq!(write.record, actor);
        assert_eq!(stored, Some(actor));
        assert_ne!(stored_revision, moved_revision);
        Ok(())
    }

    /// `#controllerclosefence`: the prune's fenced delete removes nothing when
    /// the record was rewritten after the decision (a start re-opened it), and
    /// removes the record when fenced on its current revision.
    #[test]
    fn fenced_actor_delete_refuses_a_record_rewritten_after_the_decision() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        let mut conn = open_state_db(dir.path())?;
        let actor = |state: ActorState| ActorRecord {
            document_id: "doc".to_string(),
            session_id: "session-doc".to_string(),
            generation: 2,
            pane_id: String::new(),
            window_id: String::new(),
            harness: "claude".to_string(),
            state,
            last_transition: ActorLastTransition {
                caller: "test".to_string(),
                reason: "test".to_string(),
                timestamp: timestamp_secs(),
                prior_generation: 2,
                new_generation: 2,
            },
        };
        store_actor_record_tx(&mut conn, None, &actor(ActorState::Closed), None, None)?;
        let (_, decided) = load_actor_record_with_revision_from_db(&conn, "doc")?;

        // Re-opened at the same generation after the prune decided.
        store_actor_record_tx(&mut conn, Some(2), &actor(ActorState::Starting), None, None)?;
        let err = delete_actor_document_fenced_tx(&mut conn, "doc", 2, decided)
            .expect_err("a delete fenced on a superseded revision must fail");
        assert!(
            err.to_string()
                .contains("generation compare-and-swap failed"),
            "callers re-decide on this error: {err}"
        );
        assert_eq!(
            load_actor_record_from_db(&conn, "doc")?.map(|record| record.state),
            Some(ActorState::Starting),
            "the re-opened record survives"
        );

        let (_, current) = load_actor_record_with_revision_from_db(&conn, "doc")?;
        assert_eq!(
            delete_actor_document_fenced_tx(&mut conn, "doc", 2, current)?,
            1
        );
        assert!(load_actor_record_from_db(&conn, "doc")?.is_none());
        Ok(())
    }

    /// `#dispatchreadyselfheal`: a ready registration is stamped apart from the
    /// heartbeat. A heartbeat upsert must neither set nor clear it, the newest
    /// stamp across generations wins, and a path rekey carries it along.
    #[test]
    fn supervisor_ready_registration_stamp_is_independent_of_heartbeats() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        let mut conn = open_state_db(dir.path())?;
        let record = ActorRecord {
            document_id: "tasks/frontend.md".to_string(),
            session_id: "session-frontend".to_string(),
            generation: 51,
            pane_id: "%166".to_string(),
            window_id: "@3".to_string(),
            harness: "claude".to_string(),
            state: ActorState::Ready,
            last_transition: ActorLastTransition {
                caller: "test".to_string(),
                reason: "ready_registration".to_string(),
                timestamp: timestamp_secs(),
                prior_generation: 50,
                new_generation: 51,
            },
        };
        store_actor_record_tx(&mut conn, None, &record, Some("managed".to_string()), None)?;
        assert_eq!(
            load_supervisor_ready_registered_secs_from_db(&conn, "tasks/frontend.md")?,
            None,
            "no registration has been stamped yet"
        );

        upsert_supervisor_lease_in_db(&conn, &record, Some(4242), Some("s.sock"), "ready")?;
        assert_eq!(
            load_supervisor_ready_registered_secs_from_db(&conn, "tasks/frontend.md")?,
            None,
            "a heartbeat-shaped upsert is not a registration"
        );

        stamp_supervisor_ready_registration_in_db(&conn, "tasks/frontend.md", 51, 1_000)?;
        upsert_supervisor_lease_in_db(&conn, &record, Some(4242), Some("s.sock"), "busy")?;
        assert_eq!(
            load_supervisor_ready_registered_secs_from_db(&conn, "tasks/frontend.md")?,
            Some(1_000),
            "a later heartbeat must not clear the registration stamp"
        );
        let lease = load_supervisor_lease_from_db(&conn, "tasks/frontend.md", 51)?.unwrap();
        assert_eq!(lease.supervisor_pid, Some(4242));

        stamp_supervisor_ready_registration_in_db(&conn, "tasks/frontend.md", 52, 1_004)?;
        assert_eq!(
            load_supervisor_ready_registered_secs_from_db(&conn, "tasks/frontend.md")?,
            Some(1_004)
        );

        assert!(rekey_actor_document_path_in_db(
            &conn,
            "tasks/frontend.md",
            "tasks/frontend-renamed.md",
            "/project/tasks/frontend-renamed.md",
        )?);
        assert_eq!(
            load_supervisor_ready_registered_secs_from_db(&conn, "tasks/frontend-renamed.md")?,
            Some(1_004),
            "a path rekey carries the registration stamp"
        );
        Ok(())
    }

    #[test]
    fn actor_path_rekey_preserves_live_pane_and_window_binding() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        let mut conn = open_state_db(dir.path())?;
        let old = ActorRecord {
            document_id: "tasks/mary-elle-zellerbach.md".to_string(),
            session_id: "session-mary-ellen".to_string(),
            generation: 7,
            pane_id: "%80".to_string(),
            window_id: "@12".to_string(),
            harness: "codex".to_string(),
            state: ActorState::Ready,
            last_transition: ActorLastTransition {
                caller: "test".to_string(),
                reason: "before_rename".to_string(),
                timestamp: timestamp_secs(),
                prior_generation: 6,
                new_generation: 7,
            },
        };
        store_actor_record_tx(&mut conn, None, &old, Some("managed".to_string()), Some(9))?;
        upsert_supervisor_lease_in_db(&conn, &old, Some(8080), Some("supervisor.sock"), "ready")?;

        assert!(rekey_actor_document_path_in_db(
            &conn,
            "tasks/mary-elle-zellerbach.md",
            "tasks/mary-ellen-zellerbach.md",
            "/project/tasks/mary-ellen-zellerbach.md",
        )?);

        assert!(
            load_actor_record_from_db(&conn, "tasks/mary-elle-zellerbach.md")?.is_none(),
            "old actor identity must be retired",
        );
        let moved = load_actor_record_from_db(&conn, "tasks/mary-ellen-zellerbach.md")?
            .expect("new actor identity");
        assert_eq!(moved.session_id, old.session_id);
        assert_eq!(moved.generation, old.generation);
        assert_eq!(moved.pane_id, "%80");
        assert_eq!(moved.window_id, "@12");
        assert_eq!(
            load_actor_transitions_from_db(&conn, "tasks/mary-ellen-zellerbach.md")?.len(),
            1,
        );
        let lease_count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM supervisor_leases
             WHERE document_id = ?1 AND generation = ?2
               AND supervisor_pid = 8080 AND supervisor_socket = 'supervisor.sock'",
            params!["tasks/mary-ellen-zellerbach.md", 7],
            |row| row.get(0),
        )?;
        assert_eq!(lease_count, 1);
        Ok(())
    }

    #[test]
    fn crash_recovery_marker_upsert_dedupes_by_marker_kind_and_key() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        let conn = open_state_db(dir.path())?;
        upsert_crash_recovery_marker_in_db(
            &conn,
            "dispatch_receipt_reconcile",
            "receipt:1",
            Some("tasks/doc.md"),
            Some(1),
            "retryable",
            Some("first"),
        )?;
        upsert_crash_recovery_marker_in_db(
            &conn,
            "dispatch_receipt_reconcile",
            "receipt:1",
            Some("tasks/doc.md"),
            Some(2),
            "blocked",
            Some("second"),
        )?;
        let row: (i64, i64, String, String) = conn.query_row(
            "SELECT COUNT(*), MAX(generation), MAX(status), MAX(diagnostic_payload) FROM crash_recovery_markers WHERE marker_kind = 'dispatch_receipt_reconcile'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?;
        assert_eq!(row, (1, 2, "blocked".to_string(), "second".to_string()));
        Ok(())
    }

    #[test]
    fn crash_recovery_markers_prune_caps_to_newest_rows() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        let conn = open_state_db(dir.path())?;
        let base = sqlite_i64(timestamp_secs(), "base")?;
        // Seed 100 markers with strictly increasing timestamps (oldest..newest).
        for i in 0..100 {
            conn.execute(
                "INSERT INTO crash_recovery_markers (marker_kind, status, timestamp) VALUES ('dispatch_receipt_reconcile', 'seed', ?1)",
                [base + i],
            )?;
        }
        // Call the cap directly: the per-process once-guard in
        // `ensure_crash_recovery_marker_columns` may already be latched by an
        // earlier `open_state_db` in this test binary. Cap to the newest 10.
        prune_crash_recovery_markers_to(&conn, 10)?;
        let remaining: i64 =
            conn.query_row("SELECT COUNT(*) FROM crash_recovery_markers", [], |r| {
                r.get(0)
            })?;
        assert_eq!(remaining, 10, "only the newest `max_rows` markers survive");
        let oldest_kept: i64 = conn.query_row(
            "SELECT MIN(timestamp) FROM crash_recovery_markers",
            [],
            |r| r.get(0),
        )?;
        // Newest 10 of 0..100 are timestamps base+90 .. base+99.
        assert_eq!(oldest_kept, base + 90);
        // A second pass on an already-capped table is a no-op.
        prune_crash_recovery_markers_to(&conn, 10)?;
        let after: i64 =
            conn.query_row("SELECT COUNT(*) FROM crash_recovery_markers", [], |r| {
                r.get(0)
            })?;
        assert_eq!(after, 10);
        Ok(())
    }

    #[test]
    fn control_plane_store_counts_extended_fact_categories() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        let mut conn = open_state_db(dir.path())?;
        let record = ActorRecord {
            document_id: "tasks/control-plane.md".to_string(),
            session_id: "session-control-plane".to_string(),
            generation: 1,
            pane_id: "%1".to_string(),
            window_id: "@1".to_string(),
            harness: "codex".to_string(),
            state: ActorState::Ready,
            last_transition: ActorLastTransition {
                caller: "test".to_string(),
                reason: "store_actor_categories".to_string(),
                timestamp: timestamp_secs(),
                prior_generation: 0,
                new_generation: 1,
            },
        };

        store_actor_record_tx(
            &mut conn,
            None,
            &record,
            Some("managed".to_string()),
            Some(7),
        )?;
        upsert_supervisor_lease_in_db(
            &conn,
            &record,
            Some(1234),
            Some("supervisor.sock"),
            "ready",
        )?;
        assert!(insert_state_event_in_db(
            &conn,
            &StateEventInsert {
                event_id: "state-event-1",
                document_hash: &record.document_id,
                domain: "document",
                fact_type: "file_watch_change_observed",
                payload_json: r#"{"event_id":"state-event-1"}"#,
            },
        )?);
        assert!(!insert_state_event_in_db(
            &conn,
            &StateEventInsert {
                event_id: "state-event-1",
                document_hash: &record.document_id,
                domain: "document",
                fact_type: "file_watch_change_observed",
                payload_json: r#"{"event_id":"state-event-1"}"#,
            },
        )?);
        insert_dispatch_attempt_in_db(
            &conn,
            &DispatchAttemptInsert {
                document_id: &record.document_id,
                generation: record.generation,
                command_kind: "managed_reopen",
                accepted_stage: Some("accepted"),
                failed_stage: None,
                diagnostic_payload: "store actor count test",
                result_status: "accepted",
                proof_scope: "accepted_only",
                dispatch_start_proven: false,
            },
        )?;
        upsert_queue_head_in_db(
            &conn,
            &record.document_id,
            "agent:queue",
            Some("ctrlplane-storeactor"),
            "do [#ctrlplane-storeactor]",
            "selected",
        )?;
        let queue_head =
            load_queue_head_from_db(&conn, &record.document_id, "agent:queue")?.unwrap();
        assert_eq!(queue_head.generation, None);
        assert_eq!(queue_head.priority, 0);
        upsert_document_cycle_state_in_db(
            &conn,
            &record.document_id,
            "cycle-storeactor",
            "preflight_started",
            Some("ctrlplane-storeactor"),
            None,
        )?;
        commit_session_actor_closeout_in_db(
            &mut conn,
            &SessionActorCloseoutCommit {
                document_id: &record.document_id,
                cycle_id: "cycle-storeactor",
                cycle_state: "committed",
                queue_name: "agent:queue",
                queue_head_id: Some("ctrlplane-storeactor"),
                queue_head_prompt: Some("do [#ctrlplane-storeactor]"),
                queue_head_state: "consumed",
                response_commit: Some("commit-storeactor"),
                mutations: vec![SessionActorCloseoutMutation {
                    item_id: "ctrlplane-storeactor",
                    mutation_kind: "backlog_completion",
                    status: "done",
                }],
            },
        )?;
        insert_projection_diagnostic(
            &conn,
            "controller-state",
            &record.document_id,
            "diagnostic lag",
        )?;
        insert_admin_operation_in_db(
            &conn,
            "projection_repair",
            Some(&record.document_id),
            "accepted",
            Some("store actor count test"),
        )?;
        let queue_control = upsert_queue_control_in_db(
            &conn,
            &QueueControlInsert {
                scope_kind: "document",
                scope_id: &record.document_id,
                state: "paused",
                reason: Some("store actor count test"),
                operation_receipt_id: Some(1),
                actor_generation: None,
                target_item_id: None,
                lease_expires_at: None,
            },
        )?;
        insert_queue_backpressure_in_db(
            &conn,
            &QueueBackpressureInsert {
                document_id: &record.document_id,
                generation: Some(record.generation),
                command_kind: "managed_reopen",
                capacity_class: "queue_paused",
                reason: "store actor count test",
                dispatch_receipt_id: Some(queue_control.receipt_id),
            },
        )?;
        insert_crash_recovery_marker_in_db(
            &conn,
            "startup_reconcile",
            Some(&record.document_id),
            Some(record.generation),
            "pending",
            Some("store actor count test"),
        )?;
        store_layout_state_in_db(&conn, "default", &["%1".to_string()])?;

        let counts = load_control_plane_store_counts(&conn)?;
        assert_eq!(counts.actor_documents, 1);
        assert_eq!(counts.live_actor_documents, 1);
        assert_eq!(counts.actor_transitions, 1);
        assert_eq!(counts.supervisor_leases, 1);
        assert_eq!(counts.state_events, 1);
        assert_eq!(counts.dispatch_receipts, 1);
        assert_eq!(counts.queue_heads, 1);
        assert_eq!(counts.document_cycles, 1);
        assert_eq!(counts.pending_mutations, 1);
        assert_eq!(counts.projection_diagnostics, 1);
        assert_eq!(counts.admin_operations, 1);
        assert_eq!(counts.queue_controls, 1);
        assert_eq!(counts.queue_backpressure, 1);
        assert_eq!(counts.crash_recovery_markers, 1);
        assert_eq!(counts.layout_states, 1);
        assert_eq!(counts.total_authoritative_rows(), 14);

        let state_events = load_state_events_from_db(&conn, Some(&record.document_id))?;
        assert_eq!(state_events.len(), 1);
        assert_eq!(state_events[0].event_id, "state-event-1");
        assert_eq!(state_events[0].domain, "document");
        assert_eq!(state_events[0].fact_type, "file_watch_change_observed");

        Ok(())
    }

    #[test]
    fn control_plane_store_counts_use_marker_high_water_mark() -> Result<()> {
        let conn = Connection::open_in_memory()?;
        initialize_state_db(&conn)?;
        insert_crash_recovery_marker_in_db(
            &conn,
            "startup_reconcile",
            Some("doc.md"),
            Some(1),
            "pending",
            Some("first marker"),
        )?;
        insert_crash_recovery_marker_in_db(
            &conn,
            "watchdog_restart",
            Some("doc.md"),
            Some(2),
            "pending",
            Some("second marker"),
        )?;
        conn.execute("DELETE FROM crash_recovery_markers WHERE id = 1", [])?;

        let counts = load_control_plane_store_counts(&conn)?;
        assert_eq!(
            counts.crash_recovery_markers, 2,
            "controller status should use the marker high-water mark instead of an exact full-table scan"
        );

        Ok(())
    }

    #[test]
    fn control_plane_store_counts_use_state_event_high_water_mark() -> Result<()> {
        let conn = Connection::open_in_memory()?;
        initialize_state_db(&conn)?;
        for event_id in ["state-event-1", "state-event-2"] {
            insert_state_event_in_db(
                &conn,
                &StateEventInsert {
                    event_id,
                    document_hash: "doc-hash",
                    domain: "document",
                    fact_type: "file_watch_change_observed",
                    payload_json: "{}",
                },
            )?;
        }
        conn.execute("DELETE FROM state_events WHERE id = 1", [])?;

        let counts = load_control_plane_store_counts(&conn)?;
        assert_eq!(
            counts.state_events, 2,
            "controller status should report the append-only event high-water mark instead of scanning the full ledger"
        );

        Ok(())
    }

    #[test]
    fn cycle_projection_event_load_excludes_authority_observations() -> Result<()> {
        let conn = Connection::open_in_memory()?;
        initialize_state_db(&conn)?;
        insert_state_event_in_db(
            &conn,
            &StateEventInsert {
                event_id: "authority-1",
                document_hash: "doc-hash",
                domain: "document",
                fact_type: "document_authority_observed",
                payload_json: r#"{"event_id":"authority-1","fact":{"type":"document_authority_observed"}}"#,
            },
        )?;
        insert_state_event_in_db(
            &conn,
            &StateEventInsert {
                event_id: "closeout-1",
                document_hash: "doc-hash",
                domain: "closeout",
                fact_type: "commit_observed",
                payload_json: r#"{"event_id":"closeout-1","fact":{"type":"commit_observed"}}"#,
            },
        )?;

        let all = load_state_events_from_db(&conn, Some("doc-hash"))?;
        assert_eq!(all.len(), 2);
        let projected = load_state_events_for_cycle_projection_from_db(&conn, "doc-hash")?;
        assert_eq!(projected.len(), 1);
        assert_eq!(projected[0].event_id, "closeout-1");
        Ok(())
    }

    /// The family-scoped read returns exactly the named
    /// fact types for exactly the named document, in append order.
    #[test]
    fn fact_type_scoped_document_read_returns_only_named_facts_in_order() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        let conn = open_state_db(dir.path())?;
        for (event_id, document_hash, fact_type) in [
            ("b1", "doc-hash", "document_baseline_checkpointed"),
            ("x1", "doc-hash", "visible_write_commit_candidate_observed"),
            ("o1", "other-doc", "document_baseline_checkpointed"),
            ("c1", "doc-hash", "document_baseline_cleared"),
            ("x2", "doc-hash", "commit_observed"),
            ("b2", "doc-hash", "document_baseline_checkpointed"),
        ] {
            insert_state_event_in_db(
                &conn,
                &StateEventInsert {
                    event_id,
                    document_hash,
                    domain: "document",
                    fact_type,
                    payload_json: "{}",
                },
            )?;
        }
        let scoped = load_state_events_by_fact_types_for_document_from_db(
            &conn,
            "doc-hash",
            &[
                "document_baseline_checkpointed",
                "document_baseline_cleared",
            ],
        )?;
        assert_eq!(
            scoped
                .iter()
                .map(|event| event.event_id.as_str())
                .collect::<Vec<_>>(),
            vec!["b1", "c1", "b2"]
        );
        assert!(
            load_state_events_by_fact_types_for_document_from_db(&conn, "doc-hash", &[])?
                .is_empty()
        );
        let excluded = load_state_events_excluding_fact_types_for_document_from_db(
            &conn,
            "doc-hash",
            CLOSEOUT_IRRELEVANT_HEAVY_FACT_TYPES,
        )?;
        assert_eq!(
            excluded
                .iter()
                .map(|event| event.event_id.as_str())
                .collect::<Vec<_>>(),
            vec!["b1", "c1", "x2", "b2"]
        );
        assert_eq!(
            load_state_events_excluding_fact_types_for_document_from_db(&conn, "doc-hash", &[])?
                .len(),
            5
        );
        Ok(())
    }

    /// `#crdtcheckpointretention`: superseded CRDT recovery checkpoints are the
    /// largest consumer of the ledger (measured: 564 rows / 405MB of a 512MB
    /// database, ~736KB each). They are safe to drop because
    /// `apply_fact` ASSIGNS `crdt_recovery_projection` wholesale rather than
    /// accumulating, so replaying the newest per document is equivalent.
    #[test]
    fn superseded_crdt_recovery_checkpoints_are_pruned_per_document() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        let conn = open_state_db(dir.path())?;

        // Two documents with different checkpoint counts, plus an interleaved
        // durable fact that must survive untouched.
        for i in 0..6 {
            conn.execute(
                "INSERT INTO state_events (event_id, document_hash, domain, fact_type, payload_json, timestamp) \
                 VALUES (?1, 'docA', 'document', 'crdt_recovery_projection_checkpointed', '{}', 0)",
                [format!("a-ckpt-{i}")],
            )?;
        }
        for i in 0..3 {
            conn.execute(
                "INSERT INTO state_events (event_id, document_hash, domain, fact_type, payload_json, timestamp) \
                 VALUES (?1, 'docB', 'document', 'crdt_recovery_projection_checkpointed', '{}', 0)",
                [format!("b-ckpt-{i}")],
            )?;
        }
        conn.execute(
            "INSERT INTO state_events (event_id, document_hash, domain, fact_type, payload_json, timestamp) \
             VALUES ('keep-me', 'docA', 'document', 'response_captured', '{}', 0)",
            [],
        )?;

        prune_superseding_fact_to(&conn, "crdt_recovery_projection_checkpointed", 2)?;

        let count_for = |doc: &str| -> Result<i64> {
            Ok(conn.query_row(
                "SELECT COUNT(*) FROM state_events \
                 WHERE fact_type = 'crdt_recovery_projection_checkpointed' AND document_hash = ?1",
                [doc],
                |row| row.get(0),
            )?)
        };
        assert_eq!(
            count_for("docA")?,
            2,
            "each document keeps its own newest N"
        );
        assert_eq!(
            count_for("docB")?,
            2,
            "a quiet document must not be evicted by a busy one — the cap is per document"
        );

        // The survivors must be the NEWEST, since recovery elects the latest.
        let newest: String = conn.query_row(
            "SELECT event_id FROM state_events \
             WHERE fact_type = 'crdt_recovery_projection_checkpointed' AND document_hash = 'docA' \
             ORDER BY id DESC LIMIT 1",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(newest, "a-ckpt-5", "the newest checkpoint must survive");

        let durable: i64 = conn.query_row(
            "SELECT COUNT(*) FROM state_events WHERE fact_type = 'response_captured'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(durable, 1, "durable lifecycle facts must survive untouched");
        Ok(())
    }

    /// `#baselinefactretention`: `document_baseline_checkpointed` assigns
    /// `merge_baseline` wholesale, so only the newest per document is ever read.
    #[test]
    fn superseded_document_baselines_are_pruned_per_document() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        let conn = open_state_db(dir.path())?;

        for i in 0..6 {
            conn.execute(
                "INSERT INTO state_events (event_id, document_hash, domain, fact_type, payload_json, timestamp) \
                 VALUES (?1, 'docA', 'document', 'document_baseline_checkpointed', '{}', 0)",
                [format!("a-base-{i}")],
            )?;
        }
        conn.execute(
            "INSERT INTO state_events (event_id, document_hash, domain, fact_type, payload_json, timestamp) \
             VALUES ('b-base-0', 'docB', 'document', 'document_baseline_checkpointed', '{}', 0)",
            [],
        )?;

        prune_superseding_fact_to(&conn, "document_baseline_checkpointed", 2)?;

        let count_for = |doc: &str| -> Result<i64> {
            Ok(conn.query_row(
                "SELECT COUNT(*) FROM state_events \
                 WHERE fact_type = 'document_baseline_checkpointed' AND document_hash = ?1",
                [doc],
                |row| row.get(0),
            )?)
        };
        assert_eq!(
            count_for("docA")?,
            2,
            "each document keeps its own newest N"
        );
        assert_eq!(
            count_for("docB")?,
            1,
            "a quiet document below the cap is untouched by a busy one"
        );

        let newest: String = conn.query_row(
            "SELECT event_id FROM state_events \
             WHERE fact_type = 'document_baseline_checkpointed' AND document_hash = 'docA' \
             ORDER BY id DESC LIMIT 1",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(newest, "a-base-5", "the newest baseline must survive");
        Ok(())
    }

    #[test]
    fn git_baseline_retention_preserves_the_elected_baseline_and_late_receipt_fence() -> Result<()>
    {
        let dir = tempfile::TempDir::new()?;
        let conn = open_state_db(dir.path())?;
        let append = |id: &str, fact: StateFact| {
            let event = BackboneStateEvent::new(id, fact);
            insert_state_event_in_db(
                &conn,
                &StateEventInsert {
                    event_id: &event.event_id,
                    document_hash: event.document_hash(),
                    domain: event.domain().label(),
                    fact_type: event.fact.label(),
                    payload_json: &serde_json::to_string(&event)?,
                },
            )
        };
        let checkpoint =
            |doc: &str, generation, text: &str| StateFact::DocumentBaselineCheckpointed {
                document_hash: doc.into(),
                generation,
                content_hash: format!("hash:{text}"),
                content: text.into(),
            };
        let advance = |doc: &str, expected_generation, basis: &str, text: &str| {
            StateFact::DocumentBaselineAdvancedFromGit {
                document_hash: doc.into(),
                expected_generation,
                expected_content_hash: Some(format!("hash:{basis}")),
                content_hash: format!("hash:{text}"),
                content: text.into(),
            }
        };
        append("checkpoint", checkpoint("active", 1, "checkpoint"))?;
        let mut basis = "checkpoint".to_string();
        for generation in 1..=12 {
            let current = format!("git-{generation}");
            append(&current, advance("active", generation, &basis, &current))?;
            basis = current;
        }
        append("wrong-hash", advance("active", 13, "wrong-base", "stale"))?;
        append("other-checkpoint", checkpoint("cleared", 1, "original"))?;
        append("other-git", advance("cleared", 1, "original", "git"))?;
        append(
            "clear",
            StateFact::DocumentBaselineCleared {
                document_hash: "cleared".into(),
                generation: 3,
            },
        )?;
        append("other-late", advance("cleared", 2, "git", "stale"))?;

        let high_water = state_event_document_high_water_in_db(&conn, "active")?;
        record_state_event_peer_ack_in_db(&conn, "active", 101, "editor", high_water)?;
        let retained = prune_state_events_to_live_peer_watermark_in_db(
            &conn,
            "active",
            &[(101, "editor".into())],
        )?;
        assert_eq!(
            retained.deleted_event_rows, 0,
            "the peer only acknowledged delivery"
        );

        let replay = |doc: &str| -> Result<DocumentStateProjection> {
            let mut state = DocumentStateProjection::new(doc);
            for row in load_state_events_from_db(&conn, Some(doc))? {
                let event: BackboneStateEvent = serde_json::from_str(&row.payload_json)?;
                state.apply_fact(&event.fact);
            }
            Ok(state)
        };
        let active = replay("active")?;
        let cleared = replay("cleared")?;
        assert!(
            active
                .document
                .merge_baseline_matches(13, Some("hash:git-12"))
        );
        assert!(cleared.document.merge_baseline_matches(3, None));
        assert_eq!(
            load_document_baseline_projection_from_db(&conn, "cleared")?,
            cleared,
            "a later clear supersedes the preceding receipts even before retention"
        );

        assert!(run_state_event_retention_passes(&conn));
        assert_eq!(replay("active")?, active);
        assert_eq!(replay("cleared")?, cleared);
        assert_eq!(
            state_event_document_high_water_in_db(&conn, "active")?,
            high_water
        );
        let active_rows = load_state_events_from_db(&conn, Some("active"))?;
        assert_eq!(active_rows.len(), 3);
        assert_eq!(active_rows[1].event_id, "git-12");
        assert_eq!(active_rows[1].fact_type, "document_baseline_checkpointed");
        assert_eq!(active_rows[2].event_id, "wrong-hash");
        assert_eq!(load_state_events_from_db(&conn, Some("cleared"))?.len(), 3);

        append("racing-old", advance("active", 12, "git-11", "racing-old"))?;
        assert_eq!(
            load_document_baseline_projection_from_db(&conn, "active")?,
            active
        );
        append(
            "late-current",
            advance("active", 13, "git-12", "late-current"),
        )?;
        let updated = load_document_baseline_projection_from_db(&conn, "active")?;
        assert!(
            updated
                .document
                .merge_baseline_matches(14, Some("hash:late-current"))
        );
        assert_eq!(updated, replay("active")?);
        Ok(())
    }

    /// `#responsecaptureretention`: `response_captured` embeds the response
    /// body, the replayable intent body, and the editor-visible baseline, and
    /// `apply_fact` assigns all of them wholesale. Only the newest few per
    /// document can ever be elected.
    #[test]
    fn superseded_response_captures_are_pruned_per_document() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        let conn = open_state_db(dir.path())?;

        for i in 0..8 {
            conn.execute(
                "INSERT INTO state_events (event_id, document_hash, domain, fact_type, payload_json, timestamp) \
                 VALUES (?1, 'docA', 'closeout', 'response_captured', '{}', 0)",
                [format!("a-cap-{i}")],
            )?;
        }
        conn.execute(
            "INSERT INTO state_events (event_id, document_hash, domain, fact_type, payload_json, timestamp) \
             VALUES ('b-cap-0', 'docB', 'closeout', 'response_captured', '{}', 0)",
            [],
        )?;

        prune_superseding_fact_to(
            &conn,
            "response_captured",
            RESPONSE_CAPTURES_KEPT_PER_DOCUMENT,
        )?;

        let count_for = |doc: &str| -> Result<i64> {
            Ok(conn.query_row(
                "SELECT COUNT(*) FROM state_events \
                 WHERE fact_type = 'response_captured' AND document_hash = ?1",
                [doc],
                |row| row.get(0),
            )?)
        };
        assert_eq!(
            count_for("docA")?,
            RESPONSE_CAPTURES_KEPT_PER_DOCUMENT,
            "the open cycle's capture plus recovery headroom survives"
        );
        assert_eq!(
            count_for("docB")?,
            1,
            "a quiet document below the cap is untouched by a busy one"
        );

        let newest: String = conn.query_row(
            "SELECT event_id FROM state_events \
             WHERE fact_type = 'response_captured' AND document_hash = 'docA' \
             ORDER BY id DESC LIMIT 1",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(newest, "a-cap-7", "the newest capture must survive");
        Ok(())
    }

    /// `#turnintentretention`: mid-turn intent checkpoints supersede each other
    /// within a turn, so they are the highest-row-count fact after the authority
    /// observations and only the newest is ever elected.
    #[test]
    fn superseded_turn_intent_checkpoints_are_pruned_per_document() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        let conn = open_state_db(dir.path())?;

        for i in 0..5 {
            conn.execute(
                "INSERT INTO state_events (event_id, document_hash, domain, fact_type, payload_json, timestamp) \
                 VALUES (?1, 'docA', 'closeout', 'turn_intent_checkpointed', '{}', 0)",
                [format!("a-turn-{i}")],
            )?;
        }

        prune_superseding_fact_to(
            &conn,
            "turn_intent_checkpointed",
            TURN_INTENT_CHECKPOINTS_KEPT_PER_DOCUMENT,
        )?;

        let remaining: Vec<String> = conn
            .prepare(
                "SELECT event_id FROM state_events \
                 WHERE fact_type = 'turn_intent_checkpointed' ORDER BY id",
            )?
            .query_map([], |row| row.get(0))?
            .collect::<std::result::Result<_, _>>()?;
        assert_eq!(
            remaining,
            vec!["a-turn-3".to_string(), "a-turn-4".to_string()],
            "only the newest checkpoints survive, newest last"
        );
        Ok(())
    }

    /// Realtime steering replaces the snapshot for its own cycle, but a stale
    /// old-cycle observation must not evict a newer cycle's steering.
    #[test]
    fn superseded_realtime_steering_is_pruned_per_document_cycle() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        let conn = open_state_db(dir.path())?;
        let observe = |event_id: &str, doc: &str, cycle: &str| {
            let payload = format!(r#"{{"fact":{{"cycle_id":"{cycle}"}}}}"#);
            conn.execute(
                "INSERT INTO state_events (event_id, document_hash, domain, fact_type, payload_json, timestamp) \
                 VALUES (?1, ?2, 'closeout', 'realtime_steering_observed', ?3, 0)",
                rusqlite::params![event_id, doc, payload],
            )
        };

        observe("a-c1-1", "docA", "cycle-1")?;
        observe("a-c2-1", "docA", "cycle-2")?;
        observe("a-c1-2", "docA", "cycle-1")?;
        observe("a-c2-2", "docA", "cycle-2")?;
        observe("b-c1-1", "docB", "cycle-1")?;

        prune_superseded_realtime_steering_observations(&conn)?;

        let remaining: Vec<String> = conn
            .prepare(
                "SELECT event_id FROM state_events \
                 WHERE fact_type = 'realtime_steering_observed' ORDER BY id",
            )?
            .query_map([], |row| row.get(0))?
            .collect::<std::result::Result<_, _>>()?;
        assert_eq!(
            remaining,
            vec!["a-c1-2", "a-c2-2", "b-c1-1"],
            "the last observation for each document-cycle key survives"
        );
        Ok(())
    }

    /// Undo checkpoints and clears each supersede older rows. Retaining both
    /// kinds independently preserves the chronological winner across them.
    #[test]
    fn superseded_undo_facts_are_pruned_per_document() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        let conn = open_state_db(dir.path())?;
        let insert = |event_id: &str, doc: &str, fact_type: &str| {
            conn.execute(
                "INSERT INTO state_events (event_id, document_hash, domain, fact_type, payload_json, timestamp) \
                 VALUES (?1, ?2, 'document', ?3, '{}', 0)",
                rusqlite::params![event_id, doc, fact_type],
            )
        };
        for i in 0..5 {
            insert(&format!("a-checkpoint-{i}"), "docA", "undo_checkpointed")?;
            insert(&format!("a-clear-{i}"), "docA", "undo_checkpoint_cleared")?;
        }
        insert("b-checkpoint-0", "docB", "undo_checkpointed")?;

        prune_superseding_fact_to(&conn, "undo_checkpointed", UNDO_FACTS_KEPT_PER_DOCUMENT)?;
        prune_superseding_fact_to(
            &conn,
            "undo_checkpoint_cleared",
            UNDO_FACTS_KEPT_PER_DOCUMENT,
        )?;

        let remaining: Vec<String> = conn
            .prepare(
                "SELECT event_id FROM state_events \
                 WHERE fact_type IN ('undo_checkpointed', 'undo_checkpoint_cleared') ORDER BY id",
            )?
            .query_map([], |row| row.get(0))?
            .collect::<std::result::Result<_, _>>()?;
        assert_eq!(
            remaining,
            vec![
                "a-checkpoint-3",
                "a-clear-3",
                "a-checkpoint-4",
                "a-clear-4",
                "b-checkpoint-0",
            ],
            "newest rows of each kind survive in their original replay order"
        );
        Ok(())
    }

    /// `#visiblecandidateretention`: `observe_commit_candidate` maintains a MAP
    /// keyed by `commit_candidate_hash`, so several candidates stay live for one
    /// document at once. Retention must mirror that map — keep the highest
    /// `model_revision` per key (last replayed on a tie) — and must NOT evict by
    /// per-document recency, which would drop a still-electable candidate.
    #[test]
    fn superseded_visible_write_commit_candidates_are_pruned_per_candidate_hash() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        let conn = open_state_db(dir.path())?;

        let observe = |event_id: &str, doc: &str, candidate: &str, revision: u64| {
            let payload = format!(
                r#"{{"fact":{{"commit_candidate_hash":"{candidate}","model_revision":{revision}}}}}"#
            );
            conn.execute(
                "INSERT INTO state_events (event_id, document_hash, domain, fact_type, payload_json, timestamp) \
                 VALUES (?1, ?2, 'document', 'visible_write_commit_candidate_observed', ?3, 0)",
                rusqlite::params![event_id, doc, payload],
            )
        };

        // One candidate observed three times at rising revisions: only the
        // newest revision survives.
        observe("a-c1-r1", "docA", "cand-1", 1)?;
        observe("a-c1-r2", "docA", "cand-1", 2)?;
        observe("a-c1-r3", "docA", "cand-1", 3)?;
        // A SECOND candidate for the same document, at a LOWER revision than
        // cand-1's newest. Per-document recency would evict it; the map keeps it.
        observe("a-c2-r1", "docA", "cand-2", 1)?;
        // Tie on revision: the last row replayed wins.
        observe("a-c3-r5-old", "docA", "cand-3", 5)?;
        observe("a-c3-r5-new", "docA", "cand-3", 5)?;
        // A quiet second document is untouched.
        observe("b-c1-r1", "docB", "cand-1", 1)?;

        prune_superseded_visible_write_commit_candidates(&conn)?;

        let remaining: Vec<String> = conn
            .prepare(
                "SELECT event_id FROM state_events \
                 WHERE fact_type = 'visible_write_commit_candidate_observed' ORDER BY id",
            )?
            .query_map([], |row| row.get(0))?
            .collect::<std::result::Result<_, _>>()?;
        assert_eq!(
            remaining,
            vec![
                "a-c1-r3".to_string(),
                "a-c2-r1".to_string(),
                "a-c3-r5-new".to_string(),
                "b-c1-r1".to_string(),
            ],
            "one row survives per (document, commit_candidate_hash): highest revision, last on a tie"
        );
        Ok(())
    }

    /// `#visiblecandidateretention`: retention drops exactly the candidate images
    /// a recorded retirement covers, and the folded visible-write projection is
    /// byte-identical before and after — so every non-retired candidate
    /// answers every hash and patch lookup the same, and the running revision
    /// max survives. A same-content re-observation after the retirement, and
    /// the in-flight candidate newer than the converged one, are kept.
    #[test]
    fn retired_visible_write_commit_candidates_are_pruned_without_changing_the_fold() -> Result<()>
    {
        use agent_doc_state_backbone::{EventLedger, StateOwner};

        let dir = tempfile::TempDir::new()?;
        let conn = open_state_db(dir.path())?;
        let doc = "doc-retire";
        let raw = |content: &str| format!("raw:{content}");
        let mut events: Vec<BackboneStateEvent> = Vec::new();
        let candidate = |events: &mut Vec<BackboneStateEvent>, revision: u64, content: &str| {
            events.push(BackboneStateEvent::new(
                format!("gen-{revision}"),
                StateFact::OwnerGenerationChanged {
                    document_hash: doc.into(),
                    owner: StateOwner::EditorIpcBridge,
                    generation: revision,
                },
            ));
            events.push(BackboneStateEvent::new(
                format!("applied-{revision}"),
                StateFact::EditorPatchApplied {
                    document_hash: doc.into(),
                    patch_id: format!("patch-{revision}"),
                    actor_generation: revision,
                },
            ));
            events.push(BackboneStateEvent::new(
                format!("candidate-{revision}"),
                StateFact::VisibleWriteCommitCandidateObserved {
                    document_hash: doc.into(),
                    patch_id: format!("patch-{revision}"),
                    model_revision: revision,
                    editor_visible_hash: format!("norm:{content}"),
                    commit_candidate_hash: format!("norm:{content}"),
                    commit_candidate_content: Some(content.repeat(64)),
                    source: "test".into(),
                },
            ));
        };
        let fold = |events: &[BackboneStateEvent]| {
            let mut ledger = EventLedger::new();
            for event in events {
                ledger.append(event.clone());
            }
            ledger.project_document(doc).expect("document projection")
        };
        candidate(&mut events, 10, "first");
        candidate(&mut events, 20, "second");
        candidate(&mut events, 30, "in-flight");
        events.push(BackboneStateEvent::new(
            "converged-second",
            StateFact::DocumentWriteConverged {
                document_hash: doc.into(),
                intent_id: "intent-second".into(),
                target_hash: raw(&"second".repeat(64)),
                source: "test".into(),
                intent_source: Default::default(),
            },
        ));
        let retirements = fold(&events).superseded_visible_write_candidates(|candidate| {
            candidate.commit_candidate_content.as_deref().map(raw)
        });
        assert_eq!(retirements.len(), 1, "{retirements:?}");
        for retirement in retirements {
            events.push(retirement.into_event(doc, "test"));
        }
        // The retired content re-published later is a fresh candidate.
        candidate(&mut events, 40, "first");

        for event in &events {
            let payload_json = serde_json::to_string(event)?;
            insert_state_event_in_db(
                &conn,
                &StateEventInsert {
                    event_id: &event.event_id,
                    document_hash: doc,
                    domain: "transport",
                    fact_type: event.fact.label(),
                    payload_json: &payload_json,
                },
            )?;
        }
        let replay = |conn: &Connection| -> Result<Vec<BackboneStateEvent>> {
            load_state_events_from_db(conn, Some(doc))?
                .into_iter()
                .map(|status| Ok(serde_json::from_str(&status.payload_json)?))
                .collect()
        };
        let before = fold(&replay(&conn)?);

        prune_superseded_visible_write_commit_candidates(&conn)?;

        let remaining: Vec<String> = conn
            .prepare(
                "SELECT event_id FROM state_events \
                 WHERE fact_type LIKE 'visible_write_commit_candidate_%' ORDER BY id",
            )?
            .query_map([], |row| row.get(0))?
            .collect::<std::result::Result<_, _>>()?;
        assert_eq!(
            remaining,
            vec![
                "candidate-20".to_string(),
                "candidate-30".to_string(),
                format!("visible-write-candidate-retired-{doc}-norm:first-10"),
                "candidate-40".to_string(),
            ],
            "only the retired image row goes; the hash-only retirement row stays"
        );
        let after = fold(&replay(&conn)?);
        assert_eq!(after.visible_write, before.visible_write);
        assert_eq!(after.visible_write.latest_model_revision, Some(40));
        assert_eq!(
            after
                .applied_visible_write_candidate("norm:first")
                .map(|candidate| candidate.model_revision),
            Some(40)
        );
        Ok(())
    }

    /// `#decisionlookupstartupcost`: planning must extract each candidate
    /// payload once. A correlated `json_extract` over sibling payloads made
    /// every process's first `open_state_db` scan the whole ledger, which is
    /// what `decision answered` paid before it read the document.
    #[test]
    fn visible_candidate_prune_extracts_each_payload_once() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        let conn = open_state_db(dir.path())?;
        let plan = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {VISIBLE_CANDIDATE_PRUNE_SQL}"))?
            .query_map([], |row| row.get::<_, String>(3))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let scans = plan
            .iter()
            .filter(|line| line.contains("SCAN state_events"))
            .count();
        assert!(
            plan.iter().any(|line| line.contains("MATERIALIZE keyed")),
            "plan must materialize the extracted keys once: {plan:?}"
        );
        assert_eq!(
            scans, 1,
            "state_events is scanned only to build that set, not again per row: {plan:?}"
        );

        // A missing revision does not lose to a numeric one (`>` is not true
        // for NULL), and two missing revisions still keep the later row.
        let insert = |event_id: &str, payload: &str| {
            conn.execute(
                "INSERT INTO state_events (event_id, document_hash, domain, fact_type, payload_json, timestamp) \
                 VALUES (?1, 'docA', 'document', 'visible_write_commit_candidate_observed', ?2, 0)",
                rusqlite::params![event_id, payload],
            )
        };
        insert(
            "numeric",
            r#"{"fact":{"commit_candidate_hash":"h","model_revision":1,"commit_candidate_content":"x"}}"#,
        )?;
        insert(
            "missing-revision",
            r#"{"fact":{"commit_candidate_hash":"h","commit_candidate_content":"y"}}"#,
        )?;
        insert(
            "null-hash-old",
            r#"{"fact":{"commit_candidate_hash":null,"model_revision":null}}"#,
        )?;
        insert(
            "null-hash-new",
            r#"{"fact":{"commit_candidate_hash":null,"model_revision":null}}"#,
        )?;
        prune_superseded_visible_write_commit_candidates(&conn)?;
        let remaining: Vec<String> = conn
            .prepare(
                "SELECT event_id FROM state_events \
                 WHERE fact_type = 'visible_write_commit_candidate_observed' ORDER BY id",
            )?
            .query_map([], |row| row.get(0))?
            .collect::<std::result::Result<_, _>>()?;
        assert_eq!(
            remaining,
            vec![
                "numeric".to_string(),
                "missing-revision".to_string(),
                "null-hash-new".to_string(),
            ]
        );
        Ok(())
    }

    /// `#sdkingressstall`: a retention pass with nothing to prune must not need
    /// the `state.db` write lock. The old `DELETE ... WHERE rowid IN (<scan>)`
    /// took the lock when the statement started, so every process's first-open
    /// retention serialized its whole correlated scan in front of the
    /// controller's state-event append (which waits holding the ingress lock).
    /// Proven deterministically: another connection holds the write lock and the
    /// pruning connection has no busy timeout, so needing the lock is an error.
    #[test]
    fn retention_planning_never_takes_the_write_lock_when_nothing_is_prunable() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        let conn = open_state_db(dir.path())?;
        let insert = |event_id: &str, fact_type: &str, payload: &str| {
            conn.execute(
                "INSERT INTO state_events (event_id, document_hash, domain, fact_type, payload_json, timestamp) \
                 VALUES (?1, 'docA', 'document', ?2, ?3, 0)",
                rusqlite::params![event_id, fact_type, payload],
            )
        };
        insert(
            "candidate",
            "visible_write_commit_candidate_observed",
            r#"{"fact":{"commit_candidate_hash":"c1","model_revision":1}}"#,
        )?;
        insert(
            "steering",
            "realtime_steering_observed",
            r#"{"fact":{"cycle_id":"cycle-1"}}"#,
        )?;
        insert("checkpoint", "crdt_recovery_projection_checkpointed", "{}")?;
        insert(
            "deferred",
            "document_write_deferred",
            r#"{"fact":{"reason":"r","intent_id":"i1","target_hash":"t1"}}"#,
        )?;

        let writer = Connection::open(state_db_path(dir.path()))?;
        writer.execute_batch("BEGIN IMMEDIATE")?;
        conn.busy_timeout(Duration::ZERO)?;

        prune_superseded_visible_write_commit_candidates(&conn)?;
        prune_superseded_realtime_steering_observations(&conn)?;
        prune_superseding_fact_to(&conn, "crdt_recovery_projection_checkpointed", 1)?;
        prune_converged_document_write_intents(&conn)?;

        writer.execute_batch("ROLLBACK")?;
        let rows: i64 =
            conn.query_row("SELECT COUNT(*) FROM state_events", [], |row| row.get(0))?;
        assert_eq!(rows, 4, "nothing was prunable, so nothing was deleted");
        Ok(())
    }

    /// `#sqlitebusyupgrade`: the runtime-state read-modify-write waits for a
    /// concurrent `state.db` writer and then succeeds, instead of failing its
    /// read-to-write upgrade with an immediate `database is locked`.
    #[test]
    fn modify_document_runtime_state_waits_for_a_concurrent_writer() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        let bump = |prior: Option<DocumentRuntimeStateRecord>| {
            let count = prior
                .map(|row| row.payload_json.parse::<u64>().unwrap())
                .unwrap_or(0)
                + 1;
            Ok((
                DocumentRuntimeStateRecord {
                    document_hash: "doc-hash".to_string(),
                    state_kind: "probe".to_string(),
                    canonical_path: "/doc.md".to_string(),
                    payload_json: count.to_string(),
                    updated_at_ms: count,
                },
                count,
            ))
        };
        let mut seed = open_state_db(dir.path())?;
        assert_eq!(
            modify_document_runtime_state_in_db(&mut seed, "doc-hash", "probe", bump)?,
            1
        );
        drop(seed);

        let worker = open_state_db(dir.path())?;
        let count =
            crate::write_lock::run_while_write_lock_held(&state_db_path(dir.path()), worker, {
                move |conn| modify_document_runtime_state_in_db(conn, "doc-hash", "probe", bump)
            })?;
        assert_eq!(count, 2);
        Ok(())
    }

    /// `#canonicalschema`: the canonical `CREATE TABLE` statements must already
    /// declare every column in `CANONICAL_ADDED_COLUMNS`, so a freshly created
    /// database never depends on the `ALTER TABLE` convergence path to be
    /// correct.
    ///
    /// This is the assertion that makes the drift unrepeatable. Before the
    /// canonical list existed, four of the twelve added columns were missing
    /// from their own `CREATE TABLE` and only ever arrived via `ALTER` —
    /// silently, because both paths ran on every open.
    #[test]
    fn canonical_schema_declares_every_added_column() -> Result<()> {
        // Run ONLY the `CREATE TABLE` path. Asserting against a fully
        // initialized database would prove nothing: convergence would already
        // have added any missing column by `ALTER`, and SQLite rewrites
        // `sqlite_master.sql` on `ADD COLUMN`, so even the recorded DDL would
        // look correct. The declaration is only testable in isolation.
        let conn = Connection::open_in_memory()?;
        create_canonical_tables(&conn)?;

        for (table, column, _) in CANONICAL_ADDED_COLUMNS {
            assert!(
                column_exists(&conn, table, column)?,
                "{table}.{column} is in CANONICAL_ADDED_COLUMNS but missing from the \
                 canonical CREATE TABLE, so a fresh database would only get it through \
                 the ALTER convergence path — exactly the drift this list exists to prevent"
            );
        }
        Ok(())
    }

    /// `#releasegateflake`: declaring a fresh `state.db` is ONE commit.
    ///
    /// Each commit under WAL with the default `synchronous` is an `fsync`, so a
    /// per-statement autocommit declaration made the first open of every new
    /// project (and every test fixture) pay one `fsync` per table and index.
    /// SQLite's commit hook counts commits exactly, independent of disk speed.
    #[test]
    fn declaring_a_fresh_state_db_shape_commits_once() -> Result<()> {
        use std::sync::atomic::AtomicUsize;

        unsafe extern "C" fn count_commit(counter: *mut std::ffi::c_void) -> std::ffi::c_int {
            // SAFETY: `counter` is the `AtomicUsize` below, which outlives
            // the connection the hook is installed on.
            unsafe { (*(counter as *const AtomicUsize)).fetch_add(1, Ordering::SeqCst) };
            0
        }

        let dir = tempfile::TempDir::new()?;
        let commits = AtomicUsize::new(0);
        let conn = Connection::open(dir.path().join("state.db"))?;
        // Put the file in WAL first, as every opener does, so the count below
        // is the shape declaration alone.
        apply_canonical_connection_pragmas(&conn)?;
        // SAFETY: the handle is live for the whole test and the hook argument
        // points at `commits`, which is declared before `conn` and so is
        // dropped after it.
        unsafe {
            rusqlite::ffi::sqlite3_commit_hook(
                conn.handle(),
                Some(count_commit),
                &commits as *const AtomicUsize as *mut std::ffi::c_void,
            );
        }

        declare_canonical_shape(&conn)?;
        assert_eq!(
            commits.load(Ordering::SeqCst),
            1,
            "a fresh state.db shape must be declared in a single transaction; each extra commit is \
             an extra fsync on the admission path of every new project"
        );
        assert!(
            state_table_exists(&conn, "steering_gate_log")?
                && state_table_exists(&conn, "documents")?,
            "the single transaction must still declare the whole canonical shape"
        );

        // Re-declaring a converged database stays one (empty) commit: no
        // statement re-creates anything.
        declare_canonical_shape(&conn)?;
        assert_eq!(commits.load(Ordering::SeqCst), 2);
        Ok(())
    }

    /// `#canonicalschema`: convergence must be a no-op on a fresh database. A
    /// column that only ever arrives by `ALTER` is drift even when the end state
    /// is correct, because the declared schema stops describing reality.
    #[test]
    fn converging_a_fresh_canonical_database_changes_nothing() -> Result<()> {
        let conn = Connection::open_in_memory()?;
        create_canonical_tables(&conn)?;

        let columns_of = |table: &str| -> Result<Vec<String>> {
            Ok(conn
                .prepare(&format!("PRAGMA table_info({table})"))?
                .query_map([], |row| row.get::<_, String>(1))?
                .collect::<std::result::Result<_, _>>()?)
        };
        let tables: Vec<&str> = {
            let mut seen: Vec<&str> = CANONICAL_ADDED_COLUMNS
                .iter()
                .map(|(table, _, _)| *table)
                .collect();
            seen.dedup();
            seen
        };
        let before: Vec<Vec<String>> = tables
            .iter()
            .map(|table| columns_of(table))
            .collect::<Result<_>>()?;

        converge_added_columns(&conn)?;

        let after: Vec<Vec<String>> = tables
            .iter()
            .map(|table| columns_of(table))
            .collect::<Result<_>>()?;
        assert_eq!(
            before, after,
            "convergence added a column the canonical CREATE TABLE should already declare"
        );
        Ok(())
    }

    /// `#retentionversion`: every append gets the next per-document version, and
    /// documents advance independently — a busy document must not push a quiet
    /// one's next version forward, or a peer watermark keyed on it would skip
    /// rows the quiet document never produced.
    #[test]
    fn document_version_is_assigned_monotonically_per_document() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        let conn = open_state_db(dir.path())?;

        let append = |event_id: &str, doc: &str| -> Result<()> {
            insert_state_event_in_db(
                &conn,
                &StateEventInsert {
                    event_id,
                    document_hash: doc,
                    domain: "document",
                    fact_type: "write_applied",
                    payload_json: "{}",
                },
            )?;
            Ok(())
        };
        append("a-1", "docA")?;
        append("b-1", "docB")?;
        append("a-2", "docA")?;
        append("a-3", "docA")?;
        append("b-2", "docB")?;

        let versions: Vec<(String, i64)> = conn
            .prepare("SELECT event_id, document_version FROM state_events ORDER BY event_id")?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<std::result::Result<_, _>>()?;
        assert_eq!(
            versions,
            vec![
                ("a-1".to_string(), 1),
                ("a-2".to_string(), 2),
                ("a-3".to_string(), 3),
                ("b-1".to_string(), 1),
                ("b-2".to_string(), 2),
            ],
            "each document numbers its own appends from 1, independently of other documents"
        );

        // `INSERT OR IGNORE` on a duplicate `event_id` must not advance the
        // document's version — a burned version would leave a hole a watermark
        // could never reach.
        append("a-3", "docA")?;
        let highest: i64 = conn.query_row(
            "SELECT MAX(document_version) FROM state_events WHERE document_hash = 'docA'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(highest, 3, "an ignored duplicate does not burn a version");
        Ok(())
    }

    /// `#fmgc`: upgrading an existing state ledger creates the per-peer ack
    /// table additively. Existing events and their retention behavior are not
    /// rewritten as part of the schema change.
    #[test]
    fn peer_ack_table_is_added_to_an_existing_state_ledger() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        std::fs::create_dir_all(dir.path().join(".agent-doc"))?;
        let legacy = Connection::open(state_db_path(dir.path()))?;
        legacy.execute_batch(
            r#"
            CREATE TABLE state_events (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                event_id TEXT NOT NULL UNIQUE,
                document_hash TEXT NOT NULL,
                domain TEXT NOT NULL,
                fact_type TEXT NOT NULL,
                payload_json TEXT NOT NULL,
                timestamp INTEGER NOT NULL,
                document_version INTEGER NOT NULL DEFAULT 0
            );
            INSERT INTO state_events (
                event_id, document_hash, domain, fact_type, payload_json, timestamp, document_version
            ) VALUES ('legacy-event', 'docA', 'document', 'write_applied', '{}', 1, 1);
            "#,
        )?;
        drop(legacy);

        let conn = open_state_db(dir.path())?;
        let table_exists: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master \
             WHERE type = 'table' AND name = 'state_event_peer_acks')",
            [],
            |row| row.get(0),
        )?;
        assert!(table_exists, "legacy database gains the additive ack table");
        let existing: i64 = conn.query_row(
            "SELECT COUNT(*) FROM state_events WHERE event_id = 'legacy-event'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(existing, 1, "schema migration preserves existing events");
        Ok(())
    }

    /// `#fmgc`: acknowledgements are independent per PID-scoped editor
    /// registration and can only advance. A late/stale writer must never move
    /// the cursor backwards.
    #[test]
    fn peer_acknowledgements_advance_monotonically_and_independently() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        let conn = open_state_db(dir.path())?;
        for event_id in ["a-1", "a-2", "a-3"] {
            insert_state_event_in_db(
                &conn,
                &StateEventInsert {
                    event_id,
                    document_hash: "docA",
                    domain: "document",
                    fact_type: "write_applied",
                    payload_json: "{}",
                },
            )?;
        }

        let first = record_state_event_peer_ack_in_db(&conn, "docA", 101, "jetbrains-101-a", 1)?;
        let second = record_state_event_peer_ack_in_db(&conn, "docA", 202, "vscode-202-b", 2)?;
        let stale = record_state_event_peer_ack_in_db(&conn, "docA", 101, "jetbrains-101-a", 0)?;
        assert_eq!(first.acked_version, 1);
        assert_eq!(second.acked_version, 2);
        assert_eq!(
            stale.acked_version, 1,
            "a stale acknowledgement cannot regress its peer"
        );
        assert_ne!(
            first.peer_key, second.peer_key,
            "PID-scoped registrations own independent rows"
        );

        let rows = load_state_event_peer_acks_from_db(&conn, "docA")?;
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows.iter()
                .map(|row| (row.registration_pid, row.acked_version))
                .collect::<BTreeMap<_, _>>(),
            BTreeMap::from([(101, 1), (202, 2)])
        );

        let future = record_state_event_peer_ack_in_db(&conn, "docA", 101, "jetbrains-101-a", 4);
        assert!(
            future
                .unwrap_err()
                .to_string()
                .contains("exceeds document high-water 3"),
            "a peer cannot acknowledge a version the controller never issued"
        );
        Ok(())
    }

    /// Retention reads the ack rows and then deletes. Begun DEFERRED, a writer
    /// that commits after the read snapshot made the delete fail with
    /// SQLITE_BUSY at once (a stale snapshot cannot be upgraded, so the busy
    /// timeout is never consulted) and the editor-exit eviction was skipped.
    /// Begun IMMEDIATE, the retention waits out the writer and evicts.
    ///
    /// The interleaving is pinned through the busy handler, not a clock: the
    /// concurrent writer commits only once retention is observed waiting on it.
    #[test]
    fn retention_waits_out_a_writer_that_commits_while_it_is_blocked() -> Result<()> {
        use std::sync::atomic::{AtomicBool, Ordering};
        static RETENTION_WAITING: AtomicBool = AtomicBool::new(false);
        fn note_waiting(_attempt: i32) -> bool {
            RETENTION_WAITING.store(true, Ordering::SeqCst);
            std::thread::yield_now();
            true
        }

        let dir = tempfile::TempDir::new()?;
        let conn = open_state_db(dir.path())?;
        insert_state_event_in_db(
            &conn,
            &StateEventInsert {
                event_id: "event-1",
                document_hash: "docA",
                domain: "document",
                fact_type: "write_applied",
                payload_json: "{}",
            },
        )?;
        record_state_event_peer_ack_in_db(&conn, "docA", 101, "jetbrains-101-dead", 1)?;

        let writer = open_state_db(dir.path())?;
        writer.execute_batch("BEGIN IMMEDIATE")?;
        insert_state_event_in_db(
            &writer,
            &StateEventInsert {
                event_id: "event-other",
                document_hash: "docB",
                domain: "document",
                fact_type: "write_applied",
                payload_json: "{}",
            },
        )?;

        conn.busy_handler(Some(note_waiting))?;
        let retention = std::thread::spawn(move || {
            // The dead peer is absent from the live set, so its ack is evicted.
            prune_state_events_to_live_peer_watermark_in_db(&conn, "docA", &[])
                .map(|outcome| (outcome, conn))
        });
        // A retention that fails instead of waiting finishes without ever
        // reaching the busy handler; stop watching then, so the regression
        // surfaces as the error below rather than a hang.
        while !RETENTION_WAITING.load(Ordering::SeqCst) && !retention.is_finished() {
            std::thread::yield_now();
        }
        writer.execute_batch("COMMIT")?;

        let (outcome, conn) = retention.join().expect("retention thread")?;
        assert_eq!(outcome.evicted_peer_rows, 1);
        assert!(load_state_event_peer_acks_from_db(&conn, "docA")?.is_empty());
        Ok(())
    }

    /// `#retentionwatermarklive`: the slowest exact live registration owns the
    /// delete-below frontier, and advancing that peer advances retention without
    /// renumbering the remaining ledger.
    #[test]
    fn live_peer_minimum_controls_delete_below_watermark() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        let conn = open_state_db(dir.path())?;
        for version in 1..=6 {
            let event_id = format!("event-{version}");
            insert_state_event_in_db(
                &conn,
                &StateEventInsert {
                    event_id: &event_id,
                    document_hash: "docA",
                    domain: "document",
                    fact_type: "write_applied",
                    payload_json: "{}",
                },
            )?;
        }
        record_state_event_peer_ack_in_db(&conn, "docA", 101, "jetbrains-101-a", 5)?;
        record_state_event_peer_ack_in_db(&conn, "docA", 202, "vscode-202-b", 3)?;

        let first = prune_state_events_to_live_peer_watermark_in_db(
            &conn,
            "docA",
            &[
                (101, "jetbrains-101-a".to_string()),
                (202, "vscode-202-b".to_string()),
            ],
        )?;
        assert_eq!(
            first,
            StateEventWatermarkRetention {
                live_peer_count: 2,
                evicted_peer_rows: 0,
                minimum_acked_version: Some(3),
                deleted_event_rows: 2,
            }
        );
        let versions = || -> Result<Vec<i64>> {
            Ok(conn
                .prepare(
                    "SELECT document_version FROM state_events \
                     WHERE document_hash = 'docA' ORDER BY document_version",
                )?
                .query_map([], |row| row.get(0))?
                .collect::<std::result::Result<_, _>>()?)
        };
        assert_eq!(versions()?, vec![3, 4, 5, 6]);

        record_state_event_peer_ack_in_db(&conn, "docA", 202, "vscode-202-b", 4)?;
        let second = prune_state_events_to_live_peer_watermark_in_db(
            &conn,
            "docA",
            &[
                (101, "jetbrains-101-a".to_string()),
                (202, "vscode-202-b".to_string()),
            ],
        )?;
        assert_eq!(second.minimum_acked_version, Some(4));
        assert_eq!(second.deleted_event_rows, 1);
        assert_eq!(versions()?, vec![4, 5, 6]);
        assert_eq!(
            state_event_document_high_water_in_db(&conn, "docA")?,
            6,
            "retention preserves the monotonic high-water anchor"
        );
        Ok(())
    }

    #[test]
    fn live_peer_watermark_compacts_thousands_in_batches_without_moving_cursor() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        let conn = open_state_db(dir.path())?;
        conn.execute_batch("BEGIN IMMEDIATE")?;
        for version in 1..=12_050 {
            let event_id = format!("stress-event-{version}");
            insert_state_event_in_db(
                &conn,
                &StateEventInsert {
                    event_id: &event_id,
                    document_hash: "stress-doc",
                    domain: "document",
                    fact_type: "write_applied",
                    payload_json: "{}",
                },
            )?;
        }
        conn.execute_batch("COMMIT")?;
        record_state_event_peer_ack_in_db(&conn, "stress-doc", 404, "jetbrains-stress", 12_000)?;

        let outcome = prune_state_events_to_live_peer_watermark_in_db(
            &conn,
            "stress-doc",
            &[(404, "jetbrains-stress".to_string())],
        )?;
        assert_eq!(outcome.minimum_acked_version, Some(12_000));
        assert_eq!(outcome.deleted_event_rows, 11_999);
        let (count, minimum, maximum): (i64, i64, i64) = conn.query_row(
            "SELECT COUNT(*), MIN(document_version), MAX(document_version) \
             FROM state_events WHERE document_hash = 'stress-doc'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        assert_eq!((count, minimum, maximum), (51, 12_000, 12_050));
        assert_eq!(
            state_event_document_high_water_in_db(&conn, "stress-doc")?,
            12_050,
            "compaction must preserve the monotonic audit cursor"
        );
        Ok(())
    }

    /// `#retentionwatermarklive`: a missing ack contributes zero, while a peer
    /// absent from the controller's exact live-registration set is evicted and
    /// can no longer pin the surviving peers' minimum.
    #[test]
    fn crashed_peer_eviction_unpins_watermark_but_missing_live_ack_pins_zero() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        let conn = open_state_db(dir.path())?;
        for version in 1..=6 {
            let event_id = format!("event-{version}");
            insert_state_event_in_db(
                &conn,
                &StateEventInsert {
                    event_id: &event_id,
                    document_hash: "docA",
                    domain: "document",
                    fact_type: "write_applied",
                    payload_json: "{}",
                },
            )?;
        }
        record_state_event_peer_ack_in_db(&conn, "docA", 101, "jetbrains-101-a", 5)?;
        record_state_event_peer_ack_in_db(&conn, "docA", 202, "vscode-202-b", 2)?;

        let initial = prune_state_events_to_live_peer_watermark_in_db(
            &conn,
            "docA",
            &[
                (101, "jetbrains-101-a".to_string()),
                (202, "vscode-202-b".to_string()),
            ],
        )?;
        assert_eq!(initial.minimum_acked_version, Some(2));
        assert_eq!(initial.deleted_event_rows, 1);

        let pinned = prune_state_events_to_live_peer_watermark_in_db(
            &conn,
            "docA",
            &[
                (101, "jetbrains-101-a".to_string()),
                (303, "jetbrains-303-new".to_string()),
            ],
        )?;
        assert_eq!(pinned.evicted_peer_rows, 1);
        assert_eq!(
            pinned.minimum_acked_version,
            Some(0),
            "a live registration cannot be skipped before its first ack"
        );
        assert_eq!(pinned.deleted_event_rows, 0);

        let unpinned = prune_state_events_to_live_peer_watermark_in_db(
            &conn,
            "docA",
            &[(101, "jetbrains-101-a".to_string())],
        )?;
        assert_eq!(unpinned.minimum_acked_version, Some(5));
        assert_eq!(unpinned.deleted_event_rows, 3);
        let remaining: Vec<i64> = conn
            .prepare(
                "SELECT document_version FROM state_events \
                 WHERE document_hash = 'docA' ORDER BY document_version",
            )?
            .query_map([], |row| row.get(0))?
            .collect::<std::result::Result<_, _>>()?;
        assert_eq!(remaining, vec![5, 6]);
        assert_eq!(
            load_state_event_peer_acks_from_db(&conn, "docA")?
                .iter()
                .map(|row| row.registration_pid)
                .collect::<Vec<_>>(),
            vec![101]
        );

        let no_live_peers = prune_state_events_to_live_peer_watermark_in_db(&conn, "docA", &[])?;
        assert_eq!(no_live_peers.evicted_peer_rows, 1);
        assert_eq!(no_live_peers.minimum_acked_version, None);
        assert_eq!(no_live_peers.deleted_event_rows, 0);
        assert!(load_state_event_peer_acks_from_db(&conn, "docA")?.is_empty());
        Ok(())
    }

    /// `#retentionwatermarklive`: existing fact-specific count caps remain a
    /// bounded-storage backstop alongside the live-peer replay watermark.
    #[test]
    fn count_cap_retention_remains_active_as_watermark_backstop() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        let conn = open_state_db(dir.path())?;
        for event_id in ["capture-1", "capture-2", "capture-3"] {
            insert_state_event_in_db(
                &conn,
                &StateEventInsert {
                    event_id,
                    document_hash: "docA",
                    domain: "closeout",
                    fact_type: "response_captured",
                    payload_json: "{}",
                },
            )?;
        }
        record_state_event_peer_ack_in_db(&conn, "docA", 101, "jetbrains-101-a", 1)?;

        prune_superseding_fact_to(&conn, "response_captured", 1)?;
        let remaining: Vec<String> = conn
            .prepare(
                "SELECT event_id FROM state_events \
                 WHERE document_hash = 'docA' AND fact_type = 'response_captured' ORDER BY id",
            )?
            .query_map([], |row| row.get(0))?
            .collect::<std::result::Result<_, _>>()?;
        assert_eq!(
            remaining,
            vec!["capture-3".to_string()],
            "count-cap retention remains active as the bounded-storage backstop"
        );
        assert_eq!(
            load_state_event_peer_acks_from_db(&conn, "docA")?[0].acked_version,
            1,
            "retention does not rewrite the acknowledgement ledger"
        );
        Ok(())
    }

    /// `#retentionversion`: the backfill numbers pre-existing rows in `id` order
    /// per document — the same order the projection replays them in — so
    /// migrating an existing ledger cannot reorder history.
    #[test]
    fn document_version_backfill_follows_existing_replay_order() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        std::fs::create_dir_all(dir.path().join(".agent-doc"))?;
        let legacy = Connection::open(state_db_path(dir.path()))?;
        legacy.execute_batch(
            r#"
            CREATE TABLE state_events (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                event_id TEXT NOT NULL UNIQUE,
                document_hash TEXT NOT NULL,
                domain TEXT NOT NULL,
                fact_type TEXT NOT NULL,
                payload_json TEXT NOT NULL,
                timestamp INTEGER NOT NULL
            );
            INSERT INTO state_events (event_id, document_hash, domain, fact_type, payload_json, timestamp) VALUES
                ('a-old', 'docA', 'document', 'write_applied', '{}', 1),
                ('b-old', 'docB', 'document', 'write_applied', '{}', 2),
                ('a-mid', 'docA', 'document', 'write_applied', '{}', 3),
                ('a-new', 'docA', 'document', 'write_applied', '{}', 4);
            "#,
        )?;
        drop(legacy);

        let conn = open_state_db(dir.path())?;
        let versions: Vec<(String, i64)> = conn
            .prepare("SELECT event_id, document_version FROM state_events ORDER BY id")?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<std::result::Result<_, _>>()?;
        assert_eq!(
            versions,
            vec![
                ("a-old".to_string(), 1),
                ("b-old".to_string(), 1),
                ("a-mid".to_string(), 2),
                ("a-new".to_string(), 3),
            ],
            "backfilled versions follow id order within each document"
        );

        // A post-migration append continues from the backfilled high-water mark
        // rather than restarting at 1.
        insert_state_event_in_db(
            &conn,
            &StateEventInsert {
                event_id: "a-fresh",
                document_hash: "docA",
                domain: "document",
                fact_type: "write_applied",
                payload_json: "{}",
            },
        )?;
        let fresh: i64 = conn.query_row(
            "SELECT document_version FROM state_events WHERE event_id = 'a-fresh'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(
            fresh, 4,
            "appends resume above the backfilled high-water mark"
        );
        Ok(())
    }

    /// `#retentionversion`: convergence must repair rows that arrive AFTER the
    /// first pass. This is what a one-shot migration could not do — a still
    /// running older binary kept appending events at the column's `DEFAULT 0`
    /// (55 such rows observed live, newer than the migration record itself), and
    /// a watermark would have read every one as version 0 and deleted them.
    #[test]
    fn document_version_convergence_repairs_stragglers_from_an_older_writer() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        let conn = open_state_db(dir.path())?;
        for event_id in ["a-1", "a-2"] {
            insert_state_event_in_db(
                &conn,
                &StateEventInsert {
                    event_id,
                    document_hash: "docA",
                    domain: "document",
                    fact_type: "write_applied",
                    payload_json: "{}",
                },
            )?;
        }

        // An older binary appends without knowing about the column, so it lands
        // at the `DEFAULT 0`.
        conn.execute(
            "INSERT INTO state_events (event_id, document_hash, domain, fact_type, payload_json, timestamp) \
             VALUES ('a-legacy-1', 'docA', 'document', 'write_applied', '{}', 0)",
            [],
        )?;
        conn.execute(
            "INSERT INTO state_events (event_id, document_hash, domain, fact_type, payload_json, timestamp) \
             VALUES ('a-legacy-2', 'docA', 'document', 'write_applied', '{}', 0)",
            [],
        )?;

        converge_state_event_document_versions(&conn)?;

        let versions: Vec<(String, i64)> = conn
            .prepare("SELECT event_id, document_version FROM state_events ORDER BY id")?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<std::result::Result<_, _>>()?;
        assert_eq!(
            versions,
            vec![
                ("a-1".to_string(), 1),
                ("a-2".to_string(), 2),
                ("a-legacy-1".to_string(), 3),
                ("a-legacy-2".to_string(), 4),
            ],
            "stragglers are numbered in id order ABOVE the document's high-water mark, \
             never left at 0 where a watermark would treat them as already superseded"
        );

        // Idempotent: a second pass with nothing to repair changes nothing.
        converge_state_event_document_versions(&conn)?;
        let after: Vec<(String, i64)> = conn
            .prepare("SELECT event_id, document_version FROM state_events ORDER BY id")?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<std::result::Result<_, _>>()?;
        assert_eq!(versions, after, "convergence is idempotent");
        Ok(())
    }

    /// `#retentionversion`: the every-open convergence guard must be a sparse
    /// index seek. A `(document_hash, document_version)` index cannot seek a
    /// predicate on `document_version` alone, so the old guard scanned the full
    /// event ledger on every controller RPC and thrashed idle processes.
    #[test]
    fn document_version_convergence_probe_uses_sparse_index() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        let conn = open_state_db(dir.path())?;

        let plan: Vec<String> = conn
            .prepare(
                "EXPLAIN QUERY PLAN \
                 SELECT EXISTS(SELECT 1 FROM state_events WHERE document_version = 0)",
            )?
            .query_map([], |row| row.get(3))?
            .collect::<std::result::Result<_, _>>()?;
        assert!(
            plan.iter().any(|detail| {
                detail.contains("state_events_unversioned_document_version")
                    && detail.contains("SEARCH")
            }),
            "unversioned-row guard must seek the sparse index, plan: {plan:?}"
        );

        let index_sql: String = conn.query_row(
            "SELECT sql FROM sqlite_master \
             WHERE type = 'index' AND name = 'state_events_unversioned_document_version'",
            [],
            |row| row.get(0),
        )?;
        assert!(
            index_sql.contains("WHERE document_version = 0"),
            "guard index must stay sparse after convergence: {index_sql}"
        );
        Ok(())
    }

    /// `#retentionversion`: a hot append assigns the next per-document version
    /// by seeking the document's high-water index. It must not replay or scan
    /// the ledger while the controller holds serialized state-event ingress.
    #[test]
    fn state_event_append_high_water_uses_document_version_index() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        let conn = open_state_db(dir.path())?;
        let explain = format!("EXPLAIN QUERY PLAN {INSERT_STATE_EVENT_SQL}");
        let plan: Vec<String> = conn
            .prepare(&explain)?
            .query_map(
                params!["event", "document", "domain", "fact", "{}", 1i64],
                |row| row.get(3),
            )?
            .collect::<std::result::Result<_, _>>()?;
        assert!(
            plan.iter().any(|detail| {
                detail.contains("state_events_document_hash_document_version")
                    && detail.contains("SEARCH")
            }),
            "state-event version assignment must seek the per-document high-water index, plan: {plan:?}"
        );
        Ok(())
    }

    #[test]
    fn authority_handoff_keeps_latest_and_successor_generation_owns_ack() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        let handoff =
            |authority_epoch, controller_generation, payload_json: &str| DocumentAuthorityHandoff {
                document_hash: "doc".to_string(),
                authority_epoch,
                controller_generation,
                payload_json: payload_json.to_string(),
            };
        assert!(enqueue_document_authority_handoff(
            dir.path(),
            &handoff(10, 1, "old")
        )?);
        assert!(!enqueue_document_authority_handoff(
            dir.path(),
            &handoff(9, 1, "stale")
        )?);
        assert!(claim_document_authority_handoff(dir.path(), "doc", 10, 2)?);
        assert!(enqueue_document_authority_handoff(
            dir.path(),
            &handoff(11, 1, "new-from-predecessor")
        )?);

        let retained = load_document_authority_handoffs(dir.path())?;
        assert_eq!(retained.len(), 1);
        assert_eq!(retained[0], handoff(11, 2, "new-from-predecessor"));
        assert!(!claim_document_authority_handoff(dir.path(), "doc", 11, 1)?);
        assert!(!acknowledge_document_authority_handoff(
            dir.path(),
            "doc",
            11,
            1,
            "event-11",
            "new-from-predecessor"
        )?);
        assert!(acknowledge_document_authority_handoff(
            dir.path(),
            "doc",
            11,
            2,
            "event-11",
            "new-from-predecessor"
        )?);
        assert!(load_document_authority_handoffs(dir.path())?.is_empty());
        Ok(())
    }

    fn authority_plane_test_payload(
        event_id: &str,
        authority: agent_doc_state_backbone::DocumentAuthority,
        authority_epoch: u64,
    ) -> String {
        serde_json::to_string(&agent_doc_state_backbone::StateEvent::new(
            event_id,
            agent_doc_state_backbone::StateFact::DocumentAuthorityObserved {
                document_hash: "doc".to_string(),
                authority,
                authority_epoch,
                source: event_id.to_string(),
                reason: "test".to_string(),
                content_hash: None,
                editor_id: None,
            },
        ))
        .unwrap()
    }

    /// GH #486: a newer disk stamp must not displace
    /// an editor observation the controller has not ledgered yet. Each plane
    /// keeps its own newest row, and its own acknowledgement receipt.
    #[test]
    fn authority_handoff_coalesces_per_plane_never_across_planes() -> Result<()> {
        use agent_doc_state_backbone::DocumentAuthority;
        let dir = tempfile::TempDir::new()?;
        let handoff = |authority_epoch, payload_json: &str| DocumentAuthorityHandoff {
            document_hash: "doc".to_string(),
            authority_epoch,
            controller_generation: 1,
            payload_json: payload_json.to_string(),
        };
        let editor = authority_plane_test_payload("editor-10", DocumentAuthority::EditorRelay, 10);
        let disk = authority_plane_test_payload("disk-11", DocumentAuthority::DiskReplica, 11);
        assert!(enqueue_document_authority_handoff(
            dir.path(),
            &handoff(10, &editor)
        )?);
        assert!(enqueue_document_authority_handoff(
            dir.path(),
            &handoff(11, &disk)
        )?);
        assert_eq!(
            load_document_authority_plane_handoffs(dir.path(), "doc")?,
            vec![handoff(10, &editor), handoff(11, &disk)],
            "the disk stamp must keep the unledgered editor observation"
        );
        assert_eq!(
            load_document_authority_handoff(dir.path(), "doc")?,
            Some(handoff(11, &disk)),
            "latest-authority readers still see the newest plane"
        );

        // Within one plane the row stays latest-value.
        let newer_editor =
            authority_plane_test_payload("editor-12", DocumentAuthority::EditorSyncPending, 12);
        let stale_disk = authority_plane_test_payload("disk-9", DocumentAuthority::DiskReplica, 9);
        assert!(enqueue_document_authority_handoff(
            dir.path(),
            &handoff(12, &newer_editor)
        )?);
        assert!(!enqueue_document_authority_handoff(
            dir.path(),
            &handoff(9, &stale_disk)
        )?);
        assert_eq!(
            load_document_authority_handoffs(dir.path())?,
            vec![handoff(11, &disk), handoff(12, &newer_editor)],
        );

        // Acknowledging one plane leaves the other row and keeps one receipt
        // per plane, so neither event drops out of a successor's reconcile.
        assert!(acknowledge_document_authority_handoff(
            dir.path(),
            "doc",
            12,
            1,
            "editor-12",
            &newer_editor
        )?);
        assert_eq!(
            load_document_authority_handoffs(dir.path())?,
            vec![handoff(11, &disk)]
        );
        assert!(acknowledge_document_authority_handoff(
            dir.path(),
            "doc",
            11,
            1,
            "disk-11",
            &disk
        )?);
        assert!(load_document_authority_handoffs(dir.path())?.is_empty());
        assert_eq!(
            load_document_authority_ack_receipts_before(dir.path(), 2)?
                .into_iter()
                .map(|receipt| receipt.event_id)
                .collect::<Vec<_>>(),
            vec!["disk-11".to_string(), "editor-12".to_string()],
        );
        Ok(())
    }

    /// A pre-plane binary's rows (an upgrade recycle's retiring controller can
    /// still write them) move into the per-plane tables on the next open.
    #[test]
    fn legacy_authority_handoff_rows_move_into_plane_tables() -> Result<()> {
        use agent_doc_state_backbone::DocumentAuthority;
        let dir = tempfile::TempDir::new()?;
        let editor = authority_plane_test_payload("editor-10", DocumentAuthority::EditorRelay, 10);
        let path = document_authority_handoff_db_path(dir.path());
        std::fs::create_dir_all(path.parent().unwrap())?;
        {
            let conn = Connection::open(&path)?;
            conn.execute_batch(
                r#"
                CREATE TABLE document_authority_handoffs (
                    document_hash TEXT PRIMARY KEY,
                    authority_epoch INTEGER NOT NULL,
                    controller_generation INTEGER NOT NULL,
                    payload_json TEXT NOT NULL,
                    updated_at INTEGER NOT NULL
                );
                CREATE TABLE document_authority_handoff_ack_receipts (
                    document_hash TEXT NOT NULL,
                    controller_generation INTEGER NOT NULL,
                    authority_epoch INTEGER NOT NULL,
                    event_id TEXT NOT NULL,
                    updated_at INTEGER NOT NULL,
                    PRIMARY KEY (document_hash, controller_generation)
                );
                INSERT INTO document_authority_handoff_ack_receipts
                    VALUES ('doc', 1, 8, 'event-8', 0);
                "#,
            )?;
            conn.execute(
                "INSERT INTO document_authority_handoffs VALUES ('doc', 10, 1, ?1, 0)",
                [&editor],
            )?;
        }

        // A newer disk stamp through the new binary keeps the legacy editor row.
        let disk = authority_plane_test_payload("disk-11", DocumentAuthority::DiskReplica, 11);
        assert!(enqueue_document_authority_handoff(
            dir.path(),
            &DocumentAuthorityHandoff {
                document_hash: "doc".to_string(),
                authority_epoch: 11,
                controller_generation: 1,
                payload_json: disk.clone(),
            },
        )?);
        assert_eq!(
            load_document_authority_plane_handoffs(dir.path(), "doc")?
                .into_iter()
                .map(|handoff| handoff.authority_epoch)
                .collect::<Vec<_>>(),
            vec![10, 11],
        );
        assert_eq!(
            load_document_authority_ack_receipts_before(dir.path(), 2)?,
            vec![DocumentAuthorityAckReceipt {
                document_hash: "doc".to_string(),
                controller_generation: 1,
                authority_epoch: 8,
                event_id: "event-8".to_string(),
            }],
        );
        let conn = Connection::open(&path)?;
        let legacy_rows: i64 = conn.query_row(
            "SELECT (SELECT COUNT(*) FROM document_authority_handoffs) \
                  + (SELECT COUNT(*) FROM document_authority_handoff_ack_receipts)",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(legacy_rows, 0, "moved rows must not be drained twice");
        Ok(())
    }

    /// `#predecessorlandandack`: the receipt outlives the row it acknowledges,
    /// exists only for an acknowledgement that took effect, and flows strictly
    /// to newer generations.
    #[test]
    fn authority_ack_receipt_survives_the_row_and_flows_to_newer_generations() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        let enqueue = |authority_epoch, controller_generation| {
            enqueue_document_authority_handoff(
                dir.path(),
                &DocumentAuthorityHandoff {
                    document_hash: "doc".to_string(),
                    authority_epoch,
                    controller_generation,
                    payload_json: "payload".to_string(),
                },
            )
        };
        let receipt = |authority_epoch, event_id: &str| DocumentAuthorityAckReceipt {
            document_hash: "doc".to_string(),
            controller_generation: 1,
            authority_epoch,
            event_id: event_id.to_string(),
        };
        assert!(enqueue(10, 1)?);

        // A fenced acknowledgement deletes nothing, so it may record nothing.
        assert!(!acknowledge_document_authority_handoff(
            dir.path(),
            "doc",
            10,
            2,
            "event-10",
            "payload"
        )?);
        assert!(load_document_authority_ack_receipts_before(dir.path(), 9)?.is_empty());

        assert!(acknowledge_document_authority_handoff(
            dir.path(),
            "doc",
            10,
            1,
            "event-10",
            "payload"
        )?);
        assert!(load_document_authority_handoffs(dir.path())?.is_empty());
        assert_eq!(
            load_document_authority_ack_receipts_before(dir.path(), 2)?,
            vec![receipt(10, "event-10")],
        );
        assert!(
            load_document_authority_ack_receipts_before(dir.path(), 1)?.is_empty(),
            "a controller never reconciles its own acknowledgements"
        );

        // One receipt per document per generation, keeping the newest epoch.
        assert!(enqueue(12, 1)?);
        assert!(acknowledge_document_authority_handoff(
            dir.path(),
            "doc",
            12,
            1,
            "event-12",
            "payload"
        )?);
        assert!(enqueue(11, 1)?);
        assert!(acknowledge_document_authority_handoff(
            dir.path(),
            "doc",
            11,
            1,
            "event-11",
            "payload"
        )?);
        assert_eq!(
            load_document_authority_ack_receipts_before(dir.path(), 2)?,
            vec![receipt(12, "event-12")],
        );

        // Discarding what was read must not lose what replaced it.
        assert!(!discard_document_authority_ack_receipt(
            dir.path(),
            &receipt(10, "event-10")
        )?);
        assert_eq!(
            load_document_authority_ack_receipts_before(dir.path(), 2)?.len(),
            1
        );
        assert!(discard_document_authority_ack_receipt(
            dir.path(),
            &receipt(12, "event-12")
        )?);
        assert!(load_document_authority_ack_receipts_before(dir.path(), 2)?.is_empty());
        Ok(())
    }

    /// `#sameepochhandoffackloss`: a same-epoch observation upserted after the
    /// drain loaded the row keeps that row. The ACK of the loaded payload must
    /// not delete it and must not record a receipt for an event the row no
    /// longer holds.
    #[test]
    fn authority_ack_keeps_same_epoch_payload_replaced_before_ack() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        let handoff = |payload_json: &str| DocumentAuthorityHandoff {
            document_hash: "doc".to_string(),
            authority_epoch: 10,
            controller_generation: 1,
            payload_json: payload_json.to_string(),
        };
        assert!(enqueue_document_authority_handoff(
            dir.path(),
            &handoff("source-a")
        )?);
        assert!(claim_document_authority_handoff(dir.path(), "doc", 10, 2)?);
        assert!(enqueue_document_authority_handoff(
            dir.path(),
            &handoff("source-b")
        )?);

        let retained = load_document_authority_handoffs(dir.path())?;
        assert_eq!(retained.len(), 1);
        assert_eq!(retained[0].payload_json, "source-b");
        assert_eq!(retained[0].authority_epoch, 10);
        // Claim raised the generation; the same-epoch upsert kept it.
        assert_eq!(retained[0].controller_generation, 2);
        assert!(!acknowledge_document_authority_handoff(
            dir.path(),
            "doc",
            10,
            2,
            "event-a",
            "source-a"
        )?);
        let kept = load_document_authority_handoffs(dir.path())?;
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].payload_json, "source-b");
        assert_eq!(kept[0].controller_generation, 2);
        assert!(
            load_document_authority_ack_receipts_before(dir.path(), 3)?.is_empty(),
            "a payload the row no longer holds is not an acknowledgement"
        );

        assert!(acknowledge_document_authority_handoff(
            dir.path(),
            "doc",
            10,
            2,
            "event-b",
            "source-b"
        )?);
        assert!(load_document_authority_handoffs(dir.path())?.is_empty());
        assert_eq!(
            load_document_authority_ack_receipts_before(dir.path(), 3)?,
            vec![DocumentAuthorityAckReceipt {
                document_hash: "doc".to_string(),
                controller_generation: 2,
                authority_epoch: 10,
                event_id: "event-b".to_string(),
            }]
        );
        Ok(())
    }

    /// `#abandonedreplacementhandoff`: an ordinary claim cannot move a generation
    /// backwards. Reclaim names the abandoned generation and moves only that claim.
    #[test]
    fn reclaim_abandoned_authority_handoff_moves_one_higher_generation_back() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        assert!(enqueue_document_authority_handoff(
            dir.path(),
            &DocumentAuthorityHandoff {
                document_hash: "doc".to_string(),
                authority_epoch: 10,
                controller_generation: 1,
                payload_json: "payload".to_string(),
            },
        )?);
        assert!(claim_document_authority_handoff(dir.path(), "doc", 10, 3)?);
        assert!(!claim_document_authority_handoff(dir.path(), "doc", 10, 1)?);
        assert!(!reclaim_abandoned_document_authority_handoff(
            dir.path(),
            "doc",
            10,
            2,
            1,
        )?);
        assert!(reclaim_abandoned_document_authority_handoff(
            dir.path(),
            "doc",
            10,
            3,
            1,
        )?);
        let retained = load_document_authority_handoffs(dir.path())?;
        assert_eq!(retained.len(), 1);
        assert_eq!(retained[0].controller_generation, 1);
        assert!(!reclaim_abandoned_document_authority_handoff(
            dir.path(),
            "doc",
            10,
            3,
            1,
        )?);
        Ok(())
    }

    /// `#abandonedreplacementhandoff`: receipts newer than the reader are visible
    /// to `load_after` and invisible to `load_before`.
    #[test]
    fn authority_ack_receipt_after_exposes_only_newer_generations() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        assert!(enqueue_document_authority_handoff(
            dir.path(),
            &DocumentAuthorityHandoff {
                document_hash: "doc".to_string(),
                authority_epoch: 10,
                controller_generation: 2,
                payload_json: "payload".to_string(),
            },
        )?);
        assert!(acknowledge_document_authority_handoff(
            dir.path(),
            "doc",
            10,
            2,
            "event-10",
            "payload",
        )?);
        assert!(load_document_authority_ack_receipts_before(dir.path(), 1)?.is_empty());
        assert_eq!(
            load_document_authority_ack_receipts_after(dir.path(), 1)?
                .iter()
                .map(|receipt| receipt.controller_generation)
                .collect::<Vec<_>>(),
            vec![2],
        );
        assert!(load_document_authority_ack_receipts_after(dir.path(), 2)?.is_empty());
        Ok(())
    }

    /// `#retentionperiodic`: the interval stamp is keyed by database path. A
    /// single process opens several projects' `state.db` (the cross-project
    /// controller sweeps walk every root), so a process-global stamp would let
    /// the first project consume the window and leave every other project
    /// unpruned — the same one-prune-per-process gap, sliced by project.
    #[test]
    fn retention_interval_is_tracked_per_database_not_per_process() -> Result<()> {
        // Build one over-cap database, then clone the FILE into two fresh
        // project roots. Retention runs on open, so the rows must already exist
        // before the first `open_state_db` for each path.
        let seed = tempfile::TempDir::new()?;
        {
            let conn = open_state_db(seed.path())?;
            // One transaction: 5k autocommit inserts are one fsync each and
            // overran the test timeout on a loaded machine.
            let tx = crate::immediate_transaction_unchecked(&conn)?;
            for i in 0..(DOCUMENT_AUTHORITY_OBSERVED_MAX_ROWS + 25) {
                tx.execute(
                    "INSERT INTO state_events (event_id, document_hash, domain, fact_type, payload_json, timestamp) \
                     VALUES (?1, 'docA', 'document', 'document_authority_observed', '{}', 0)",
                    [format!("obs-{i}")],
                )?;
            }
            // The seed's own open stamped a clean pass; the clones model
            // databases whose last pass is older than the interval.
            tx.execute(
                "DELETE FROM project_runtime_state WHERE state_key = ?1",
                [STATE_EVENT_RETENTION_STAMP_KEY],
            )?;
            tx.commit()?;
        }

        let clone_seed = |root: &Path| -> Result<()> {
            let target = state_db_path(root);
            std::fs::create_dir_all(target.parent().expect("state db has a parent"))?;
            std::fs::copy(state_db_path(seed.path()), &target)?;
            Ok(())
        };
        let observations = |conn: &Connection| -> Result<i64> {
            Ok(conn.query_row(
                "SELECT COUNT(*) FROM state_events WHERE fact_type = 'document_authority_observed'",
                [],
                |row| row.get(0),
            )?)
        };

        let first = tempfile::TempDir::new()?;
        let second = tempfile::TempDir::new()?;
        clone_seed(first.path())?;
        clone_seed(second.path())?;

        // Both opens land well inside one interval. Per-database keying means the
        // SECOND project still prunes rather than inheriting the first's
        // freshly-claimed window.
        let first_conn = open_state_db(first.path())?;
        assert_eq!(
            observations(&first_conn)?,
            DOCUMENT_AUTHORITY_OBSERVED_MAX_ROWS,
            "the first database is pruned to its cap on open"
        );
        let second_conn = open_state_db(second.path())?;
        assert_eq!(
            observations(&second_conn)?,
            DOCUMENT_AUTHORITY_OBSERVED_MAX_ROWS,
            "a second database opened in the same process must not inherit the first's interval window"
        );
        Ok(())
    }

    /// `#retentionperiodic`: retention used to latch once per process, so a
    /// long-lived `controller serve` pruned at startup and then accumulated
    /// forever. The first pass is always due; later passes wait out the interval.
    #[test]
    fn state_event_retention_is_due_first_then_only_after_the_interval() {
        let interval = Duration::from_secs(900);
        assert!(
            state_event_retention_due(u64::MAX, 0, interval),
            "the first open in a process must always prune"
        );
        assert!(
            !state_event_retention_due(1_000, 1_000 + 899_999, interval),
            "a per-RPC open inside the interval must not rescan state_events"
        );
        assert!(
            state_event_retention_due(1_000, 1_000 + 900_000, interval),
            "a long-lived process must re-prune once the interval elapses"
        );
        assert!(
            state_event_retention_due(5_000, 1_000, interval),
            "a non-monotonic clock is treated as due rather than deferring forever"
        );
    }

    /// `#deferredintentretention`: the agent-owned deferral lineage ACCUMULATES
    /// into `pending_write_journal`, so retention must follow the projection's
    /// own `drain(..=index)` rule rather than a keep-newest-N cap. Unconverged
    /// intents and the independent external-disk lineage must both survive.
    #[test]
    fn converged_document_write_intents_are_pruned_but_live_intents_survive() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        let conn = open_state_db(dir.path())?;

        let deferred = |event_id: &str, doc: &str, intent: &str, target: &str, reason: &str| {
            let payload = format!(
                r#"{{"fact":{{"intent_id":"{intent}","target_hash":"{target}","reason":"{reason}"}}}}"#
            );
            conn.execute(
                "INSERT INTO state_events (event_id, document_hash, domain, fact_type, payload_json, timestamp) \
                 VALUES (?1, ?2, 'document', 'document_write_deferred', ?3, 0)",
                rusqlite::params![event_id, doc, payload],
            )
        };
        let converged = |event_id: &str, doc: &str, intent: &str, target: &str| {
            let payload =
                format!(r#"{{"fact":{{"intent_id":"{intent}","target_hash":"{target}"}}}}"#);
            conn.execute(
                "INSERT INTO state_events (event_id, document_hash, domain, fact_type, payload_json, timestamp) \
                 VALUES (?1, ?2, 'document', 'document_write_converged', ?3, 0)",
                rusqlite::params![event_id, doc, payload],
            )
        };

        // docA: i1 and i2 both deferred; only i2 later converges. `drain(..=i2)`
        // settles the whole prefix, so BOTH die. i3 raced ahead of the ACK and
        // must survive.
        deferred("a-d1", "docA", "i1", "t1", "crdt_delivery_ack_pending")?;
        deferred("a-d2", "docA", "i2", "t2", "crdt_delivery_ack_pending")?;
        converged("a-c2", "docA", "i2", "t2")?;
        deferred("a-d3", "docA", "i3", "t3", "crdt_delivery_ack_pending")?;
        // The external-disk lineage is independent — never drained by an
        // agent-lineage convergence, even though it is older than a-c2.
        deferred(
            "a-ext",
            "docA",
            "iext",
            "text",
            EXTERNAL_DISK_DEFERRAL_REASON,
        )?;
        // docB never converges anything: a busy neighbour must not drain it.
        deferred("b-d1", "docB", "j1", "u1", "crdt_delivery_ack_pending")?;

        prune_converged_document_write_intents(&conn)?;

        let mut survivors: Vec<String> = conn
            .prepare(
                "SELECT event_id FROM state_events \
                 WHERE fact_type = 'document_write_deferred' ORDER BY event_id",
            )?
            .query_map([], |row| row.get(0))?
            .collect::<std::result::Result<_, _>>()?;
        survivors.sort();
        assert_eq!(
            survivors,
            vec!["a-d3".to_string(), "a-ext".to_string(), "b-d1".to_string()],
            "converged prefix drops; unconverged, external-disk, and other documents survive"
        );

        // A converged row that matches on intent but NOT on target_hash is not
        // the one the projection drained, so it must not license a delete.
        deferred("c-d1", "docC", "k1", "v1", "crdt_delivery_ack_pending")?;
        converged("c-c1", "docC", "k1", "v-other")?;
        prune_converged_document_write_intents(&conn)?;
        let doc_c: i64 = conn.query_row(
            "SELECT COUNT(*) FROM state_events \
             WHERE fact_type = 'document_write_deferred' AND document_hash = 'docC'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(
            doc_c, 1,
            "convergence must match (intent_id, target_hash) exactly, as the projection does"
        );
        Ok(())
    }

    #[test]
    fn crdt_recovery_checkpoint_prune_is_a_no_op_below_the_cap() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        let conn = open_state_db(dir.path())?;
        conn.execute(
            "INSERT INTO state_events (event_id, document_hash, domain, fact_type, payload_json, timestamp) \
             VALUES ('only', 'docA', 'document', 'crdt_recovery_projection_checkpointed', '{}', 0)",
            [],
        )?;
        prune_superseding_fact_to(&conn, "crdt_recovery_projection_checkpointed", 2)?;
        let remaining: i64 = conn.query_row(
            "SELECT COUNT(*) FROM state_events WHERE fact_type = 'crdt_recovery_projection_checkpointed'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(remaining, 1, "a lone checkpoint must never be pruned");
        Ok(())
    }

    #[test]
    fn coordination_lease_claim_is_atomic_and_survives_reopen() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        let first = CoordinationLeaseRecord {
            scope_kind: "queue_orphan_drain_backoff".to_string(),
            scope_id: "doc-a".to_string(),
            holder: "controller-orphan-drain".to_string(),
            holder_pid: Some(11),
            heartbeat_secs: 1_000,
        };
        let conn = open_state_db(dir.path())?;
        assert!(claim_coordination_lease_if_expired_in_db(
            &conn, &first, 910
        )?);

        let too_soon = CoordinationLeaseRecord {
            holder_pid: Some(22),
            heartbeat_secs: 1_050,
            ..first.clone()
        };
        assert!(!claim_coordination_lease_if_expired_in_db(
            &conn, &too_soon, 960
        )?);
        drop(conn);

        let reopened = open_state_db(dir.path())?;
        assert_eq!(
            load_coordination_lease_from_db(&reopened, "queue_orphan_drain_backoff", "doc-a")?,
            Some(first.clone()),
            "a rejected contender must not overwrite the durable claim"
        );

        let elapsed = CoordinationLeaseRecord {
            holder_pid: Some(33),
            heartbeat_secs: 1_090,
            ..first
        };
        assert!(claim_coordination_lease_if_expired_in_db(
            &reopened, &elapsed, 1_000
        )?);
        assert_eq!(
            load_coordination_lease_from_db(&reopened, "queue_orphan_drain_backoff", "doc-a")?,
            Some(elapsed),
            "the claim becomes eligible exactly at the interval boundary"
        );
        Ok(())
    }

    #[test]
    fn numeric_runtime_state_upsert_is_atomic_and_monotonic() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        let first = open_state_db(dir.path())?;
        let second = open_state_db(dir.path())?;

        assert_eq!(
            upsert_max_u64_project_runtime_state_in_db(&first, "pressure", 50, 1_000)?,
            50,
        );
        assert_eq!(
            upsert_max_u64_project_runtime_state_in_db(&second, "pressure", 25, 2_000)?,
            50,
            "a later contender must not lower the shared cooldown marker",
        );
        assert_eq!(
            load_project_runtime_state_from_db(&first, "pressure")?.as_deref(),
            Some("50"),
        );
        Ok(())
    }

    #[test]
    fn effective_queue_control_for_path_uses_canonical_document_identity() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        let file = dir.path().join("tasks/payments-ledger.md");
        std::fs::create_dir_all(file.parent().unwrap())?;
        std::fs::write(&file, "---\nagent: codex\n---\n")?;
        let canonical = file.canonicalize()?;
        let conn = open_state_db(dir.path())?;
        upsert_queue_control_in_db(
            &conn,
            &QueueControlInsert {
                scope_kind: "document",
                scope_id: &canonical.to_string_lossy(),
                state: "paused",
                reason: Some("file cache conflict quarantine"),
                operation_receipt_id: Some(7),
                actor_generation: None,
                target_item_id: None,
                lease_expires_at: None,
            },
        )?;
        drop(conn);

        let control = load_effective_queue_control_for_path(dir.path(), &file)?
            .expect("canonical document pause should be visible to route admission");
        assert_eq!(control.state, "paused");
        assert_eq!(
            control.reason.as_deref(),
            Some("file cache conflict quarantine")
        );
        Ok(())
    }

    /// `#q-8383c546c6ca`: a clean pass in one process stamps the database, so
    /// the next short-lived process (a hook, a preflight) skips the pass on its
    /// first open instead of re-running every correlated scan. A missing or
    /// stale stamp is due, as before.
    #[test]
    fn retention_interval_is_shared_across_processes_by_a_durable_stamp() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        let conn = open_state_db(dir.path())?;
        let key = conn.path().unwrap_or_default().to_string();
        let stamp = || -> Result<Option<String>> {
            load_project_runtime_state_from_db(&conn, STATE_EVENT_RETENTION_STAMP_KEY)
        };
        assert!(
            stamp()?.is_some(),
            "the first clean pass stamps the database"
        );
        let insert_steering = |label: &str, count: usize| -> Result<()> {
            for i in 0..count {
                conn.execute(
                    "INSERT INTO state_events (event_id, document_hash, domain, fact_type, payload_json, timestamp) \
                     VALUES (?1, 'docA', 'closeout', 'realtime_steering_observed', ?2, 0)",
                    rusqlite::params![
                        format!("steer-{label}-{i}"),
                        r#"{"fact":{"cycle_id":"cycle-1"}}"#
                    ],
                )?;
            }
            Ok(())
        };
        let steering = || -> Result<i64> {
            Ok(conn.query_row(
                "SELECT COUNT(*) FROM state_events WHERE fact_type = 'realtime_steering_observed'",
                [],
                |row| row.get(0),
            )?)
        };
        // A new process: no in-memory stamp for this database.
        let forget_process_stamp = || {
            if let Some(stamps) = STATE_EVENT_RETENTION_LAST_RUN_MS.lock().as_mut() {
                stamps.remove(&key);
            }
        };

        insert_steering("fresh", 3)?;
        forget_process_stamp();
        run_state_event_retention_if_due(&conn);
        assert_eq!(
            steering()?,
            3,
            "a fresh durable stamp from another process skips the pass"
        );

        conn.execute(
            "DELETE FROM project_runtime_state WHERE state_key = ?1",
            [STATE_EVENT_RETENTION_STAMP_KEY],
        )?;
        forget_process_stamp();
        run_state_event_retention_if_due(&conn);
        assert_eq!(steering()?, 1, "without a stamp the pass runs");
        assert!(stamp()?.is_some(), "the clean pass stamps again");

        let stale_ms =
            retention_wall_clock_ms() - STATE_EVENT_RETENTION_INTERVAL.as_millis() as u64 - 1;
        upsert_project_runtime_state_in_db(
            &conn,
            STATE_EVENT_RETENTION_STAMP_KEY,
            &stale_ms.to_string(),
            stale_ms,
        )?;
        insert_steering("stale", 2)?;
        forget_process_stamp();
        run_state_event_retention_if_due(&conn);
        assert_eq!(steering()?, 1, "a stamp older than the interval is due");
        Ok(())
    }

    /// The periodic retention pass (not just the individual prune helpers)
    /// bounds superseded realtime steering snapshots per document-cycle and
    /// undo checkpoint/clear snapshots per document. Live `haiven-dev` on
    /// 2026-11-02 retained 36k steering rows (109 MB) and 1,223 undo
    /// checkpoints (78 MB) because the retention pass never visited them.
    #[test]
    fn periodic_retention_bounds_realtime_steering_and_undo_facts() -> Result<()> {
        let dir = tempfile::TempDir::new()?;
        let conn = open_state_db(dir.path())?;
        let insert = |event_id: &str, fact_type: &str, payload: &str| {
            conn.execute(
                "INSERT INTO state_events (event_id, document_hash, domain, fact_type, payload_json, timestamp) \
                 VALUES (?1, 'docA', 'closeout', ?2, ?3, 0)",
                rusqlite::params![event_id, fact_type, payload],
            )
        };
        for i in 0..5 {
            insert(
                &format!("steer-{i}"),
                "realtime_steering_observed",
                r#"{"fact":{"cycle_id":"cycle-1"}}"#,
            )?;
            insert(&format!("checkpoint-{i}"), "undo_checkpointed", "{}")?;
            insert(&format!("clear-{i}"), "undo_checkpoint_cleared", "{}")?;
        }

        // Force the interval gate open for this database, as a later open after
        // the retention interval would.
        let key = conn.path().unwrap_or_default().to_string();
        if let Some(stamps) = STATE_EVENT_RETENTION_LAST_RUN_MS.lock().as_mut() {
            stamps.remove(&key);
        }
        conn.execute(
            "DELETE FROM project_runtime_state WHERE state_key = ?1",
            [STATE_EVENT_RETENTION_STAMP_KEY],
        )?;
        run_state_event_retention_if_due(&conn);

        let count = |fact_type: &str| -> Result<i64> {
            Ok(conn.query_row(
                "SELECT COUNT(*) FROM state_events WHERE fact_type = ?1",
                [fact_type],
                |row| row.get(0),
            )?)
        };
        assert_eq!(count("realtime_steering_observed")?, 1);
        assert_eq!(count("undo_checkpointed")?, 2);
        assert_eq!(count("undo_checkpoint_cleared")?, 2);
        Ok(())
    }
}

#[cfg(test)]
mod state_db_corruption_evidence_tests {
    use super::*;

    fn write_state_db(dir: &Path, bytes: &[u8]) -> PathBuf {
        let path = state_db_path(dir);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, bytes).unwrap();
        reset_state_db_schema_convergence_memo();
        path
    }

    /// The measured fact that falsified the previous `#flakystatedbfixture`
    /// theory, pinned so it cannot be re-guessed.
    ///
    /// 0.35.235 shipped a branch that removed a zero-byte `state.db` and
    /// reinitialised it, on the premise that a writer which created the file
    /// and died before writing the header left a file SQLite would reject.
    /// SQLite does no such thing: it initialises an empty file as a new
    /// database. The branch was therefore unreachable through the failure it
    /// claimed to fix, its four tests passed with the branch deleted, and —
    /// worse — `open_and_init_state_db` can also fail on a *lock* error while a
    /// concurrent process is still initialising the same 0-byte file, so the
    /// branch would have unlinked a database another process was creating.
    #[test]
    fn a_zero_byte_state_db_opens_cleanly_and_is_never_corruption() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_state_db(dir.path(), b"");
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 0);

        let conn = open_state_db(dir.path()).expect("a zero-byte state db initialises normally");
        drop(conn);

        assert!(
            std::fs::read(&path)
                .unwrap()
                .starts_with(SQLITE_FILE_HEADER),
            "the empty file must have become a real database"
        );
    }

    /// A file that was never a database must say so, and must carry its bytes
    /// into the refusal. Without the evidence layer the operator sees only the
    /// path, which is why every sighting so far restarted the diagnosis.
    #[test]
    fn a_foreign_state_db_refusal_carries_its_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let sentinel = b"not a database at all";
        let path = write_state_db(dir.path(), sentinel);

        let err = open_state_db(dir.path())
            .expect_err("a non-empty invalid db must not be replaced automatically");
        let rendered = format!("{err:#}");

        assert!(
            rendered.contains("refusing automatic replacement"),
            "fail-closed refusal must survive: {rendered}"
        );
        assert!(
            rendered.contains("header=foreign"),
            "a file that was never a database must be classified: {rendered}"
        );
        assert!(
            rendered.contains(&format!("main={} bytes", sentinel.len())),
            "the refusal must record the length: {rendered}"
        );
        assert!(
            rendered.contains("first16=6e6f7420612064617461626173652061"),
            "the refusal must record the leading bytes: {rendered}"
        );
        assert!(
            rendered.contains("(not a database a)"),
            "printable rendering makes a text sentinel obvious: {rendered}"
        );
        assert!(
            rendered.contains("wal=absent") && rendered.contains("shm=absent"),
            "sibling WAL/SHM state distinguishes a torn ledger: {rendered}"
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            sentinel,
            "the bytes must be preserved as evidence"
        );
    }

    /// A torn page-1 of a *real* ledger is the other half of the diagnosis: the
    /// header is gone, but live WAL/SHM siblings prove the file was a working
    /// database moments earlier. The refusal must make that distinguishable
    /// from the sentinel case above.
    #[test]
    fn a_torn_ledger_refusal_reports_its_live_siblings() {
        let dir = tempfile::tempdir().unwrap();
        let path = state_db_path(dir.path());
        reset_state_db_schema_convergence_memo();
        drop(open_state_db(dir.path()).expect("build a real ledger first"));
        std::fs::write(path.with_extension("db-wal"), vec![0u8; 4096]).unwrap();
        std::fs::write(&path, vec![0xAAu8; 8192]).unwrap();
        reset_state_db_schema_convergence_memo();

        let err = open_state_db(dir.path()).expect_err("a torn ledger must fail closed");
        let rendered = format!("{err:#}");

        assert!(rendered.contains("header=foreign"), "{rendered}");
        assert!(rendered.contains("main=8192 bytes"), "{rendered}");
        assert!(
            rendered.contains("wal=4096 bytes"),
            "a live WAL sibling is what separates a torn ledger from a sentinel: {rendered}"
        );
    }

    /// A ledger whose header is intact but whose pages are damaged must still
    /// be reported as `sqlite`, so the operator knows `.recover` is worth
    /// running rather than assuming the file was junk.
    #[test]
    fn a_damaged_but_real_ledger_is_classified_as_sqlite() {
        let dir = tempfile::tempdir().unwrap();
        let path = state_db_path(dir.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut bytes = SQLITE_FILE_HEADER.to_vec();
        bytes.extend(std::iter::repeat_n(0xFFu8, 8192 - bytes.len()));
        std::fs::write(&path, &bytes).unwrap();
        reset_state_db_schema_convergence_memo();

        let err = open_state_db(dir.path()).expect_err("a damaged ledger must fail closed");
        let rendered = format!("{err:#}");
        assert!(
            rendered.contains("header=sqlite"),
            "an intact magic must not be called foreign: {rendered}"
        );
    }

    /// A missing file is the ordinary first open and must not go anywhere near
    /// the corruption path.
    #[test]
    fn a_missing_state_db_is_created_normally() {
        let dir = tempfile::tempdir().unwrap();
        let path = state_db_path(dir.path());
        assert!(!path.exists());
        reset_state_db_schema_convergence_memo();

        open_state_db(dir.path()).expect("a fresh project must open");
        assert!(path.exists());
    }

    #[test]
    fn editor_view_binding_reload_and_retention_keep_latest_per_document() {
        let dir = tempfile::tempdir().unwrap();
        reset_state_db_schema_convergence_memo();
        let conn = open_state_db(dir.path()).unwrap();
        let insert = |event_id: &str, document_hash: &str, epoch: u64| {
            let payload = format!(
                r#"{{"event_id":"{event_id}","fact":{{"type":"editor_view_binding_observed","document_hash":"{document_hash}","canonical_path":"/tmp/{document_hash}.md","binding_epoch":{epoch},"state":{{"phase":"released","binding":{{"view_id":"view-{document_hash}","client_family":"client","surface_id":"dock","surface_generation":1,"view_session":"view-session"}},"reason":"owner_closed","destination":"main_stash"}}}}}}"#
            );
            insert_state_event_in_db(
                &conn,
                &StateEventInsert {
                    event_id,
                    document_hash,
                    domain: "editor_view",
                    fact_type: EDITOR_VIEW_BINDING_FACT_TYPE,
                    payload_json: &payload,
                },
            )
            .unwrap();
        };
        insert("a-1", "doc-a", 1);
        insert("b-1", "doc-b", 1);
        insert("a-2", "doc-a", 2);
        insert("a-stale", "doc-a", 1);

        let hydrated = load_latest_editor_view_bindings_from_db(&conn).unwrap();
        assert_eq!(hydrated.len(), 2);
        assert_eq!(
            hydrated
                .iter()
                .map(|event| (event.document_hash.as_str(), event.event_id.as_str()))
                .collect::<Vec<_>>(),
            vec![("doc-b", "b-1"), ("doc-a", "a-2")]
        );

        prune_editor_view_binding_facts(&conn).unwrap();
        let retained =
            load_state_events_by_fact_type_from_db(&conn, EDITOR_VIEW_BINDING_FACT_TYPE).unwrap();
        assert_eq!(retained.len(), 2);
        assert!(
            retained
                .iter()
                .all(|event| event.event_id != "a-1" && event.event_id != "a-stale")
        );
    }

    fn insert_queue_control_test_actor(
        conn: &Connection,
        document_id: &str,
        generation: u64,
        state: &str,
    ) {
        conn.execute(
            "INSERT INTO documents (document_id, canonical_path, session_id, generation, pane_id, window_id, harness_id, actor_state) VALUES (?1, ?1, 'session', ?2, '%1', '@1', 'codex', ?3)",
            params![document_id, i64::try_from(generation).unwrap(), state],
        )
        .unwrap();
    }

    #[test]
    fn legacy_idle_drain_expires_but_pause_survives_restart() {
        let dir = tempfile::tempdir().unwrap();
        reset_state_db_schema_convergence_memo();
        let document_id = dir.path().join("task.md").to_string_lossy().into_owned();
        let conn = open_state_db(dir.path()).unwrap();
        insert_queue_control_test_actor(&conn, &document_id, 20, "ready");
        upsert_queue_control_in_db(
            &conn,
            &QueueControlInsert {
                scope_kind: "document",
                scope_id: &document_id,
                state: "draining",
                reason: Some("legacy diagnostic-only until-id"),
                operation_receipt_id: Some(31),
                actor_generation: None,
                target_item_id: None,
                lease_expires_at: None,
            },
        )
        .unwrap();
        conn.execute(
            "UPDATE queue_controls SET updated_at = ?1 WHERE scope_kind = 'document' AND scope_id = ?2",
            params![
                i64::try_from(timestamp_secs() - DEFAULT_QUEUE_DRAIN_LEASE_SECS - 1).unwrap(),
                document_id
            ],
        )
        .unwrap();
        drop(conn);

        // Re-open simulates controller restart and legacy-column migration.
        let conn = open_state_db(dir.path()).unwrap();
        let stale = load_queue_control_from_db(&conn, "document", &document_id)
            .unwrap()
            .unwrap();
        assert!(!stale.effective);
        assert_eq!(
            stale.effectiveness_reason.as_deref(),
            Some("legacy_drain_lease_expired_at_idle")
        );
        assert!(
            load_effective_queue_control_from_db(
                &conn,
                &document_id,
                &dir.path().to_string_lossy()
            )
            .unwrap()
            .is_none()
        );

        upsert_queue_control_in_db(
            &conn,
            &QueueControlInsert {
                scope_kind: "document",
                scope_id: &document_id,
                state: "paused",
                reason: Some("operator pause"),
                operation_receipt_id: None,
                actor_generation: Some(1),
                target_item_id: None,
                lease_expires_at: Some(1),
            },
        )
        .unwrap();
        drop(conn);
        let conn = open_state_db(dir.path()).unwrap();
        let paused = load_queue_control_from_db(&conn, "document", &document_id)
            .unwrap()
            .unwrap();
        assert!(paused.effective);
        assert_eq!(
            paused.effectiveness_reason.as_deref(),
            Some("explicit_pause")
        );
    }

    #[test]
    fn legacy_queue_control_table_adds_structured_drain_columns_without_losing_row() {
        let dir = tempfile::tempdir().unwrap();
        let path = state_db_path(dir.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let legacy = Connection::open(&path).unwrap();
        legacy
            .execute_batch(
                "CREATE TABLE queue_controls (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    scope_kind TEXT NOT NULL,
                    scope_id TEXT NOT NULL,
                    state TEXT NOT NULL,
                    reason TEXT,
                    operation_receipt_id INTEGER,
                    updated_at INTEGER NOT NULL,
                    UNIQUE(scope_kind, scope_id)
                );
                INSERT INTO queue_controls (scope_kind, scope_id, state, reason, operation_receipt_id, updated_at)
                VALUES ('document', '/tmp/legacy.md', 'draining', 'legacy drain', 31, 1);",
            )
            .unwrap();
        drop(legacy);
        reset_state_db_schema_convergence_memo();

        let conn = open_state_db(dir.path()).unwrap();
        for column in ["actor_generation", "target_item_id", "lease_expires_at"] {
            assert!(column_exists(&conn, "queue_controls", column).unwrap());
        }
        let control = load_queue_control_from_db(&conn, "document", "/tmp/legacy.md")
            .unwrap()
            .unwrap();
        assert_eq!(control.operation_receipt_id, Some(31));
        assert_eq!(control.actor_generation, None);
        assert_eq!(control.target_item_id, None);
        assert_eq!(control.lease_expires_at, None);
        assert!(!control.effective);
        assert_eq!(
            control.effectiveness_reason.as_deref(),
            Some("drain_actor_absent")
        );
    }

    #[test]
    fn drain_generation_target_and_live_turn_prevent_premature_retirement() {
        let dir = tempfile::tempdir().unwrap();
        reset_state_db_schema_convergence_memo();
        let document_id = dir.path().join("task.md").to_string_lossy().into_owned();
        let conn = open_state_db(dir.path()).unwrap();
        insert_queue_control_test_actor(&conn, &document_id, 20, "busy");
        upsert_queue_control_in_db(
            &conn,
            &QueueControlInsert {
                scope_kind: "document",
                scope_id: &document_id,
                state: "draining",
                reason: Some("drain target"),
                operation_receipt_id: None,
                actor_generation: Some(20),
                target_item_id: Some("#target"),
                lease_expires_at: Some(timestamp_secs() - 60 * 60),
            },
        )
        .unwrap();
        let live = load_queue_control_from_db(&conn, "document", &document_id)
            .unwrap()
            .unwrap();
        assert!(live.effective, "a pending target must retain the drain");
        assert_eq!(
            live.effectiveness_reason.as_deref(),
            Some("drain_target_pending_through_target")
        );

        conn.execute(
            "UPDATE documents SET actor_state = 'ready' WHERE document_id = ?1",
            [&document_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO queue_heads (document_id, queue_name, generation, head_id, prompt, state, priority, selected_at, updated_at) VALUES (?1, 'agent:queue', 20, '#before-target', 'before target', 'running', 0, 1, 1)",
            [&document_id],
        )
        .unwrap();
        let non_head_target = load_queue_control_from_db(&conn, "document", &document_id)
            .unwrap()
            .unwrap();
        assert!(non_head_target.effective);
        assert_eq!(
            non_head_target.effectiveness_reason.as_deref(),
            Some("drain_target_pending_through_target")
        );

        conn.execute(
            "DELETE FROM documents WHERE document_id = ?1",
            [&document_id],
        )
        .unwrap();
        let actor_absent = load_queue_control_from_db(&conn, "document", &document_id)
            .unwrap()
            .unwrap();
        assert!(actor_absent.effective);
        assert_eq!(
            actor_absent.effectiveness_reason.as_deref(),
            Some("drain_target_pending_actor_absent")
        );

        insert_queue_control_test_actor(&conn, &document_id, 20, "ready");
        conn.execute(
            "UPDATE queue_heads SET head_id = '#target', prompt = 'target' WHERE document_id = ?1",
            [&document_id],
        )
        .unwrap();
        let targeted = load_queue_control_from_db(&conn, "document", &document_id)
            .unwrap()
            .unwrap();
        assert!(targeted.effective);
        assert_eq!(
            targeted.effectiveness_reason.as_deref(),
            Some("drain_target_present_head")
        );

        conn.execute(
            "UPDATE documents SET generation = 21 WHERE document_id = ?1",
            [&document_id],
        )
        .unwrap();
        let superseded = load_queue_control_from_db(&conn, "document", &document_id)
            .unwrap()
            .unwrap();
        assert!(
            !superseded.effective,
            "an old generation cannot fence its successor"
        );
        assert!(
            superseded
                .effectiveness_reason
                .as_deref()
                .unwrap()
                .starts_with("drain_generation_superseded")
        );

        conn.execute(
            "UPDATE documents SET generation = 20 WHERE document_id = ?1",
            [&document_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO document_cycles (document_id, cycle_id, state, queue_head_id, response_commit, updated_at) VALUES (?1, 'cycle-target', 'committed', '#target', 'abc123', ?2)",
            params![document_id, i64::try_from(timestamp_secs()).unwrap()],
        )
        .unwrap();
        let completed = load_queue_control_from_db(&conn, "document", &document_id)
            .unwrap()
            .unwrap();
        assert!(!completed.effective);
        assert_eq!(
            completed.effectiveness_reason.as_deref(),
            Some("drain_target_completed")
        );
    }
}
