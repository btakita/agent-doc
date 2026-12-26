//! Live wiring of the CRDT relay/commit-barrier into the finalize + disk paths
//! (`#crdtauth4` cutover).
//!
//! The state-vector sync primitive (`agent_doc_merge::crdt_sync`), the authority
//! state machine ([`agent_doc_document_realtime::crdt_authority`]), and the relay
//! hub ([`agent_doc_document_realtime::crdt_relay`]) were built and tested as
//! standalone modules. This
//! module is the **live cutover**: it routes the real `finalize` commit point and
//! the real `.yrs` load/merge call-sites through the authority-gated barrier,
//! while keeping the headless / [`CrdtAuthority::GitAuthoritative`] path
//! byte-for-byte unchanged.
//!
//! ## Authority gate is load-bearing
//!
//! Every entry point here resolves the document's [`CrdtAuthority`] first (cheaply,
//! per-document, fail-safe to `GitAuthoritative`) via the durable reliable-sync
//! liveness projection:
//!
//! - [`CrdtAuthority::GitAuthoritative`] (**Detached** — no live editor): every
//!   entry point is a **no-op** that returns the trivially-ready / unchanged
//!   result. The CRDT is ephemeral, git is the source of truth, and none of the
//!   live-replica machinery runs. This is most dogfooding traffic and it is
//!   provably unchanged (see the tests at the bottom).
//! - [`CrdtAuthority::MultiReplica`] (**EditorAttached** — a live editor plugin):
//!   the commit barrier flushes the currently-live editor replicas to a consistent
//!   cut before the snapshot is committed, and the disk `.yrs` is treated as a
//!   write-through recovery projection only (in-memory wins).
//!
//! ## Per-document isolation (`#xdocsuper1/3`)
//!
//! The hub registry is keyed by the document hash
//! ([`agent_doc_fs::document_state_hash`]). Each document gets its own independent
//! [`RelayHub`]; a hub for one document can never observe or flush another
//! document's replicas. This is the same per-document isolation the hosting-epoch
//! backbone enforces, applied to the live relay layer.
//!
//! ## Scope of this cutover
//!
//! - **Wired:** the finalize commit barrier ([`commit_barrier_for_file`]), the
//!   disk-demotion reconcile at the live load seam
//!   ([`reconcile_disk_projection_for_file`]), supervisor-restart recovery of the
//!   canonical replica from the ledger projection ([`recover_hub_from_projection`]), and
//!   the per-document hub registry ([`with_hub`]).
//! - **Wired:** editor-replica lifecycle and delta transport through the
//!   supervisor IPC family (`replica_register`, `replica_update`, `replica_pull`,
//!   `replica_projection`, `replica_deregister`). Fan-out is target-owned: peer updates
//!   remain queued until the target editor applies them to its FFI replica/buffer
//!   and publishes its complete visible projection. The commit barrier refuses a
//!   MultiReplica closeout while any live target has unprojected delivery.

pub mod binary_write_attribution;
pub mod editor_attach_hold;
pub mod sidecar_persist;
mod unsaved_canonical;

pub use agent_doc_turn::commit_barrier::{CommitBarrierRefusal, CommitBarrierVerdict};
use agent_doc_turn::op_log::OpsLogEvent;
use parking_lot::Mutex;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use agent_doc_document_realtime::crdt_authority::CrdtAuthority;
use agent_doc_document_realtime::crdt_relay::{
    AutomaticHistoryCompaction, AwarenessState, DiskChangeOutcome, DocumentOpDeltaOutcome,
    DocumentOpOriginFence, PendingReplicaUpdate, RelayHub, ReplicaDeliverySnapshot,
    RetainedCanonicalProjection, RetiredHistoryEdit, automatic_history_compaction_limit,
    mint_client_id,
};
pub use agent_doc_document_realtime::crdt_relay::{TextSnapshot, TextSplice};
use agent_doc_document_realtime::watch_authority::{
    WatchAction, WatchDelivery, decide_watch_action,
};
use lazily::{DurableOutbox, ThreadSafeContext, ThreadSafeSourceMap};

/// Stable event kinds delivered to Lazily editor replicas.
/// Strings are a wire encoding only; producers select a closed enum variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrdtReplicaEventReason {
    Fanout,
    ResponseCellAdd,
    SalientResponseUpsert,
    CpWrite,
    Rebootstrap,
    CanonicalProjection,
    EditorReplicaReregister,
    /// `#jetbrainsreplicaloops`: the controller spent its replica-rebuild
    /// budget on one retained native save and the editor still refuses it, so
    /// its VISIBLE buffer, not its replica, is what diverges. The editor rolls
    /// that buffer forward in place onto the exact canonical named by the
    /// event's `content_hash`: the operator's text becomes canonical and the
    /// controller's retained transition re-applies the pending write on top.
    /// Sent only through [`signal_editor_visible_roll_forward`], which carries
    /// that hash fence.
    EditorVisibleRollForward,
}

/// The exact controller canonical an [`CrdtReplicaEventReason::EditorVisibleRollForward`]
/// event is fenced to. An editor whose canonical no longer has this hash
/// ignores the event: the state it described has already moved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReplicaEventExpectedContent<'a> {
    pub content_hash: &'a str,
    pub content_len: usize,
}

/// Decision at the controller cold-start boundary for an incoming editor
/// update. A retained editor can send an incremental frame before its
/// registration event is projected by the replacement controller. The wire
/// ingress is an RPC, but authority is the relay's reactive membership/full-state
/// projection. The new hub's disk seed and retained editor state are independent
/// CRDT lineages, so they must never be union-applied merely because both contain
/// the same visible document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColdStartReplicaUpdateDecision {
    Relay,
    ReprojectCanonical,
    /// `#editorauth3`: the relay holds nothing above the disk rung (no
    /// established controller projection, no live member, canonical equal to
    /// disk), so the unregistered editor's buffer is the top of the authority
    /// ladder. Never seed it from disk and project over it; ask it to
    /// re-register with its retained frontier so registration reseeds the
    /// relay from the editor.
    RequestEditorReseed,
}

/// Observable result of fencing a stable Compact Exchange snapshot into a fresh
/// CRDT lineage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactEpochOutcome {
    pub prior_lineage: String,
    pub lineage: String,
    pub state_bytes_before: usize,
    pub state_bytes_after: usize,
    pub rebootstrap_members: usize,
}

/// Observable result of requesting a Compact Exchange lineage fence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompactEpochRequestOutcome {
    /// Delivery was already stable, so the epoch was rebuilt synchronously.
    Fenced(CompactEpochOutcome),
    /// A newer canonical delivery is still in flight. The relay retained the
    /// request and will rebuild when the final visible projection arrives.
    Retained { lineage: String, state_bytes: usize },
}

/// `updates_fenced` is the member's lineage fence, not its projection-receipt
/// obligation: a registered member that adopted this relay's bootstrap edits in
/// this lineage, and its typing relays even while its receipt is outstanding
/// (`#editorauth3`). `editor_rung_reseedable` says the relay carries nothing
/// above disk, so an unregistered editor outranks it.
pub const fn decide_cold_start_replica_update(
    registered: bool,
    controller_projection_established: bool,
    updates_fenced: bool,
    editor_rung_reseedable: bool,
) -> ColdStartReplicaUpdateDecision {
    if registered && controller_projection_established && !updates_fenced {
        ColdStartReplicaUpdateDecision::Relay
    } else if !registered && editor_rung_reseedable {
        ColdStartReplicaUpdateDecision::RequestEditorReseed
    } else {
        ColdStartReplicaUpdateDecision::ReprojectCanonical
    }
}

/// `#editorauth3`: whether `hub` holds nothing above the disk rung of the
/// editor authority ladder, so a live editor's retained state outranks it.
///
/// A relay that already projected the controller canonical, or that has a live
/// member, carries editor or agent state and keeps authority. An unestablished
/// relay whose canonical differs from disk may carry an agent write that is not
/// on disk yet, so it also keeps authority. A relay already awaiting a retained
/// editor reseed is empty transport state and always yields.
fn relay_holds_only_disk_rung(hub: &RelayHub, file: &Path) -> bool {
    if hub.retained_replica_reseed_pending() {
        return true;
    }
    if hub.controller_projection_established() || hub.live_count() > 0 {
        return false;
    }
    std::fs::read_to_string(file).is_ok_and(|disk| disk == hub.canonical_text())
}

impl CrdtReplicaEventReason {
    pub const fn token(self) -> &'static str {
        match self {
            Self::Fanout => "fanout",
            Self::ResponseCellAdd => "response_cell_add",
            Self::SalientResponseUpsert => "salient_response_upsert",
            Self::CpWrite => "cp_write",
            Self::Rebootstrap => "rebootstrap",
            Self::CanonicalProjection => "canonical_projection",
            Self::EditorReplicaReregister => "editor_replica_reregister",
            Self::EditorVisibleRollForward => "editor_visible_roll_forward",
        }
    }
}

impl std::fmt::Display for CrdtReplicaEventReason {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.token())
    }
}

fn restore_durable_liveness(file: &Path, document_hash: &str) -> Result<()> {
    let Some(project_root) = agent_doc_fs::find_project_root(file) else {
        return Ok(());
    };
    let database_path = agent_doc_sqlite::state_store::state_db_path(&project_root);
    let restore_lock = durable_liveness_restore_lock(&database_path);
    let _restore_guard = restore_lock.lock();
    if DURABLE_LIVENESS_HYDRATED.lock().contains(&database_path) {
        refresh_durable_liveness(file)?;
        let batches = load_pending_liveness_outbox(&database_path, document_hash)?;
        let mut plane = agent_doc_reliable_sync_io::global_liveness_plane().lock();
        for batch in &batches {
            plane.restore_liveness(batch);
        }
        return Ok(());
    }
    let snapshot = agent_doc_sqlite::reliable_sync_inbox::load(&database_path)?;
    let mut batches = snapshot
        .liveness
        .iter()
        .map(|record| {
            serde_json::from_str::<Vec<agent_doc_reliable_sync_io::liveness::LivenessOp>>(
                &record.ops_json,
            )
            .with_context(|| {
                format!(
                    "decode durable reliable-sync liveness source={} epoch={}",
                    record.source_key, record.epoch
                )
            })
        })
        .collect::<Result<Vec<_>>>()?;
    batches.extend(load_pending_liveness_outbox(&database_path, document_hash)?);
    let mut plane = agent_doc_reliable_sync_io::global_liveness_plane().lock();
    for batch in &batches {
        plane.restore_liveness(batch);
    }
    for cursor in &snapshot.cursors {
        plane.restore_cursor(&cursor.document_hash, cursor.ack_through);
    }
    let rowid = snapshot.liveness.last().map_or(0, |record| record.rowid);
    DURABLE_LIVENESS_ROWIDS
        .lock()
        .entry(database_path.clone())
        .and_modify(|current| *current = (*current).max(rowid))
        .or_insert(rowid);
    DURABLE_LIVENESS_HYDRATED.lock().insert(database_path);
    Ok(())
}

fn load_pending_liveness_outbox(
    database_path: &Path,
    document_hash: &str,
) -> Result<Vec<Vec<agent_doc_reliable_sync_io::liveness::LivenessOp>>> {
    if !database_path.exists() {
        return Ok(Vec::new());
    }
    // lazily 0.61.1 `SqliteOutbox::open` sets the 30s busy timeout. Outbox
    // ops are single autocommit statements; a future read-then-write
    // transaction has to be BEGIN IMMEDIATE.
    let outbox = lazily::SqliteOutbox::open(database_path, document_hash)?;
    outbox
        .replay_from(0)
        .into_iter()
        .filter_map(|(epoch, message)| {
            agent_doc_reliable_sync_io::liveness::decode_liveness_frame(&message).map(|decoded| {
                decoded.with_context(|| {
                    format!(
                        "decode pending reliable-sync liveness document_hash={document_hash} epoch={epoch}"
                    )
                })
            })
        })
        .collect()
}

/// Per-process durable journal cursor for non-controller readers.
///
/// The controller receives liveness pushes directly. Supervisors and short-lived
/// CLIs share the same in-process projection but have no push subscription, so a
/// warm projection must advance from the journal before it selects an editor IPC
/// route. Tracking the last restored SQLite row keeps that refresh incremental.
static DURABLE_LIVENESS_ROWIDS: std::sync::LazyLock<Mutex<HashMap<std::path::PathBuf, i64>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

/// State stores whose complete durable liveness snapshot has been restored in
/// this process. A rowid alone cannot prove this: controller pushes may advance
/// the incremental cursor before a cold reader has restored inbox cursors and
/// the retained outbox suffix.
static DURABLE_LIVENESS_HYDRATED: std::sync::LazyLock<Mutex<HashSet<PathBuf>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashSet::new()));

/// Serialize the one full durable restore per state store. Unknown-document
/// probes arrive on independent controller request threads, so checking the
/// hydrated set without this per-store gate would let every concurrent miss
/// replay the complete journal before any one restore publishes completion.
static DURABLE_LIVENESS_RESTORE_LOCKS: std::sync::LazyLock<
    Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>,
> = std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

fn durable_liveness_restore_lock(database_path: &Path) -> Arc<Mutex<()>> {
    DURABLE_LIVENESS_RESTORE_LOCKS
        .lock()
        .entry(database_path.to_path_buf())
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

fn refresh_durable_liveness(file: &Path) -> Result<()> {
    let Some(project_root) = agent_doc_fs::find_project_root(file) else {
        return Ok(());
    };
    let database_path = agent_doc_sqlite::state_store::state_db_path(&project_root);
    let after_rowid = DURABLE_LIVENESS_ROWIDS
        .lock()
        .get(&database_path)
        .copied()
        .unwrap_or(0);
    let records =
        agent_doc_sqlite::reliable_sync_inbox::load_liveness_after(&database_path, after_rowid)?;
    if records.is_empty() {
        return Ok(());
    }
    let batches = records
        .iter()
        .map(|record| {
            serde_json::from_str::<Vec<agent_doc_reliable_sync_io::liveness::LivenessOp>>(
                &record.ops_json,
            )
            .with_context(|| {
                format!(
                    "decode durable reliable-sync liveness source={} epoch={}",
                    record.source_key, record.epoch
                )
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let mut plane = agent_doc_reliable_sync_io::global_liveness_plane().lock();
    for batch in &batches {
        plane.restore_liveness(batch);
    }
    drop(plane);
    let rowid = records.last().expect("non-empty records").rowid;
    DURABLE_LIVENESS_ROWIDS
        .lock()
        .entry(database_path)
        .and_modify(|current| *current = (*current).max(rowid))
        .or_insert(rowid);
    Ok(())
}

/// Editor liveness authority shared by relay, controller, closeout, repair, and
/// write convergence. Cold readers rebuild the receiver journal and retained
/// sender suffix. Lazily is the only authority model.
pub fn reliable_sync_editor_live_for_file(file: &Path) -> bool {
    let file_string = file.to_string_lossy();
    if let Some(live) = agent_doc_reliable_sync_io::plane_editor_live_for_path(&file_string) {
        return live;
    }
    // Status-only inspection must not initialize the reliable-sync inbox or
    // Lazily outbox schemas inside the shared state.db. The in-process plane is
    // still a valid positive observation; an unhydrated cold plane is simply
    // not evidence of a live editor.
    if agent_doc_sqlite::state_store::state_db_read_only_scope_active() {
        return false;
    }
    let document_hash = agent_doc_hash::document_id_for_path(file);
    if let Err(error) = restore_durable_liveness(file, &document_hash) {
        eprintln!(
            "[reliable-sync] durable authority hydration failed for {}: {error:#}",
            file.display()
        );
    }
    if let Some(live) = agent_doc_reliable_sync_io::plane_editor_live_for_path(&file_string) {
        return live;
    }
    false
}

/// Return every live editor registration for a document after hydrating the
/// durable Lazily liveness journal. Callers use the PID/editor-id pair as the
/// sole delivery target; no filesystem broadcast channel is implied.
pub fn reliable_sync_editor_registrations_for_file(
    file: &Path,
) -> Vec<agent_doc_reliable_sync_io::liveness::EditorRegistration> {
    let document_hash = agent_doc_hash::document_id_for_path(file);
    let _ = reliable_sync_editor_live_for_file(file);
    let registrations = agent_doc_reliable_sync_io::global_liveness_plane()
        .lock()
        .projection()
        .live_registrations(&document_hash);
    // A rejection fences one immutable endpoint generation, not a document or
    // editor process forever. Retire fences as soon as the reliable liveness
    // projection closes or supersedes that generation. Besides bounding the
    // process-local cache, this ensures a controller that observes a plugin
    // re-registration can admit it without retaining stale negative evidence.
    rejected_editor_endpoint_quarantines()
        .lock()
        .retain(|quarantined| {
            quarantined.document_hash != document_hash || registrations.contains(quarantined)
        });
    registrations
}

/// Number of relay memberships currently attached to `file` in this controller.
///
/// This is deliberately observational: inspection must not allocate a hub or
/// turn a detached document into CRDT authority merely by asking for health.
pub fn live_replica_count_for_file(file: &Path) -> usize {
    agent_doc_fs::document_state_hash(file)
        .ok()
        .and_then(|document_hash| hub_handle(&document_hash))
        .map_or(0, |handle| handle.lock().live_count())
}

/// Result of removing the exact editor endpoint that explicitly refused a
/// delivery from the document's CRDT delivery cut.
///
/// The reliable-sync registration remains live. This is deliberate: a rejected
/// endpoint is no longer eligible to satisfy the retained delivery, but its
/// editor may still hold unsaved operator text. Keeping editor ownership while
/// disconnecting only the matching relay member makes the next authority pass
/// request a replica rebuild instead of falling through to disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejectedEndpointQuarantine {
    Quarantined {
        replicas: usize,
    },
    AlreadyQuarantined,
    /// A newer/different registration now owns the route. The old rejection is
    /// stale evidence and must not disconnect that replacement.
    Superseded,
}

fn rejected_editor_endpoint_quarantines()
-> &'static Mutex<BTreeSet<agent_doc_reliable_sync_io::liveness::EditorRegistration>> {
    static QUARANTINES: OnceLock<
        Mutex<BTreeSet<agent_doc_reliable_sync_io::liveness::EditorRegistration>>,
    > = OnceLock::new();
    QUARANTINES.get_or_init(|| Mutex::new(BTreeSet::new()))
}

/// Whether this exact editor registration generation previously answered a
/// delivery with a terminal negative receipt.
///
/// The full registration value is the key, not merely the editor process. A
/// later re-registration therefore becomes eligible immediately, while a retry
/// of the retained intent cannot resend its payload to the rejecting endpoint.
pub fn rejected_editor_endpoint_is_quarantined(
    registration: &agent_doc_reliable_sync_io::liveness::EditorRegistration,
) -> bool {
    rejected_editor_endpoint_quarantines()
        .lock()
        .contains(registration)
}

/// Quarantine the exact generation-fenced editor endpoint that answered a
/// delivery with a terminal rejected receipt.
///
/// `registration` is the same immutable registration used for the failed send.
/// The current reliable-sync projection must still contain that exact value,
/// including its timestamp. This comparison is the generation fence that keeps
/// a late rejection from removing a replacement endpoint. Only CRDT members
/// whose identity resolves to the same `(editor_id, pid)` are disconnected;
/// other editor processes remain in the delivery cut.
pub fn quarantine_rejected_editor_endpoint(
    file: &Path,
    registration: &agent_doc_reliable_sync_io::liveness::EditorRegistration,
) -> Result<RejectedEndpointQuarantine> {
    let document_hash = agent_doc_fs::document_state_hash(file)?;
    let lock = replica_registration_lock(&document_hash)?;
    let _guard = lock.lock();

    let registration_is_current = reliable_sync_editor_registrations_for_file(file)
        .iter()
        .any(|current| current == registration);
    if !registration_is_current {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "rejected_editor_endpoint_quarantine_refused file={} editor_id={} editor_pid={} registration_timestamp_ms={} reason=superseded_registration action=fail_closed",
                file.display(),
                registration.editor_id,
                registration.pid,
                registration.timestamp_ms,
            ),
        );
        return Ok(RejectedEndpointQuarantine::Superseded);
    }

    let newly_quarantined = rejected_editor_endpoint_quarantines()
        .lock()
        .insert(registration.clone());

    let rejected_route = ReplicaSignalRoute {
        editor_id: registration.editor_id.clone(),
        editor_pid: registration.pid,
    };
    let replica_ids = replica_identity_registry()
        .lock()
        .get(&document_hash)
        .into_iter()
        .flat_map(|members| members.iter())
        .filter_map(|(client_id, identity)| {
            (editor_route_from_replica_identity(identity).as_ref() == Some(&rejected_route))
                .then_some(*client_id)
        })
        .collect::<Vec<_>>();

    let quarantined = if let Some(handle) = hub_handle(&document_hash) {
        let mut hub = handle.lock();
        let live_replica_ids = hub
            .delivery_snapshot()
            .into_iter()
            .filter_map(|entry| entry.live.then_some(entry.client_id))
            .collect::<HashSet<_>>();
        let quarantined = replica_ids
            .into_iter()
            .filter(|client_id| live_replica_ids.contains(client_id))
            .filter(|client_id| hub.disconnect(*client_id))
            .count();
        retained_canonical_projections()
            .retain(&document_hash, hub.retained_canonical_projection());
        quarantined
    } else {
        0
    };
    if !newly_quarantined {
        return Ok(RejectedEndpointQuarantine::AlreadyQuarantined);
    }
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "rejected_editor_endpoint_quarantined file={} editor_id={} editor_pid={} registration_timestamp_ms={} replicas={} reliable_editor_live=true action=disconnect_matching_delivery_members_preserve_editor_authority",
            file.display(),
            registration.editor_id,
            registration.pid,
            registration.timestamp_ms,
            quarantined,
        ),
    );
    Ok(RejectedEndpointQuarantine::Quarantined {
        replicas: quarantined,
    })
}

/// Resolve CRDT authority from the shared durable reliable-sync liveness plane.
pub fn crdt_authority_for_file(file: &Path) -> CrdtAuthority {
    let routed_model_is_allocated = embedded_relay_route_is_registered_for_file(file)
        && agent_doc_fs::document_state_hash(file)
            .ok()
            .is_some_and(|hash| hub_is_allocated(&hash));
    if routed_model_is_allocated || reliable_sync_editor_live_for_file(file) {
        CrdtAuthority::MultiReplica
    } else {
        CrdtAuthority::GitAuthoritative
    }
}

fn authority_for_file(file: &str) -> CrdtAuthority {
    crdt_authority_for_file(Path::new(file))
}

/// The canonical replica's reserved yrs client-id for every per-document hub. The
/// CP/controller-owned canonical replica is the hub authority; editor replicas
/// mint their own ids via [`mint_client_id`] and can never collide with this
/// reserved id (`RelayHub::register` rejects it).
const CANONICAL_CLIENT_ID: u64 = 1;
const DOCUMENT_MODEL_ENSURE_POLL_MS: u64 = 25;
/// Preserve the existing low-latency window for a replica that is actively
/// registering, then back off repeated observations of the same unavailable
/// state. A stale editor endpoint used to generate ~200 controller RPCs during
/// one five-second ensure window, starving unrelated admission and focus work.
const DOCUMENT_MODEL_ENSURE_POLL_WARMUP: usize = 4;
#[cfg(test)]
const DOCUMENT_MODEL_ENSURE_POLL_MAX_MS: u64 = 50;
#[cfg(not(test))]
const DOCUMENT_MODEL_ENSURE_POLL_MAX_MS: u64 = 250;
#[cfg(test)]
const DOCUMENT_MODEL_ENSURE_TIMEOUT_MS: u64 = 150;
#[cfg(not(test))]
const DOCUMENT_MODEL_ENSURE_TIMEOUT_MS: u64 = 5_000;
// `#missingreplicarecycle`: an editor that holds the document but registered no
// CRDT replica gets only this brief window to answer the observation request.
// Kept well under the 750ms
// controller read timeout so a stale/half-synced editor cannot wedge the
// single-threaded controller (a full-timeout wait per read starves every other
// reader). `EditorSyncPending` — a hub that already exists mid-flush — still uses
// the full [`DOCUMENT_MODEL_ENSURE_TIMEOUT_MS`].
#[cfg(test)]
const DOCUMENT_MODEL_ENSURE_MISSING_REPLICA_TIMEOUT_MS: u64 = 60;
#[cfg(not(test))]
const DOCUMENT_MODEL_ENSURE_MISSING_REPLICA_TIMEOUT_MS: u64 = 400;

fn document_model_ensure_poll_delay(completed_polls: usize) -> std::time::Duration {
    document_model_ensure_poll_delay_with_max(completed_polls, DOCUMENT_MODEL_ENSURE_POLL_MAX_MS)
}

fn document_model_ensure_poll_delay_with_max(
    completed_polls: usize,
    max_delay_ms: u64,
) -> std::time::Duration {
    let delay_ms = if completed_polls < DOCUMENT_MODEL_ENSURE_POLL_WARMUP {
        DOCUMENT_MODEL_ENSURE_POLL_MS
    } else {
        let backoff_shift = completed_polls
            .saturating_sub(DOCUMENT_MODEL_ENSURE_POLL_WARMUP - 1)
            .min(4) as u32;
        DOCUMENT_MODEL_ENSURE_POLL_MS
            .saturating_mul(1_u64 << backoff_shift)
            .min(max_delay_ms)
    };
    std::time::Duration::from_millis(delay_ms)
}

/// `#ensurereplicagensup` — whether THIS process serves the relay hub.
///
/// `hub_registry()` is process-local and populated only by the process running
/// the controller, so "the registry has no hub for this document" means two very
/// different things depending on who is asking:
///
/// - the hub owner: the editor is attached but its replica has not registered
///   yet — a real, transient condition worth waiting on and repairing.
/// - anyone else (supervisor, short-lived CLI): the hub simply lives in another
///   process. Waiting cannot help; no editor behaviour can ever populate this
///   registry.
///
/// Document-scoped checks like [`embedded_relay_is_available_for_file`] cannot
/// tell these apart — both see an empty map — which is why guarding on them
/// breaks the legitimate transient case. This is process-scoped and answers the
/// question actually being asked.
static PROCESS_SERVES_RELAY_HUB: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(cfg!(test));

/// Mark this process as the relay-hub owner. Called by the controller when it
/// begins serving; every other process leaves this false.
pub fn mark_process_as_relay_hub_owner() {
    PROCESS_SERVES_RELAY_HUB.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// Whether this process serves the relay hub. See [`PROCESS_SERVES_RELAY_HUB`].
pub fn process_serves_relay_hub() -> bool {
    PROCESS_SERVES_RELAY_HUB.load(std::sync::atomic::Ordering::SeqCst)
}

/// Per-document count of editor replica registrations observed in this process.
///
/// `#ensurewindowsize`: `ensure_document_model` gives a missing-replica editor
/// only [`DOCUMENT_MODEL_ENSURE_MISSING_REPLICA_TIMEOUT_MS`] to answer, on the
/// assumption that a non-answering editor is stale and must not wedge the
/// single-threaded controller. That assumption breaks for a large document: a
/// live editor answering with a multi-megabyte CRDT bootstrap cannot complete
/// inside that window, so it is judged stale while it is demonstrably alive.
/// A completed registration is positive liveness proof, so the ensure loop
/// watches this counter and extends to the full timeout once it moves.
///
/// LIMITATION — this counter is process-global, so it only closes the gap when
/// the registration and the ensure share a process (the embedded-relay path).
/// On the split CLI/controller path the register lands in the controller while
/// `ensure_document_model` runs in the CLI, so the CLI observes no bump and the
/// window is NOT extended (`window_extended=false` in
/// `document_model_ensure_failed`). Closing that case needs the liveness proof
/// carried across the IPC boundary — or the ensure performed controller-side,
/// where the registration already is. Tracked in `agent:backlog`; do not read a
/// `window_extended=false` line as "no editor answered".
fn replica_registration_counts() -> &'static Mutex<HashMap<String, u64>> {
    static COUNTS: OnceLock<Mutex<HashMap<String, u64>>> = OnceLock::new();
    COUNTS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn note_replica_registration(file: &Path) {
    let Ok(key) = agent_doc_fs::document_state_hash(file) else {
        return;
    };
    *replica_registration_counts().lock().entry(key).or_insert(0) += 1;
}

fn replica_registration_count(file: &Path) -> u64 {
    let Ok(key) = agent_doc_fs::document_state_hash(file) else {
        return 0;
    };
    replica_registration_counts()
        .lock()
        .get(&key)
        .copied()
        .unwrap_or(0)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LiveDocumentPathRekeyReport {
    pub hub_moved: bool,
    pub replica_identities_moved: usize,
    pub embedded_route_moved: bool,
}

fn transition_document_hash(path: &Path) -> Result<String> {
    if path.exists() {
        return agent_doc_fs::document_state_hash(path);
    }
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    Ok(agent_doc_fs::document_state_hash_from_str(
        &absolute.to_string_lossy(),
    ))
}

/// Move the controller's live CRDT identity to a new path without detaching its
/// existing replicas.
///
/// The controller installs an old-path alias immediately after this operation,
/// so an in-flight request carrying the old path resolves to the moved hub. A
/// destination hub may be discarded only when it has no members and its
/// canonical projection is already durable; two genuinely live heads fail
/// closed instead of being guessed together.
pub fn rekey_live_document_path(
    old_path: &Path,
    new_path: &Path,
) -> Result<LiveDocumentPathRekeyReport> {
    let old_hash = transition_document_hash(old_path)?;
    let new_hash = transition_document_hash(new_path)?;
    if old_hash == new_hash {
        return Ok(LiveDocumentPathRekeyReport::default());
    }

    let (first_hash, second_hash) = if old_hash < new_hash {
        (&old_hash, &new_hash)
    } else {
        (&new_hash, &old_hash)
    };
    let first_lock = replica_registration_lock(first_hash)?;
    let second_lock = replica_registration_lock(second_hash)?;
    let _first = first_lock.lock();
    let _second = second_lock.lock();

    let hub_moved = {
        let mut hubs = hub_registry().lock();
        let old_hub = hubs.get(&old_hash).cloned();
        let destination_hub = hubs.get(&new_hash).cloned();
        if let (Some(old_hub), Some(destination_hub)) = (old_hub.as_ref(), destination_hub.as_ref())
            && !Arc::ptr_eq(old_hub, destination_hub)
        {
            anyhow::ensure!(
                destination_hub.lock().is_safe_to_evict(),
                "cannot move live document relay: destination path already has a live CRDT head"
            );
            hubs.remove(&new_hash);
        }
        match hubs.remove(&old_hash) {
            Some(handle) => {
                hubs.insert(new_hash.clone(), handle);
                true
            }
            None => false,
        }
    };
    retained_canonical_projections().rekey(&old_hash, &new_hash);

    let replica_identities_moved = {
        let mut identities = replica_identity_registry().lock();
        let moved = identities.remove(&old_hash).unwrap_or_default();
        let count = moved.len();
        if !moved.is_empty() {
            identities.insert(new_hash.clone(), moved);
        }
        count
    };

    let embedded_route_moved = {
        let mut routes = embedded_relay_route_registry().lock();
        let moved = routes.remove(&old_hash);
        if moved {
            routes.insert(new_hash.clone());
        }
        moved
    };
    {
        let mut counts = replica_registration_counts().lock();
        if let Some(count) = counts.remove(&old_hash) {
            counts.insert(new_hash.clone(), count);
        }
    }
    Ok(LiveDocumentPathRekeyReport {
        hub_moved,
        replica_identities_moved,
        embedded_route_moved,
    })
}

/// Process-global per-document relay-hub registry, keyed by document hash.
///
/// Per-document isolation (`#xdocsuper1/3`): each document's replicas live in
/// their own hub; there is no shared canonical replica across documents.
///
/// # Why the hub is behind its own lock (`#relayhubperdoclock`)
///
/// The map used to hold `RelayHub` by value, so every caller took **this**
/// process-global lock and held it for the whole operation — a 3.3 MB replica
/// bootstrap, a commit barrier, materializing 128 KB of canonical text, hashing
/// it, and the `log_op` file write. Data was isolated per document; *concurrency*
/// was not isolated at all, so one busy document serialized every other document
/// in the project.
///
/// That is not a theoretical cost. Observed 2026-07-26: a second session looping
/// `crdt_replica_register` with 3.3 MB bootstraps on `tasks/software/lazily.md`
/// held this lock enough of the time that an unrelated document's
/// `crdt_current_text` lost every 5s authority-resolve — nine consecutive
/// closeout attempts failed with `timed out after 5.0s waiting for project
/// controller response`, while `admin inspect` (which never takes this lock)
/// answered instantly. A misbehaving session took the whole controller down for
/// everyone else.
///
/// Holding `Arc<Mutex<RelayHub>>` makes the isolation real: the global lock is
/// held only long enough to look up or insert a handle, and all hub work happens
/// under that document's own lock. Same idiom as
/// [`replica_registration_lock`] below, which already did it this way.
///
/// **Lock ordering: registry → hub, never the reverse.** Nothing may acquire the
/// registry lock while holding a hub lock. Callers should use [`hub_handle`] /
/// [`hub_handle_or_insert_with`], which release the registry lock before
/// returning, rather than locking a hub inline under the registry guard.
type HubHandle = Arc<Mutex<RelayHub>>;

/// Controller-local canonical targets keyed independently of disposable relay
/// membership. Recreating a hub consumes this Lazily projection instead of
/// promoting an editor whole buffer or consulting the legacy CRDT sidecar.
struct RetainedCanonicalProjections {
    ctx: ThreadSafeContext,
    values: ThreadSafeSourceMap<String, RetainedCanonicalProjection>,
}

impl RetainedCanonicalProjections {
    fn new() -> Self {
        let ctx = agent_doc_document_realtime::editor_process_scope()
            .ctx()
            .clone();
        let values = ThreadSafeSourceMap::new(&ctx);
        Self { ctx, values }
    }

    /// The current retained projection for `document_hash`.
    ///
    /// A live hub is no longer re-projected (full
    /// encode plus text copy) after every operation, so while one exists it is
    /// the projection's source and is read here, on demand. Callers never hold
    /// that hub's lock. Without a live hub the stored value is the one its
    /// eviction retained.
    fn observe(&self, document_hash: &str) -> Option<RetainedCanonicalProjection> {
        if let Some(handle) = hub_handle(document_hash) {
            let projection = handle.lock().retained_canonical_projection();
            self.retain(document_hash, projection.clone());
            return Some(projection);
        }
        self.stored(document_hash)
    }

    /// The value last retained, without consulting a live hub.
    fn stored(&self, document_hash: &str) -> Option<RetainedCanonicalProjection> {
        self.values.observe(&self.ctx, &document_hash.to_string())
    }

    fn retain(&self, document_hash: &str, projection: RetainedCanonicalProjection) {
        self.values
            .set(&self.ctx, document_hash.to_string(), projection);
    }

    fn rekey(&self, old_hash: &str, new_hash: &str) {
        if let Some(projection) = self.stored(old_hash) {
            self.retain(new_hash, projection);
            self.values.remove(&self.ctx, &old_hash.to_string());
        }
    }
}

fn retained_canonical_projections() -> &'static RetainedCanonicalProjections {
    static PROJECTIONS: OnceLock<RetainedCanonicalProjections> = OnceLock::new();
    PROJECTIONS.get_or_init(RetainedCanonicalProjections::new)
}

fn hub_registry() -> &'static Mutex<HashMap<String, HubHandle>> {
    static REGISTRY: OnceLock<Mutex<HashMap<String, HubHandle>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The hub handle for `document_hash`, if one is allocated. Releases the registry
/// lock before returning, so the caller's hub work never blocks another document.
fn hub_handle(document_hash: &str) -> Option<HubHandle> {
    hub_registry().lock().get(document_hash).cloned()
}

/// [`hub_handle`], allocating via `make` on first contact.
///
/// `make` runs under the registry lock, so it must stay cheap — allocating an
/// empty or already-constructed hub. Anything expensive (reading the document to
/// seed it, decoding a durable projection) belongs *outside*, with the result
/// handed in; see [`with_hub_seeded_from_file`].
fn hub_handle_or_insert_with(document_hash: &str, make: impl FnOnce() -> RelayHub) -> HubHandle {
    hub_registry()
        .lock()
        .entry(document_hash.to_string())
        .or_insert_with(|| Arc::new(Mutex::new(make())))
        .clone()
}

/// Canonical text for every path whose hub is already allocated, in one pass.
///
/// `#resumeownerfmread`: `agent-doc start`'s resume-claim check asks "does any
/// other document claim this conversation id?" by resolving each candidate
/// through the realtime authority — TWO controller round trips per attached
/// candidate (a revision probe, then the text). Measured 2026-08-09 after
/// 0.35.199 made attribution trustworthy, `resume_id_owner` was the single
/// largest resolve source at 213, with `start_resume_id_capture` second at 126.
///
/// A projection pass cannot help (`#projpassstart`: each candidate is read
/// exactly once per `start`), and a frontmatter-scoped read cannot either — the
/// cost is the round trip, not materialization, since `canonical_text` walks the
/// whole Yrs tree regardless of how few bytes the caller wants.
///
/// So the QUESTION moves to where the hubs already live. Running inside the
/// controller, this answers every candidate from the local registry with no IPC
/// at all — `#lazily-hot-path`: ask the actor once instead of polling it N
/// times. Paths whose hub is not allocated return `None`; they are detached, so
/// the caller reads their disk bytes, which is already the authority for them.
pub fn allocated_canonical_texts(
    paths: &[std::path::PathBuf],
) -> Vec<(std::path::PathBuf, Option<String>)> {
    paths
        .iter()
        .map(|path| {
            let text = agent_doc_fs::document_state_hash(path)
                .ok()
                .and_then(|hash| hub_handle(&hash))
                .map(|handle| handle.lock().canonical_text());
            (path.clone(), text)
        })
        .collect()
}

fn hub_is_allocated(document_hash: &str) -> bool {
    hub_registry().lock().contains_key(document_hash)
}

/// Document hashes whose controller-local canonical relay model is allocated.
///
/// Short-lived clients cannot inspect the controller process's hub registry
/// directly. The controller includes this projection in its liveness response
/// so a transient editor-endpoint gap cannot be mistaken for proof that the
/// document is detached and therefore safe to overwrite on disk.
pub fn allocated_routed_relay_document_hashes() -> Vec<String> {
    let routes = embedded_relay_route_registry().lock().clone();
    let hubs = hub_registry().lock();
    let mut hashes = routes
        .into_iter()
        .filter(|hash| hubs.contains_key(hash))
        .collect::<Vec<_>>();
    hashes.sort();
    hashes
}

/// Explicit in-process relay routes used when the controller and model share a
/// process but a replica has not allocated its hub yet (notably missing-replica
/// recovery simulations). This is process state, not a durable authority.
fn embedded_relay_route_registry() -> &'static Mutex<HashSet<String>> {
    static REGISTRY: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Process-global identity metadata for editor replicas, keyed by document hash.
///
/// [`RelayHub`] intentionally knows only opaque CRDT client ids. The IO boundary
/// retains the editor identity alongside those ids so a replacement editor can
/// retire memberships left behind by an editor process that crashed or restarted
/// without sending `deregister`. Unrecognized identities remain opaque and are
/// never reaped automatically.
fn replica_identity_registry() -> &'static Mutex<HashMap<String, HashMap<u64, String>>> {
    static REGISTRY: OnceLock<Mutex<HashMap<String, HashMap<u64, String>>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Serialize logical-generation replacement for one document. Identity
/// metadata is the generation fence read by update handlers, while the hub is
/// the membership/canonical store; without this small per-document critical
/// section two concurrent refresh registrations can both observe the old head
/// and install themselves as independent successors.
fn replica_registration_lock(document_hash: &str) -> Result<Arc<Mutex<()>>> {
    static LOCKS: OnceLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> = OnceLock::new();
    let mut locks = LOCKS.get_or_init(|| Mutex::new(HashMap::new())).lock();
    Ok(locks
        .entry(document_hash.to_string())
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone())
}

/// Extract the owning process id from identities minted by editor integrations.
/// Both integrations append document/refresh suffixes after their stable
/// `editor-pid-uuid` prefix, so only the decimal field immediately after the
/// integration name is significant here.
///
/// Also the fallback source of a registration's editor PID when the request
/// itself does not carry one (`#registeridentitypid`) — see
/// [`editor_process_id_from_identity`].
fn editor_process_id(identity: &str) -> Option<u32> {
    let rest = ["jetbrains-", "vscode-", "zed-"]
        .into_iter()
        .find_map(|prefix| identity.strip_prefix(prefix))?;
    let pid = rest.split('-').next()?;
    if pid.is_empty() || !pid.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    pid.parse().ok()
}

/// The editor PID an identity names, for callers that must resolve a
/// registration's owning editor without an explicit PID field
/// (`#registeridentitypid`).
///
/// A replica registration is refused as `detached_authority` when it carries no
/// LIVE editor PID, which is correct — a dead editor must never bootstrap
/// authority. But the PID was being read from one place only: an explicit
/// payload field. An editor integration that predates that field sends nothing,
/// so its registration is refused on every retry, forever, for every document —
/// even though the same request has always carried the PID inside its identity
/// (`jetbrains-<pid>-<uuid>:...`). Observed 2026-08-11: an IDE running since
/// before that field was added retried every 8 seconds across four projects
/// while every version check read current, because the plugin on DISK was
/// current and only the loaded generation was not.
///
/// This is not a weakening of the gate. The derived PID is checked for liveness
/// exactly like an explicit one, and a headless replica — whose identity has no
/// editor prefix — still resolves to `None` and stays fail-closed.
pub fn editor_process_id_from_identity(identity: &str) -> Option<u32> {
    editor_process_id(identity)
}

fn editor_route_from_replica_identity(identity: &str) -> Option<ReplicaSignalRoute> {
    let pid = u64::from(editor_process_id(identity)?);
    let editor_id = identity.split_once(':')?.0.trim();
    if editor_id.is_empty() {
        return None;
    }
    Some(ReplicaSignalRoute {
        editor_id: editor_id.to_string(),
        editor_pid: pid,
    })
}

fn live_replica_signal_routes(document_hash: &str) -> Vec<ReplicaSignalRoute> {
    let registry = replica_identity_registry().lock();
    registry
        .get(document_hash)
        .into_iter()
        .flat_map(|members| members.values())
        .filter_map(|identity| editor_route_from_replica_identity(identity))
        .filter(|route| {
            u32::try_from(route.editor_pid)
                .ok()
                .is_some_and(agent_doc_reliable_sync_io::process_pid_is_live)
        })
        .collect()
}

/// Merge durable CRDT-member routes with the current liveness registration.
///
/// A plugin hot upgrade can leave an old CRDT identity in the membership
/// registry after the same editor PID has registered its replacement IPC
/// endpoint. The liveness registration is the current process-scoped endpoint;
/// sending to both makes every signal hit the retired classloader first and can
/// keep stale-generation repair churn alive. A CRDT route still covers a PID
/// for which liveness has no registration, preserving rolling-upgrade recovery.
fn authoritative_replica_signal_routes(
    liveness_routes: impl IntoIterator<Item = ReplicaSignalRoute>,
    replica_routes: impl IntoIterator<Item = ReplicaSignalRoute>,
) -> HashSet<ReplicaSignalRoute> {
    let liveness_routes = liveness_routes.into_iter().collect::<HashSet<_>>();
    let authoritative_pids = liveness_routes
        .iter()
        .map(|route| route.editor_pid)
        .collect::<HashSet<_>>();
    let mut routes = liveness_routes;
    routes.extend(
        replica_routes
            .into_iter()
            .filter(|route| !authoritative_pids.contains(&route.editor_pid)),
    );
    routes
}

/// Stable logical identity shared by successive native-replica incarnations of
/// one editor document. JetBrains appends `:refresh-N` while swapping a fresh
/// native replica into the same visible editor; that suffix is a generation,
/// not an independent collaborative head.
fn logical_replica_identity(identity: &str) -> &str {
    let Some((base, suffix)) = identity.rsplit_once(":refresh-") else {
        return identity;
    };
    if !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit()) {
        base
    } else {
        identity
    }
}

fn superseded_logical_replica_ids(
    document_hash: &str,
    identity: &str,
    client_id: u64,
) -> Result<Vec<u64>> {
    let registry = replica_identity_registry().lock();
    let logical = logical_replica_identity(identity);
    Ok(registry
        .get(document_hash)
        .into_iter()
        .flat_map(|members| members.iter())
        .filter_map(|(registered_id, registered_identity)| {
            (*registered_id != client_id
                && logical_replica_identity(registered_identity) == logical)
                .then_some(*registered_id)
        })
        .collect())
}

/// Replica generations owned by the same editor process for this document.
///
/// A dynamic plugin load mints a new classloader UUID while retaining the IDE
/// PID. Logical `:refresh-N` matching cannot relate those identities, but they
/// are not independent collaborators: the newly registered endpoint is the
/// only classloader in that process that can still project the document. Keep
/// other PIDs intact for genuine cross-editor collaboration.
fn superseded_editor_process_replica_ids(
    document_hash: &str,
    identity: &str,
    client_id: u64,
) -> Result<Vec<u64>> {
    let Some(editor_pid) = editor_process_id(identity) else {
        return Ok(Vec::new());
    };
    let registry = replica_identity_registry().lock();
    Ok(registry
        .get(document_hash)
        .into_iter()
        .flat_map(|members| members.iter())
        .filter_map(|(registered_id, registered_identity)| {
            (*registered_id != client_id
                && editor_process_id(registered_identity) == Some(editor_pid))
            .then_some(*registered_id)
        })
        .collect())
}

/// Whether an editor identity agrees with the liveness plane's current endpoint
/// for its `(document, pid)`. `None` means the liveness registration has not
/// arrived yet, so the replica command remains the available process proof.
fn identity_matches_current_liveness_endpoint(
    identity: &str,
    registrations: &[agent_doc_reliable_sync_io::liveness::EditorRegistration],
) -> Option<bool> {
    let route = editor_route_from_replica_identity(identity)?;
    registrations
        .iter()
        .find(|registration| registration.pid == route.editor_pid)
        .map(|registration| registration.editor_id == route.editor_id)
}

/// A missing raw client id may auto-heal only when no newer generation of the
/// same logical editor is registered. Otherwise a late update from the retired
/// forwarder would resurrect it as a second head.
fn logical_replica_generation_is_current(
    document_hash: &str,
    identity: &str,
    client_id: u64,
) -> Result<bool> {
    let registry = replica_identity_registry().lock();
    let Some(members) = registry.get(document_hash) else {
        return Ok(true);
    };
    if members
        .get(&client_id)
        .is_some_and(|registered| registered == identity)
    {
        return Ok(true);
    }
    let logical = logical_replica_identity(identity);
    Ok(!members.iter().any(|(registered_id, registered_identity)| {
        *registered_id != client_id && logical_replica_identity(registered_identity) == logical
    }))
}

fn dead_editor_replica_ids(
    document_hash: &str,
    is_pid_live: impl Fn(u32) -> bool,
) -> Result<Vec<u64>> {
    let registry = replica_identity_registry().lock();
    Ok(registry
        .get(document_hash)
        .into_iter()
        .flat_map(|members| members.iter())
        .filter_map(|(client_id, identity)| {
            editor_process_id(identity)
                .filter(|pid| !is_pid_live(*pid))
                .map(|_| *client_id)
        })
        .collect())
}

fn record_replica_identity(
    document_hash: &str,
    client_id: u64,
    identity: &str,
    retired: &[u64],
) -> Result<()> {
    let mut registry = replica_identity_registry().lock();
    let members = registry.entry(document_hash.to_string()).or_default();
    for retired_id in retired {
        members.remove(retired_id);
    }
    members.insert(client_id, identity.to_string());
    Ok(())
}

fn forget_replica_identity(document_hash: &str, client_id: u64) -> Result<()> {
    let mut registry = replica_identity_registry().lock();
    if let Some(members) = registry.get_mut(document_hash) {
        members.remove(&client_id);
        if members.is_empty() {
            registry.remove(document_hash);
        }
    }
    Ok(())
}

fn replica_identity_registry_has_editor_pid(document_hash: &str, editor_pid: u32) -> bool {
    replica_identity_registry()
        .lock()
        .get(document_hash)
        .into_iter()
        .flat_map(|members| members.values())
        .any(|identity| editor_process_id(identity) == Some(editor_pid))
}

/// Run `f` against the per-document [`RelayHub`] for `file`, creating an empty hub
/// on first contact. This is the single entry point for the live relay layer:
/// register/deregister editor replicas, deliver deltas, and drive the commit
/// barrier all go through here so per-document isolation is structural.
///
/// Returns the closure's result. Does NOT consult authority — callers that must
/// gate on `EditorAttached` should resolve [`authority_for_file`] first (the
/// finalize/disk entry points below do).
pub fn with_hub<T>(file: &Path, f: impl FnOnce(&mut RelayHub) -> T) -> Result<T> {
    let hash = agent_doc_fs::document_state_hash(file)?;
    // The live hub is the hot-path authority. Retained recovery belongs only to
    // first contact after eviction/restart; decoding it before checking the
    // registry rebuilds and discards the entire CRDT on every pull/projection RPC.
    // A sufficiently accreted editor history can keep that redundant decode at
    // 100% CPU and starve controller requests even though the hub already exists.
    let handle = if let Some(handle) = hub_handle(&hash) {
        handle
    } else {
        let retained = retained_canonical_projections().observe(&hash);
        let retained_hub = retained
            .as_ref()
            .map(|projection| {
                RelayHub::from_retained_canonical_projection(CANONICAL_CLIENT_ID, projection)
            })
            .transpose()?;
        hub_handle_or_insert_with(&hash, || {
            retained_hub.unwrap_or_else(|| RelayHub::new(CANONICAL_CLIENT_ID))
        })
    };
    let mut hub = handle.lock();
    let result = f(&mut hub);
    after_hub_operation(&hash, file, &hub, true);
    Ok(result)
}

/// Read the lineage facts shared by the relay and queue command projections.
pub fn load_queue_lifecycle_lineage_facts(
    conn: &agent_doc_sqlite::state_store::Connection,
    document_hash: &str,
) -> Result<agent_doc_work_projection::active_lifecycle::LineageFactsIndex> {
    use agent_doc_work_projection::active_lifecycle::{
        QUEUE_LINEAGE_STATE_KIND, lineage_facts_from_payload,
    };
    let record = agent_doc_sqlite::state_store::load_queue_document_state_from_db(
        conn,
        document_hash,
        QUEUE_LINEAGE_STATE_KIND,
    )?;
    record
        .as_ref()
        .map(|record| lineage_facts_from_payload(&record.payload_json))
        .transpose()
        .map(Option::unwrap_or_default)
}

/// Re-derive the binary-owned queue-attempt markers from their durable ledger.
///
/// A controller replacement cannot inherit the predecessor's in-memory relay.
/// Its cold canonical therefore starts from disk, a retained editor replica, or
/// another recovery cut. Those are document projections, not authority for the
/// state of a durable queue attempt. Overlaying only the matching queue rows at
/// the hydration boundary prevents an older cut from regressing
/// `Claimed`/`Running`/`Reported` to a bare (or otherwise stale) prefix while
/// preserving every unrelated byte. Applying the overlay twice is a no-op.
fn durable_queue_attempt_projection(file: &Path, current: &str) -> Result<String> {
    let Some(project_root) = agent_doc_fs::find_project_root(file) else {
        return Ok(current.to_string());
    };
    let document_hash = agent_doc_hash::path_hash(file)
        .with_context(|| format!("canonicalize queue-attempt document: {}", file.display()))?;
    let conn = agent_doc_sqlite::state_store::open_state_db(&project_root)?;
    let claim_record = agent_doc_sqlite::state_store::load_queue_document_state_from_db(
        &conn,
        &document_hash,
        agent_doc_queue::queue_claim::QUEUE_CLAIMS_STATE_KIND,
    )?;
    let receipt_record = agent_doc_sqlite::state_store::load_queue_document_state_from_db(
        &conn,
        &document_hash,
        agent_doc_queue::claim_release_receipt::CLAIM_RELEASE_RECEIPTS_STATE_KIND,
    )?;
    let claim_ledger = claim_record
        .as_ref()
        .map(|record| {
            agent_doc_queue::queue_claim::QueueClaimLedger::from_state_payload(&record.payload_json)
        })
        .transpose();
    let receipt_ledger = receipt_record
        .as_ref()
        .map(|record| {
            serde_json::from_str::<
                    agent_doc_queue::claim_release_receipt::ClaimReleaseReceiptLedger,
                >(&record.payload_json)
                .context("parse durable queue report outbox")
        })
        .transpose();
    let state_degraded = claim_ledger.is_err() || receipt_ledger.is_err();
    let mut ledger = claim_ledger.unwrap_or_default().unwrap_or_default();
    let receipts = receipt_ledger.unwrap_or_default().unwrap_or_default();
    let components = agent_doc_element::element::parse(current)?;
    let selected = agent_doc_queue::queue_set::selected_component(current, &components)?;
    let only_queue = || {
        let mut queues = components
            .iter()
            .filter(|component| component.name == "queue");
        let first = queues.next()?;
        queues.next().is_none().then_some(first)
    };
    if !components.iter().any(|component| component.name == "queue") {
        return Ok(current.to_string());
    }
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    // Claim edit-following aligns each claim with its OWN queue
    // (`#claimfollowstruck`): aligning with whichever queue the scheduler
    // selects carried a claim off a struck `agent:run` row onto the
    // `agent:loop` row once the strike drained `agent:run`. Marker projection
    // below then reaches every queue that displays the identity.
    if let Some(view) = agent_doc_queue::queue_claim::ClaimQueueView::from_content(current) {
        ledger.follow_edits_in_view(now_secs, &view);
    } else if let Some(queue_component) = selected.or_else(only_queue) {
        let entries = agent_doc_queue::document_queue::parse(queue_component.content(current))?;
        let live_heads = entries
            .iter()
            .filter_map(|entry| match entry {
                agent_doc_queue::document_queue::QueueEntry::Prompt(prompt) => {
                    Some(prompt.text.clone())
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        ledger.follow_edits(now_secs, &live_heads);
    }
    let lineage = if ledger.claims.is_empty() && receipts.receipts.is_empty() {
        Default::default()
    } else {
        load_queue_lifecycle_lineage_facts(&conn, &document_hash).unwrap_or_else(|error| {
            eprintln!(
                "[queue] lineage unreadable for {} ({error:#}); ages fall back to attempt records",
                file.display()
            );
            Default::default()
        })
    };
    let lifecycle =
        agent_doc_work_projection::active_lifecycle::ActiveLifecycle::from_ledgers_with_liveness(
            &ledger,
            &receipts,
            &lineage,
            now_secs,
            |claim| agent_doc_turn_status_io::claim_owner_liveness(file, claim),
        );
    let cancellations = &ledger.cancellations;
    let blockers = agent_doc_queue::queue_blocked::queue_blockers(current);
    let review_blockers = agent_doc_queue::prompt_pressure::review_blocked_prompts(current);
    let completion_evidence = agent_doc_document::subagent_completion::completion_evidence(current)
        .into_iter()
        .filter(|evidence| {
            !cancellations
                .iter()
                .any(|cancelled| cancelled.cancels_completion_key(&evidence.key))
        })
        .map(|evidence| evidence.item)
        .collect::<Vec<_>>();
    // `#queuemirrormarkers`: claims are keyed by work identity, so every queue
    // that displays an identity receives its durable attempt state. Only the
    // scheduler-selected queue may reopen a struck row; a sibling's struck row
    // is its own terminal (or `agent:loop` pass-owned) evidence.
    let targets_for = |block: agent_doc_queue::queue_mirror_projection::QueueProjectionBlock<
        '_,
    >| {
        // `#orderedsteps`: a numbered step after an open earlier step rests `⛔`.
        let step_waits = agent_doc_queue::document_queue::ordered_step_waits(block.entries);
        // `#strikeisterminal`, per queue: a struck row whose identity is also live in this
        // queue is an earlier attempt's record, never the claim's row.
        block
            .entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| match entry {
                agent_doc_queue::document_queue::QueueEntry::Prompt(prompt)
                | agent_doc_queue::document_queue::QueueEntry::Completed(prompt) => {
                    let struck = matches!(
                        entry,
                        agent_doc_queue::document_queue::QueueEntry::Completed(_)
                    );
                    if struck && !block.scheduler_selected {
                        return None;
                    }
                    // `#waitingheadingpending`: the Waiting-on-you heading is
                    // a container that owns no attempt. A pending target for
                    // it painted `📥` on the heading at the 2026-11-14
                    // controller handoff; the projection also clears one.
                    if agent_doc_queue::waiting_packet::is_waiting_on_you_root_text(&prompt.text) {
                        return None;
                    }
                    let identity = agent_doc_queue::queue_claim::claim_identity_at(block.entries, index)
                        .unwrap_or_else(|| {
                            agent_doc_queue::queue_claim::claim_identity(&prompt.text)
                        });
                    let externally_blocked = review_blockers.holds_external_identity(&identity);
                    // `#blockerreportterminal`: an open review holds the row,
                    // so a requeued attempt waiting on a replacement owes
                    // nothing until the review is resolved; the row rests `⛔`.
                    let review_hold = review_blockers.holding_review_id(&prompt.text, &identity);
                    let attempt = lifecycle.attempts.get(&identity).filter(|attempt| {
                        !externally_blocked
                            && !(review_hold.is_some()
                                && attempt.marker
                                    == agent_doc_document::queue_projection::QueueLifecycleMarker::Pending)
                    });
                    // `#terminalitemstability`: runtime evidence never reopens
                    // a struck row. The operator removes the strike to reopen it.
                    if struck {
                        return None;
                    }
                    // `#stageagentharness`: whether a stage harness is
                    // available is a CLI fact (the headless launch's `PATH`),
                    // which this editor-side reconciler cannot observe. It
                    // keeps a painted `⛔ ⟦agent=<name> unavailable⟧` as it is;
                    // the CLI projection paints and clears the hold.
                    let parked_agent =
                        agent_doc_document::queue_projection::agent_unavailable_marker(&prompt.text);
                    let marker = if state_degraded {
                        agent_doc_document::queue_projection::QueueLifecycleMarker::Unknown
                    } else if externally_blocked {
                        agent_doc_document::queue_projection::QueueLifecycleMarker::Blocked
                    } else if let Some(attempt) = attempt {
                        attempt.marker
                    } else if completion_evidence.iter().any(|item| {
                        agent_doc_queue::queue_claim::completion_evidence_matches_row(
                            item,
                            &prompt.text,
                        )
                    }) {
                        agent_doc_document::queue_projection::QueueLifecycleMarker::Reconciling
                    } else if review_hold.is_some()
                        || blockers.blocks_row(&prompt.text)
                        || step_waits[index].is_some()
                        || parked_agent.is_some()
                    {
                        // `#queueblocked`: outranks a stale `⏭️`/`⏳`.
                        agent_doc_document::queue_projection::QueueLifecycleMarker::Blocked
                    } else if matches!(
                        agent_doc_document::queue_projection::lifecycle_marker(&prompt.text),
                        Some(
                            agent_doc_document::queue_projection::QueueLifecycleMarker::Skipped
                                | agent_doc_document::queue_projection::QueueLifecycleMarker::AwaitingOperator
                        )
                    ) {
                        agent_doc_document::queue_projection::lifecycle_marker(&prompt.text)
                            .expect("matched Some lifecycle marker")
                    } else if agent_doc_document::queue_projection::lifecycle_marker(&prompt.text)
                        == Some(agent_doc_document::queue_projection::QueueLifecycleMarker::Seen)
                    {
                        // `#promptseen`: keep `👀` until prepare emits the prompt.
                        agent_doc_document::queue_projection::QueueLifecycleMarker::Seen
                    } else {
                        agent_doc_document::queue_projection::QueueLifecycleMarker::Pending
                    };
                    let owner =
                        attempt.map(|attempt| agent_doc_document::queue_projection::QueueOwnerProjection {
                            owner: attempt.owner.clone(),
                            generation: attempt.generation,
                        });
                    Some(agent_doc_queue::document_queue::QueueRowProjection {
                        identity: None,
                        text: agent_doc_element_queue::render_queue_report_state_annotation(
                            &prompt.text,
                            attempt.and_then(|attempt| attempt.publication_state),
                        ),
                        blockers: if marker
                            == agent_doc_document::queue_projection::QueueLifecycleMarker::Blocked
                        {
                            let mut citations = agent_doc_queue::document_queue::with_step_wait_citation(
                                agent_doc_queue::prompt_pressure::blocked_row_citations(
                                    blockers.blockers_for_row(&prompt.text).unwrap_or_default(),
                                    review_hold,
                                ),
                                step_waits[index].as_ref(),
                            );
                            if let Some(agent) = parked_agent.as_deref() {
                                citations.push(
                                    agent_doc_document::queue_projection::agent_unavailable_citation(agent),
                                );
                            }
                            citations
                        } else {
                            Vec::new()
                        },
                        marker,
                        owner,
                    })
                }
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    // `#multieditlineage`: this reconciler only repaints decorations, so no
    // queue is required. A queue the lineage guard refuses stays as it is and
    // the others still converge.
    let across =
        agent_doc_queue::queue_mirror_projection::project_runtime_projections_across_queues(
            current,
            None,
            |_| false,
            targets_for,
        )?;
    for refused in &across.refused {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "queue_runtime_projection_queue_refused source=relay queue={:?} error={} (#multieditlineage)",
                refused.queue_id, refused.error
            ),
        );
    }
    let target = across.content.unwrap_or_else(|| current.to_string());
    if state_degraded {
        return Ok(target);
    }
    Ok(
        agent_doc_work_projection::reconcile_queue_lifecycle_summaries(&target, &lifecycle)?
            .unwrap_or(target),
    )
}

/// How many committed revisions of a document a fresh-controller reseed
/// searches for the reseeded text (`#controllerrecyclelost`). A retained editor
/// replica that lags HEAD lags it by the few responses committed while it could
/// not attach; anything older is not provably a committed ancestor here.
const RESEED_COMMITTED_HISTORY_LIMIT: usize = 16;

/// What a fresh-controller reseed's text is, judged against committed history
/// (`#controllerrecyclelost`).
#[derive(Debug, Clone, PartialEq, Eq)]
enum ReseedCommittedHistory {
    /// The reseeded text is the newest committed text, or the document has no
    /// committed history to compare against.
    Current,
    /// The reseeded text is exactly an OLDER committed revision of the document
    /// (`depth` commits behind the newest), and the newest committed text is
    /// `committed`. Every byte the reseed holds is in git history, so rolling
    /// the canonical forward to `committed` cannot lose anything.
    OlderCommittedRevision { committed: String, depth: usize },
    /// The reseeded text matches no recent committed revision: it may hold
    /// editor-only text (operator typing) and stays authoritative.
    Unproven,
}

/// Classify `reseeded` against `revisions` (newest first, at most
/// [`RESEED_COMMITTED_HISTORY_LIMIT`] committed contents of the document).
fn classify_reseed_committed_history<'a>(
    reseeded: &str,
    revisions: impl IntoIterator<Item = Option<&'a str>>,
) -> ReseedCommittedHistory {
    let mut revisions = revisions.into_iter();
    let Some(Some(newest)) = revisions.next() else {
        return ReseedCommittedHistory::Current;
    };
    if newest == reseeded {
        return ReseedCommittedHistory::Current;
    }
    for (offset, revision) in revisions.enumerate() {
        if revision == Some(reseeded) {
            return ReseedCommittedHistory::OlderCommittedRevision {
                committed: newest.to_string(),
                depth: offset + 1,
            };
        }
    }
    ReseedCommittedHistory::Unproven
}

/// `#controllerrecyclelost` (1): a fresh controller must not hydrate its
/// canonical from a projection OLDER than the committed document.
///
/// A replacement controller starts with no canonical of its own and adopts the
/// editor's retained native replica (`crdt_replica_register_retained_reseed
/// recovery=fresh_controller_retained_replica`). That replica is only as new as
/// the last canonical the editor accepted. On 2026-11-04 the JetBrains replica
/// of `src/haiven-dev/tasks/sdk/sdk-dev.md` refused every attach, so it stayed
/// at the 06:47 revision (509313 bytes) while the 06:52 response was committed
/// to HEAD; each of the ~170 controller recycles that morning re-adopted the old
/// revision as canonical, dropping a committed response block.
///
/// On the one pending→settled reseed edge, compare the adopted text with the
/// committed history. When it is exactly an older committed revision, it holds
/// nothing git does not, so roll the canonical forward to the newest committed
/// text through an ordinary canonical-origin write (the editor receives it as a
/// delta like any agent write). When it matches no committed revision it may
/// carry operator typing and stays authoritative. Git is read only on this
/// edge, which a document crosses once per controller lifetime.
fn reconcile_reseed_committed_history_on_hub(
    file: &Path,
    hub: &mut RelayHub,
) -> Result<(bool, usize)> {
    let current = hub.canonical_text();
    let mut revisions: Vec<Option<String>> = Vec::new();
    let walked = agent_doc_git_io::revision::walk_file_revisions(
        file,
        RESEED_COMMITTED_HISTORY_LIMIT + 1,
        |content| {
            let owned = content.map(str::to_string);
            // Stop as soon as the answer is decided: the newest revision equal
            // to the reseed is the common case and costs one `git show`.
            let decided = owned.as_deref() == Some(current.as_str());
            revisions.push(owned);
            !decided
        },
    );
    if let Err(error) = walked {
        let sidecar = preserve_unproven_reseed_sidecar(file, &current);
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "crdt_reseed_committed_history_unavailable file={} error={error:#} recovery_sidecar={sidecar} action=keep_reseeded_canonical (#controllerrecyclelost #emptycanonicaldeadlock)",
                file.display(),
            ),
        );
        return Ok((false, 0));
    }
    match classify_reseed_committed_history(&current, revisions.iter().map(Option::as_deref)) {
        ReseedCommittedHistory::Current => Ok((false, 0)),
        ReseedCommittedHistory::Unproven => {
            let sidecar = preserve_unproven_reseed_sidecar(file, &current);
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "crdt_reseed_committed_history_unproven file={} reseeded_hash={} reseeded_len={} revisions_compared={} recovery_sidecar={} action=keep_reseeded_canonical reason=reseed_matches_no_committed_revision (#controllerrecyclelost #emptycanonicaldeadlock)",
                    file.display(),
                    agent_doc_hash::short_content_hash(&current),
                    current.len(),
                    revisions.len(),
                    sidecar,
                ),
            );
            Ok((false, 0))
        }
        ReseedCommittedHistory::OlderCommittedRevision { committed, depth } => {
            // `walk_file_revisions` decodes lossily; a committed blob that is
            // not UTF-8 is never authority (GH #274), so never adopt it.
            let refusal = if committed.contains(char::REPLACEMENT_CHARACTER) {
                Some("committed_blob_not_utf8".to_string())
            } else if committed.is_empty() {
                // `#emptycanonicaldeadlock`: an empty committed blob holds no
                // text; rolling a reseed forward onto it would empty the
                // canonical under an attached editor.
                Some("committed_blob_empty".to_string())
            } else {
                agent_doc_element::element::component_parse_failure(&committed)
            };
            if let Some(reason) = refusal {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "crdt_reseed_committed_history_roll_forward_refused file={} depth={depth} reason={} action=keep_reseeded_canonical (#controllerrecyclelost)",
                        file.display(),
                        reason.split_whitespace().collect::<Vec<_>>().join("_"),
                    ),
                );
                return Ok((false, 0));
            }
            let packet = hub.apply_canonical_replace(&current, &committed)?;
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "crdt_reseed_committed_history_rolled_forward file={} depth={depth} before_hash={} before_len={} after_hash={} after_len={} targets={} recovery=newest_committed_text (#controllerrecyclelost)",
                    file.display(),
                    agent_doc_hash::short_content_hash(&current),
                    current.len(),
                    agent_doc_hash::short_content_hash(&committed),
                    committed.len(),
                    packet.targets.len(),
                ),
            );
            Ok((true, packet.targets.len()))
        }
    }
}

/// `#emptycanonicaldeadlock`: record that an update left a pending retained
/// reseed empty, so its fence stays up ([`RelayHub::retained_replica_reseed_empty`]).
/// The editor's buffer publication, never the empty text, completes it.
fn log_empty_retained_reseed_held(file: &Path, was_pending: bool, hub: &RelayHub) {
    if was_pending && hub.retained_replica_reseed_empty() {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "crdt_replica_reseed_empty_held file={} action=keep_fence reason=empty_reseed_is_not_authority recovery=editor_buffer_publishes (#emptycanonicaldeadlock)",
                file.display(),
            ),
        );
    }
}

/// `#emptycanonicaldeadlock`: keep a reseeded canonical that no committed
/// revision proves as a content-addressed recovery sidecar, and name it for the
/// ops log (`on_disk` when disk already holds it, `failed` when the write
/// failed, which is logged on its own).
///
/// The reseed is the editor's own retained replica, which can lag its
/// operator-visible buffer (fpe.md, 2026-11-04: 48 deferred-write replays
/// raced, so the replica missed edits the buffer and disk held). The editor may
/// then adopt its buffer over this canonical (`AdoptOperatorBuffer`), so
/// whatever only the replica held must stay recoverable first.
fn preserve_unproven_reseed_sidecar(file: &Path, current: &str) -> String {
    if current.is_empty() {
        return "empty".to_string();
    }
    if std::fs::read_to_string(file).ok().as_deref() == Some(current) {
        return "on_disk".to_string();
    }
    match agent_doc_fs::preserve_unproven_reseed(file, current) {
        Ok((path, wrote)) => format!(
            "{}{}",
            path.display(),
            if wrote { "" } else { "(existing)" }
        ),
        Err(error) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "crdt_reseed_recovery_sidecar_failed file={} reseeded_hash={} error={error:#} (#emptycanonicaldeadlock)",
                    file.display(),
                    agent_doc_hash::short_content_hash(current),
                ),
            );
            "failed".to_string()
        }
    }
}

/// Every repair a settled retained reseed needs before any consumer observes
/// the handoff as complete: first restore committed history the reseed
/// predates (`#controllerrecyclelost`), then durable queue-attempt state
/// (`#claimmarker #controllerhandoff`) over that result.
fn reconcile_settled_retained_reseed_on_hub(
    file: &Path,
    hub: &mut RelayHub,
) -> Result<(bool, usize)> {
    let (history_changed, history_targets) = reconcile_reseed_committed_history_on_hub(file, hub)?;
    let (queue_changed, queue_targets) = reconcile_durable_queue_attempts_on_hub(file, hub)?;
    Ok((
        history_changed || queue_changed,
        history_targets.max(queue_targets),
    ))
}

/// Apply [`durable_queue_attempt_projection`] to one materialized relay cut.
/// Returns `(changed, targets)` for the caller's wake/event boundary.
fn reconcile_durable_queue_attempts_on_hub(
    file: &Path,
    hub: &mut RelayHub,
) -> Result<(bool, usize)> {
    let current = hub.canonical_text();
    let target = match durable_queue_attempt_projection(file, &current) {
        Ok(target) => target,
        Err(error) => {
            // Queue lifecycle projection is a derived repair, never authority
            // to make an already malformed document unavailable. There is no
            // safe row boundary on which to write `❔`; keep the exact cut so
            // structural recovery can run, and expose the uncertainty in the
            // durable operator diagnostic instead of claiming synchronized
            // state.
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "crdt_handoff_queue_attempt_projection_degraded file={} reason={error:#} action=preserve_exact_cut (#claimmarker #controllerhandoff)",
                    file.display(),
                ),
            );
            return Ok((false, 0));
        }
    };
    if target == current {
        return Ok((false, 0));
    }
    let packet = apply_binary_authored_on_hub(
        hub,
        file,
        &current,
        &target,
        None,
        "crdt_handoff_queue_attempt_projection",
    )?;
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "crdt_handoff_queue_attempt_projection_reconciled file={} before_hash={} after_hash={} targets={} (#claimmarker #controllerhandoff)",
            file.display(),
            agent_doc_hash::short_content_hash(&current),
            agent_doc_hash::short_content_hash(&target),
            packet.targets.len(),
        ),
    );
    Ok((true, packet.targets.len()))
}

/// Run `f` against an already-allocated per-document hub. Unlike
/// [`with_hub_seeded_from_file`], this never creates a hub from disk: callers use
/// it when disk is a recovery projection and an absent hub means the live model is
/// not available.
/// The canonical text of `file`'s live hub, or `None` when this process hosts
/// no hub for it.
///
/// Observational only: it never allocates a hub, never seeds one from disk or
/// a retained projection, never drives a commit barrier, and never writes the
/// ops log. `#replicamergeduplicates`: the controller's admission check uses it
/// to ask whether an already-attached document's own authority still carries
/// agent-doc opt-in when its disk projection does not.
pub fn existing_hub_canonical_text_for_file(file: &Path) -> Option<String> {
    let hash = agent_doc_fs::document_state_hash(file).ok()?;
    let handle = hub_handle(&hash)?;
    let text = handle.lock().canonical_text();
    Some(text)
}

/// What this process's live hub for a document says about its canonical
/// text (`#incrementalreconcile`).
pub struct CanonicalChangeset {
    /// The canonical's current text, with its revision and memoized hash.
    pub snapshot: TextSnapshot,
    /// The canonical's changes from the revision asked about to `snapshot`,
    /// when its journal reaches back that far.
    pub splices: Option<Vec<TextSplice>>,
}

/// The canonical text of `file`'s live hub and its changes since text
/// revision `since` (`#incrementalreconcile`), or `None` when this process
/// hosts no hub for it. With no `since` (or one the journal no longer
/// holds), `splices` is `None` and the journal is anchored at the current
/// revision, so the next call from it answers.
///
/// Observational only, like [`existing_hub_canonical_text_for_file`]: it
/// never allocates or seeds a hub and never writes the ops log.
pub fn canonical_changeset_for_file(file: &Path, since: Option<u64>) -> Option<CanonicalChangeset> {
    let hash = agent_doc_fs::document_state_hash(file).ok()?;
    let handle = hub_handle(&hash)?;
    let hub = handle.lock();
    let snapshot = hub.canonical_text_snapshot();
    let splices = match since {
        Some(revision) => hub.canonical_text_changes_since(revision),
        None => None,
    };
    if splices.is_none() {
        hub.canonical_text_changes_since(snapshot.revision());
    }
    Some(CanonicalChangeset { snapshot, splices })
}

fn with_existing_hub<T>(file: &Path, f: impl FnOnce(&mut RelayHub) -> T) -> Result<Option<T>> {
    let hash = agent_doc_fs::document_state_hash(file)?;
    let Some(handle) = hub_handle(&hash) else {
        return Ok(None);
    };
    let mut hub = handle.lock();
    let result = f(&mut hub);
    after_hub_operation(&hash, file, &hub, true);
    Ok(Some(result))
}

/// Publish what observers derive from a hub after one operation on it.
///
/// This used to build the full retained projection
/// (a whole-state encode, a text copy, and a copy of the committed baseline)
/// after EVERY hub operation, read-only RPCs included, then hash and rewrite
/// the unsaved-canonical record and rescan the queue region from it. On a
/// 640k-character session document that was about 130 ms of encode per
/// operation inside the document lock, paid again by each pull, projection,
/// and update RPC that followed one keystroke. Now:
/// - the retained projection is read from the live hub on demand
///   ([`RetainedCanonicalProjections::observe`]) and stored when the hub is
///   evicted ([`evict_hub_if_safe`]), the only production path that drops one;
/// - the queue region is republished only when the canonical text revision
///   moved, from the hub's shared text snapshot;
/// - the unsaved-canonical record is decided only when its inputs changed, off
///   the document lock ([`unsaved_canonical::sync`]).
fn after_hub_operation(hash: &str, file: &Path, hub: &RelayHub, publish_queue: bool) {
    let snapshot = hub.canonical_text_snapshot();
    if publish_queue {
        publish_queue_region_for_revision(hash, file, &snapshot);
    }
    unsaved_canonical::sync(
        file,
        unsaved_canonical::UnsavedCanonicalInput {
            reseed_pending: hub.retained_replica_reseed_pending(),
            current: snapshot,
            committed: hub.last_committed_text(),
            fenced: hub.component_structure_fenced(),
        },
    );
}

/// Canonical text revision whose queue region was last published, per document.
fn published_queue_region_revisions() -> &'static Mutex<HashMap<String, u64>> {
    static PUBLISHED: OnceLock<Mutex<HashMap<String, u64>>> = OnceLock::new();
    PUBLISHED.get_or_init(|| Mutex::new(HashMap::new()))
}

fn publish_queue_region_for_revision(hash: &str, file: &Path, snapshot: &TextSnapshot) {
    let revision = snapshot.revision();
    {
        let mut published = published_queue_region_revisions().lock();
        if published.get(hash) == Some(&revision) {
            return;
        }
        published.insert(hash.to_string(), revision);
    }
    publish_queue_region(hash, file, snapshot.as_str());
}

/// Change key of one document's `agent:queue` region, published from every
/// relay-hub operation (`#queueschedule` realtime ingress).
///
/// The controller's queue scheduler subscribes to this Lazily Source with an
/// Effect, so an operator edit of the queue marker (`interval=`, `time=`,
/// `loop`) or a drained head reschedules immediately without anyone polling
/// the document. The value is a hash, not the text: equal regions compare in
/// O(1) and Lazily suppresses the downstream rerun, so typing outside the
/// queue never reaches the scheduler.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueRegionObservation {
    pub file: std::path::PathBuf,
    /// Hash of the text from the first runnable component marker to the end of
    /// the last one (a superset of every `agent:run`/`agent:queue` block).
    pub region_hash: u64,
    /// The region mentions a schedule attribute (`interval`, `time=`,
    /// `loop`). An over-approximation the scheduler uses to skip documents
    /// that cannot be scheduled.
    pub schedule_hint: bool,
}

struct QueueRegions {
    ctx: ThreadSafeContext,
    values: ThreadSafeSourceMap<String, Option<QueueRegionObservation>>,
}

fn queue_regions() -> &'static QueueRegions {
    static REGIONS: OnceLock<QueueRegions> = OnceLock::new();
    REGIONS.get_or_init(|| {
        // `#stategraphjoin`: a process fact, so it joins the shared editor
        // process scope (the same graph as editor open/attach state) instead of
        // minting an island.
        let ctx = agent_doc_document_realtime::editor_process_scope()
            .ctx()
            .clone();
        let values = ThreadSafeSourceMap::new(&ctx);
        QueueRegions { ctx, values }
    })
}

/// The process-wide queue-region Source and the context it lives in. The
/// scheduler attaches its Effect here; everything else only publishes.
pub fn queue_region_graph() -> (
    ThreadSafeContext,
    ThreadSafeSourceMap<String, Option<QueueRegionObservation>>,
) {
    let regions = queue_regions();
    (regions.ctx.clone(), regions.values.clone())
}

/// The queue-region change key of `text`, or `None` when it has no queue.
pub fn queue_region_observation(file: &Path, text: &str) -> Option<QueueRegionObservation> {
    use std::hash::{Hash, Hasher};
    let start = ["<!-- agent:run", "<!-- agent:queue"]
        .into_iter()
        .filter_map(|marker| text.find(marker))
        .min()?;
    let end = ["<!-- /agent:run", "<!-- /agent:queue"]
        .into_iter()
        .filter_map(|marker| text.rfind(marker))
        .max()
        .and_then(|close| text[close..].find("-->").map(|offset| close + offset + 3))
        .filter(|end| *end > start)
        .unwrap_or(text.len());
    let region = &text[start..end];
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    region.hash(&mut hasher);
    Some(QueueRegionObservation {
        file: file.to_path_buf(),
        region_hash: hasher.finish(),
        schedule_hint: region.contains("interval")
            || region.contains("time=")
            || region.contains("loop"),
    })
}

fn publish_queue_region(hash: &str, file: &Path, text: &str) {
    let regions = queue_regions();
    let key = hash.to_string();
    let observation = queue_region_observation(file, text);
    if observation.is_none() && !regions.values.contains_key(&regions.ctx, &key) {
        return;
    }
    regions.values.set(&regions.ctx, key, observation);
}

/// The hub facts a retained projection is built from, compared cheaply so an
/// eviction can tell whether a projection prepared outside the registry guard
/// is still the hub's.
#[derive(PartialEq, Eq)]
struct EvictionWitness {
    text_revision: u64,
    lineage: String,
    history_lineage: String,
    committed: Option<String>,
    flags: (bool, bool, bool, bool),
    members: usize,
}

impl EvictionWitness {
    fn of(hub: &RelayHub) -> Self {
        Self {
            text_revision: hub.canonical_text_revision(),
            lineage: hub.lineage().to_string(),
            history_lineage: hub.history_lineage().to_string(),
            committed: hub.last_committed_text().map(str::to_string),
            flags: (
                hub.compact_epoch_requested(),
                hub.automatic_history_compaction_requested(),
                hub.retained_replica_reseed_pending(),
                hub.component_structure_fenced(),
            ),
            members: hub.live_count(),
        }
    }
}

/// Drop an inactive hub only after its canonical text is known to be durable.
///
/// Callers hold the per-document replica-registration lock so a concurrent
/// registration cannot add a member between the predicate and removal.
fn evict_hub_if_safe(file: &Path, document_hash: &str, source: &str) -> bool {
    // The hub is the live projection's only copy, so
    // its eviction retains it first. The projection is built under the hub lock
    // alone; the registry guard below only re-checks that nothing moved.
    let Some(candidate) = hub_handle(document_hash) else {
        return false;
    };
    let prepared = {
        let hub = candidate.lock();
        hub.is_safe_to_evict().then(|| {
            (
                EvictionWitness::of(&hub),
                hub.retained_canonical_projection(),
            )
        })
    };
    let Some((witness, mut projection)) = prepared else {
        return false;
    };
    let evicted = {
        // Registry → hub ordering (`#relayhubperdoclock`). Taking the hub lock
        // under the registry guard is the one place that is allowed, because
        // `is_safe_to_evict` is a cheap predicate and the check must stay atomic
        // with the removal. A projection is rebuilt here only when the hub moved
        // since it was prepared.
        let mut registry = hub_registry().lock();
        let should_evict = registry.get(document_hash).is_some_and(|handle| {
            if !Arc::ptr_eq(handle, &candidate) {
                return false;
            }
            let hub = handle.lock();
            if !hub.is_safe_to_evict() {
                return false;
            }
            if EvictionWitness::of(&hub) != witness {
                projection = hub.retained_canonical_projection();
            }
            true
        });
        if should_evict {
            registry.remove(document_hash);
            retained_canonical_projections().retain(document_hash, projection);
        }
        should_evict
    };
    if evicted {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "crdt_relay_hub_evicted file={} doc_hash={} source={} reason=no_members_and_canonical_committed",
                file.display(),
                document_hash,
                source,
            ),
        );
    }
    evicted
}

/// `#drainingpredecessorrelay` (GH #261): project roots whose relay hubs this
/// process no longer hosts as authority.
///
/// A controller that self-handed off to a successor keeps its process-local
/// hubs while it drains, but the editor's replicas re-register with the
/// successor at promotion, so those hubs stop receiving deltas at the handoff.
/// Their `delivery_converged` witness still reads `true` (nothing is pending in
/// a hub nobody writes to), so answering a read from them returns the
/// pre-handoff document as if it were current. Retiring the root makes every
/// in-process read go where any other client's read goes: the promoted
/// controller.
fn retired_relay_authority_roots() -> &'static Mutex<Vec<PathBuf>> {
    static ROOTS: OnceLock<Mutex<Vec<PathBuf>>> = OnceLock::new();
    ROOTS.get_or_init(|| Mutex::new(Vec::new()))
}

/// Stop treating this process's relay hubs under `project_root` as document
/// authority (`#drainingpredecessorrelay`, GH #261). One-way: a predecessor
/// whose successor was promoted never becomes authoritative again.
pub fn retire_relay_authority_for_project(project_root: &Path) {
    let mut roots = retired_relay_authority_roots().lock();
    let mut push = |root: PathBuf| {
        if !roots.contains(&root) {
            roots.push(root);
        }
    };
    push(project_root.to_path_buf());
    if let Ok(canonical) = std::fs::canonicalize(project_root) {
        push(canonical);
    }
}

/// Whether `file` lives under a project root whose relay authority this process
/// retired (`#drainingpredecessorrelay`, GH #261).
pub fn relay_authority_retired_for_file(file: &Path) -> bool {
    let roots = retired_relay_authority_roots().lock();
    if roots.is_empty() {
        return false;
    }
    if roots.iter().any(|root| file.starts_with(root)) {
        return true;
    }
    std::fs::canonicalize(file)
        .is_ok_and(|canonical| roots.iter().any(|root| canonical.starts_with(root)))
}

/// Whether this process already owns an embedded Lazily relay for `file`.
///
/// This is the in-process authority seam used by controller-hosted operation and
/// simulation tests. It deliberately does not consult a filesystem marker: an
/// allocated relay is the fact, so no second hot-path source of truth can drift.
pub fn embedded_relay_is_available_for_file(file: &Path) -> bool {
    if relay_authority_retired_for_file(file) {
        return false;
    }
    let Ok(hash) = agent_doc_fs::document_state_hash(file) else {
        return false;
    };
    hub_is_allocated(&hash) || embedded_relay_route_registry().lock().contains(&hash)
}

/// Whether `file` is explicitly routed to the relay in this process.
pub fn embedded_relay_route_is_registered_for_file(file: &Path) -> bool {
    let Ok(hash) = agent_doc_fs::document_state_hash(file) else {
        return false;
    };
    embedded_relay_route_registry().lock().contains(&hash)
}

/// Route controller/model reads for `file` through this process without
/// manufacturing a relay hub. Used by deterministic missing-replica tests.
pub fn register_embedded_relay_route_for_file(file: &Path) -> Result<()> {
    let hash = agent_doc_fs::document_state_hash(file)?;
    embedded_relay_route_registry().lock().insert(hash);
    Ok(())
}

/// [`with_hub`] for live file-backed authority paths. A newly allocated hub must
/// start from the current document text, not an empty CRDT, or the first editor
/// delta can be applied at a clamped offset and later overwrite the buffer.
fn with_hub_seeded_from_file<T>(file: &Path, f: impl FnOnce(&mut RelayHub) -> T) -> Result<T> {
    let hash = agent_doc_fs::document_state_hash(file)?;
    if let Some(handle) = hub_handle(&hash) {
        let mut hub = handle.lock();
        let result = f(&mut hub);
        after_hub_operation(&hash, file, &hub, false);
        return Ok(result);
    }
    if let Some(projection) = retained_canonical_projections().observe(&hash) {
        let mut recovered =
            RelayHub::from_retained_canonical_projection(CANONICAL_CLIENT_ID, &projection)?;
        // An empty, fully committed hub is evicted while the editor is detached.
        // A direct disk-authority write can then commit a newer generation without
        // a live hub to advance this retained projection. Reattachment must compare
        // the retained generation with durable state before publishing either one;
        // otherwise the older projection can causally overwrite the newer commit.
        let on_disk = std::fs::read_to_string(file).map_err(|e| {
            anyhow::anyhow!(
                "failed to reconcile retained relay hub from {}: {e}",
                file.display()
            )
        })?;
        let (_, disk_fence) =
            DiskStructureFence::reconcile_against_baseline(&mut recovered, &on_disk)?;
        reconcile_durable_queue_attempts_on_hub(file, &mut recovered)?;
        if let Some(fence) = &disk_fence {
            fence.surface(file, "retained_projection_disk_reconcile");
        }
        let handle = hub_handle_or_insert_with(&hash, || recovered);
        let mut hub = handle.lock();
        let result = f(&mut hub);
        after_hub_operation(&hash, file, &hub, false);
        return Ok(result);
    }
    // Seeding reads the whole document, so it happens with no registry lock
    // held; `hub_handle_or_insert_with` only installs the finished hub, and a
    // racing allocator's hub wins (`or_insert_with` keeps the first).
    let disk_text = std::fs::read_to_string(file)
        .map_err(|e| anyhow::anyhow!("failed to seed relay hub from {}: {e}", file.display()))?;
    // `#unsavedcanonicalcarry`: a predecessor that moved the canonical past this
    // disk baseline recorded the cut. Carry it. Disk that has moved, and a
    // missing record, still seed from disk. A registration that already inserted
    // an empty retained-replica hub never reaches here.
    let mut seeded = match unsaved_canonical::cold_seed(file, &disk_text) {
        unsaved_canonical::ColdSeed::Carried {
            content,
            component_structure_fenced,
        } => {
            let mut hub = RelayHub::from_unsaved_text(CANONICAL_CLIENT_ID, &content, &disk_text);
            if component_structure_fenced {
                hub.fence_component_structure();
            }
            hub
        }
        unsaved_canonical::ColdSeed::Disk => {
            let mut hub = RelayHub::from_text(CANONICAL_CLIENT_ID, &disk_text);
            // `#componentownclose` gap 3: a cold controller with no editor handover
            // has no pre-update canonical, so judge the disk text against the last
            // valid revision (snapshot, then HEAD). Disk text whose markers no longer
            // pair is kept byte-for-byte (the editor bootstraps exactly what it
            // shows, and nothing is written to disk), but the hub is fenced: it is
            // not current text and does not pass the commit barrier, so the last
            // valid revision stays the committed one until the operator repairs it.
            let cold_fence = DiskStructureFence::judge_cold_seed(file, &disk_text);
            if let Some(fence) = &cold_fence {
                hub.fence_component_structure();
                fence.surface(file, "cold_disk_seed");
            }
            hub
        }
    };
    reconcile_durable_queue_attempts_on_hub(file, &mut seeded)?;
    let handle = hub_handle_or_insert_with(&hash, || seeded);
    let mut hub = handle.lock();
    let result = f(&mut hub);
    after_hub_operation(&hash, file, &hub, false);
    Ok(result)
}

/// ops.log event for disk text a controller refused to adopt because its
/// component markers no longer pair (`#componentownclose` gap 3).
pub const DISK_STRUCTURE_FENCED_EVENT: &str = "crdt_disk_seed_component_structure_fenced";

/// `#componentownclose` gap 3: disk text that a controller is about to adopt
/// without an editor update (a cold seed with no editor handover, or an
/// out-of-band disk rebuild) lost a component marker line that the last valid
/// revision had, and its markers no longer pair.
///
/// This is the disk-side twin of the live replica-structure guard: the same
/// parse check, the same lost-marker-line test (so text typed mid-way through
/// a code fence, which keeps every marker, is never fenced), and the same
/// fence. The disk text is kept byte-for-byte in the canonical, so the editor
/// is never reverted and disk is never rewritten, but the hub refuses it as
/// current text and at the commit barrier until the markers pair again.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DiskStructureFence {
    /// The disk text's component parse failure.
    reason: String,
    /// Which last valid revision the disk text was judged against.
    baseline: &'static str,
}

impl DiskStructureFence {
    /// Judge `disk` against a last valid revision `baseline_text`.
    fn against(
        reason: String,
        baseline_text: &str,
        baseline: &'static str,
        disk: &str,
    ) -> Option<Self> {
        (agent_doc_element::element::component_parse_failure(baseline_text).is_none()
            && update_removed_component_marker(baseline_text, disk))
        .then_some(Self { reason, baseline })
    }

    /// Cold seed with no editor handover: the hub has no pre-update canonical,
    /// so the last valid revision is the durable snapshot, else git HEAD.
    /// Runs only when the disk text fails to parse, so a healthy cold start
    /// pays one parse and no git/ledger read.
    fn judge_cold_seed(file: &Path, disk: &str) -> Option<Self> {
        let reason = agent_doc_element::element::component_parse_failure(disk)?;
        let baseline = last_valid_revision(file);
        let fence = baseline
            .as_ref()
            .and_then(|(text, source)| Self::against(reason.clone(), text, source, disk));
        if fence.is_none() {
            // The breakage is not new relative to any valid revision (or there
            // is none to judge against), so fencing would wedge a document the
            // operator never broke. Record why the disk text was adopted.
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "crdt_disk_seed_component_structure_unfenced file={} reason={} baseline={} #componentownclose",
                    file.display(),
                    reason.split_whitespace().collect::<Vec<_>>().join("_"),
                    baseline.map_or("none", |(_, source)| source),
                ),
            );
        }
        fence
    }

    /// Out-of-band disk rebuild of an existing canonical
    /// ([`RelayHub::reconcile_canonical_against_baseline`]): the pre-rebuild
    /// canonical is the last valid revision. Returns whether the canonical
    /// was rebuilt, and the fence when that rebuild adopted disk text that
    /// broke the markers (the hub is then fenced).
    fn reconcile_against_baseline(
        hub: &mut RelayHub,
        on_disk: &str,
    ) -> Result<(bool, Option<Self>)> {
        // Parse only on a rebuild: this runs at every no-editor commit barrier.
        let Some(before) = hub.reconcile_canonical_against_baseline_keeping_prior(on_disk)? else {
            return Ok((false, None));
        };
        let fence = agent_doc_element::element::component_parse_failure(on_disk)
            .and_then(|reason| Self::against(reason, &before, "pre_rebuild_canonical", on_disk));
        if fence.is_some() {
            hub.fence_component_structure();
        }
        Ok((true, fence))
    }

    fn surface(&self, file: &Path, source: &str) {
        surface_component_structure_refusal(
            file,
            DISK_STRUCTURE_FENCED_EVENT,
            source,
            &self.reason,
            &format!(
                "action=disk_text_kept canonical=not_adopted commit=refused baseline={}",
                self.baseline
            ),
        );
    }
}

/// The newest revision of `file` whose component markers pair: the durable
/// snapshot (merge baseline), else `HEAD:<file>`. Read failures count as
/// absent; this only chooses what to judge broken disk text against.
fn last_valid_revision(file: &Path) -> Option<(String, &'static str)> {
    let parses =
        |text: &String| agent_doc_element::element::component_parse_failure(text).is_none();
    agent_doc_snapshot_io::load_document_baseline(file)
        .ok()
        .flatten()
        .filter(parses)
        .map(|text| (text, "snapshot"))
        .or_else(|| {
            agent_doc_git_io::status::is_in_git_repo(file)
                .then(|| agent_doc_git_io::revision::show_head(file).ok().flatten())
                .flatten()
                .filter(parses)
                .map(|text| (text, "head"))
        })
}

/// Allocate the embedded Lazily relay from the current document projection.
///
/// Production callers normally allocate through replica registration. Tests and
/// in-process simulations may use this explicit seam instead of creating a
/// filesystem flag that can outlive or disagree with the relay itself.
pub fn seed_embedded_relay_for_file(file: &Path) -> Result<()> {
    register_embedded_relay_route_for_file(file)?;
    with_hub_seeded_from_file(file, |_| ())
}

/// Whether a relay hub has been allocated for `doc_hash` (test-only assertion
/// helper, e.g. proving the Detached path allocates no hub).
pub fn hub_is_allocated_for_test(doc_hash: &str) -> bool {
    hub_is_allocated(doc_hash)
}

/// Optional semantic facts derived from the live per-node projection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CurrentDocumentSemantics {
    /// Unresolved prompt lines across the whole live document.
    pub unresolved_prompts: usize,
    /// Unresolved prompt lines in the first queue occurrence.
    pub queue_unresolved_prompts: usize,
}
/// `#missingreplicanoise`: which missing-replica miss this is.
///
/// `transient_probe` is the benign, dominant case: a process asked for a hub it
/// has not attached yet and no recovery was even requested. Measured 2026-09-20
/// on agent-loop, 988 of these landed across 7 documents in a single day and
/// every sampled one resolved on the next attempt.
///
/// `recovery_exhausted` is the needle: projection recovery ran and the replica
/// is still absent. Both used to print the same bytes, which is why the needle
/// stayed buried.
pub fn missing_replica_disposition(recovery_attempted: bool) -> &'static str {
    if recovery_attempted {
        "recovery_exhausted"
    } else {
        "transient_probe"
    }
}

/// Live document text resolved from the CRDT relay authority.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CurrentText {
    /// No live editor owns the document; callers may use git/disk authority.
    Detached,
    /// A live editor owns the document, but no relay replica has registered.
    EditorAttachedMissingReplica,
    /// The relay has live replicas, but could not reach a consistent canonical
    /// cut. Callers must retry instead of reading disk as a substitute.
    EditorSyncPending,
    /// The relay canonical text after flushing hub-side live replicas.
    Current {
        text: String,
        live_editors: usize,
        delivery_converged: bool,
        /// Monotonic cursor for the member/liveness/pending-delivery inputs
        /// represented by `delivery_converged`.
        delivery_version: u64,
        /// Opt-in memoized semantics from the live per-node projection. `None`
        /// preserves the default-off/fallback behavior.
        semantics: Option<CurrentDocumentSemantics>,
        /// `#clobberfollowups` (3): live members whose updates are quarantined
        /// while they still owe the canonical projection
        /// (`RelayHub::quarantined_live_replicas`). Nonzero means a live editor
        /// holds text this canonical lacks: the cut is diverged.
        quarantined_replicas: usize,
    },
}

/// Compact live-document revision resolved from the CRDT relay authority.
///
/// The idle supervisor compares this value before asking the relay to
/// materialize the canonical markdown. It therefore keeps full-text queue
/// parsing lazy while still observing editor attachment, replica liveness, and
/// convergence changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CurrentRevision {
    /// No live editor owns the document; callers may observe disk metadata.
    Detached,
    /// A live editor owns the document, but no relay replica has registered.
    EditorAttachedMissingReplica,
    /// The compact authoritative canonical frontier and related readiness state.
    Current {
        /// Identity of the canonical CRDT lineage. A full-text replacement can
        /// restart the state vector at the same bytes as the prior lineage, so
        /// the vector alone is not a safe memoization key.
        #[serde(default)]
        lineage: String,
        state_vector: Vec<u8>,
        /// The canonical's text revision
        /// ([`RelayHub::canonical_text_revision`]). The state vector alone does
        /// not identify the text: a tombstone delivered behind a later op from
        /// the same peer changes the document without moving any per-peer
        /// maximum. Zero from a controller that predates the field, which then
        /// keys on the state vector as before.
        #[serde(default)]
        text_revision: u64,
        live_editors: usize,
        delivery_converged: bool,
    },
}

/// Return a compact revision for the current live CRDT authority without
/// materializing canonical text or driving a commit barrier.
pub fn current_revision_for_file_with_authority(
    file: &Path,
    authority: CrdtAuthority,
) -> Result<CurrentRevision> {
    if !authority.editor_attached() {
        return Ok(CurrentRevision::Detached);
    }

    let hash = agent_doc_fs::document_state_hash(file)?;
    let Some(handle) = hub_handle(&hash) else {
        return Ok(CurrentRevision::EditorAttachedMissingReplica);
    };
    let hub = handle.lock();
    if hub.retained_replica_reseed_pending() {
        return Ok(CurrentRevision::EditorAttachedMissingReplica);
    }

    Ok(CurrentRevision::Current {
        lineage: hub.lineage().to_string(),
        state_vector: hub.canonical_state_vector(),
        text_revision: hub.canonical_text_revision(),
        live_editors: hub.live_count(),
        delivery_converged: hub.delivery_converged(),
    })
}

/// [`current_revision_for_file_with_authority`] resolving authority itself.
///
/// The revision counterpart to [`current_text_for_file_nonblocking`], for status
/// and observation callers that need `live_editors` / `delivery_converged` and
/// nothing else. Reaching for the text entry point and discarding the body with
/// `..` is the recurring shape behind the idle-watch read storm
/// (`#idlewatchtransitionrevision`): it materializes the whole document,
/// SHA-256s it, and writes an `ops.log` line to answer a question the compact
/// revision already carries.
pub fn current_revision_for_file(file: &Path) -> Result<CurrentRevision> {
    let authority = authority_for_file(&file.display().to_string());
    current_revision_for_file_with_authority(file, authority)
}

/// Return the current operator-visible document text from the live CRDT relay.
///
/// This is the replacement read authority for the old live-buffer sidecar hot
/// path: when an editor is attached, disk is only a recovery projection and the
/// caller must either use the relay canonical text or retry when the relay has
/// not registered/converged yet.
pub fn current_text_for_file(file: &Path) -> Result<CurrentText> {
    let authority = authority_for_file(&file.display().to_string());
    current_text_for_file_with_authority(file, authority)
}

/// [`current_text_for_file`] without flushing live editor ops into the canonical
/// replica.
pub fn current_text_for_file_nonblocking(file: &Path) -> Result<CurrentText> {
    let authority = authority_for_file(&file.display().to_string());
    current_text_for_file_with_authority_nonblocking(file, authority)
}

/// [`current_text_for_file`] with an explicitly-resolved authority for tests and
/// callers that already hold the authority decision.
pub fn current_text_for_file_with_authority(
    file: &Path,
    authority: CrdtAuthority,
) -> Result<CurrentText> {
    current_text_for_file_with_authority_inner(file, authority, false, true, true)
}

/// How a [`current_text_snapshot_for_file_with_authority`] read treats the
/// relay, mirroring the [`CurrentText`] entry points.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CurrentTextRead {
    /// [`current_text_for_file_with_authority`]: drive the commit barrier.
    FlushBarrier,
    /// [`current_text_for_file_with_authority_nonblocking`]: no flush.
    NonBlocking,
    /// [`peek_current_text_for_file_with_authority_nonblocking`]: no flush,
    /// recovery, or diagnostics.
    Peek,
}

/// [`CurrentText`] whose body is the relay's shared per-revision
/// materialization instead of an owned copy.
///
/// The controller serves every reader of a document from one canonical hub.
/// Reading through this keeps one buffer and one content hash per canonical
/// revision however many readers (queue claims, closeouts, steering checks,
/// idle watches) ask for it.
#[derive(Debug, Clone)]
pub enum CurrentTextSnapshot {
    Detached,
    EditorAttachedMissingReplica,
    EditorSyncPending,
    Current {
        text: TextSnapshot,
        live_editors: usize,
        delivery_converged: bool,
        delivery_version: u64,
        semantics: Option<CurrentDocumentSemantics>,
        quarantined_replicas: usize,
    },
}

impl CurrentTextSnapshot {
    /// The owned [`CurrentText`] for callers that need a `String`. This copies
    /// the shared text once; it never re-materializes it.
    pub fn into_current_text(self) -> CurrentText {
        match self {
            Self::Detached => CurrentText::Detached,
            Self::EditorAttachedMissingReplica => CurrentText::EditorAttachedMissingReplica,
            Self::EditorSyncPending => CurrentText::EditorSyncPending,
            Self::Current {
                text,
                live_editors,
                delivery_converged,
                delivery_version,
                semantics,
                quarantined_replicas,
            } => CurrentText::Current {
                text: text.as_str().to_owned(),
                live_editors,
                delivery_converged,
                delivery_version,
                semantics,
                quarantined_replicas,
            },
        }
    }
}

/// [`current_text_for_file_with_authority`] and its siblings, answering with
/// the shared per-revision snapshot.
pub fn current_text_snapshot_for_file_with_authority(
    file: &Path,
    authority: CrdtAuthority,
    read: CurrentTextRead,
) -> Result<CurrentTextSnapshot> {
    let (flush_barrier, publish_diagnostic) = match read {
        CurrentTextRead::FlushBarrier => (true, true),
        CurrentTextRead::NonBlocking => (false, true),
        CurrentTextRead::Peek => (false, false),
    };
    current_text_snapshot_for_file_inner(
        file,
        authority,
        false,
        flush_barrier,
        publish_diagnostic,
        || {},
    )
}

/// [`current_text_for_file_with_authority`] without flushing live editor ops.
///
/// This is for latency-sensitive observation paths that need a cheap CP state
/// proof. If a hub exists but is not already a consistent cut, it reports
/// [`CurrentText::EditorSyncPending`] instead of driving the commit barrier.
pub fn current_text_for_file_with_authority_nonblocking(
    file: &Path,
    authority: CrdtAuthority,
) -> Result<CurrentText> {
    current_text_for_file_with_authority_inner(file, authority, false, false, true)
}

/// Effect-free sibling of [`current_text_for_file_with_authority_nonblocking`]
/// for transaction fences. It reads the already-hosted relay cut without
/// recovery, flushes, or durable diagnostics.
pub fn peek_current_text_for_file_with_authority_nonblocking(
    file: &Path,
    authority: CrdtAuthority,
) -> Result<CurrentText> {
    current_text_for_file_with_authority_inner(file, authority, false, false, false)
}

/// Resolve current text after a Lazily-current observation request has had a
/// bounded chance to restore the live relay model.
///
/// While an editor owns the document, durable `.yrs` state is never promoted
/// into a missing live hub: it can predate unsaved operator edits. The editor
/// must observe its exact current value or this remains unavailable. Durable
/// projection recovery is reserved for detached authority.
pub fn current_text_for_file_with_authority_recovering_projection(
    file: &Path,
    authority: CrdtAuthority,
) -> Result<CurrentText> {
    current_text_for_file_with_authority_inner(file, authority, false, true, true)
}

fn current_text_for_file_with_authority_inner(
    file: &Path,
    authority: CrdtAuthority,
    recover_missing_from_projection: bool,
    flush_barrier: bool,
    publish_diagnostic: bool,
) -> Result<CurrentText> {
    current_text_for_file_with_authority_inner_before_log(
        file,
        authority,
        recover_missing_from_projection,
        flush_barrier,
        publish_diagnostic,
        || {},
    )
}

fn current_text_for_file_with_authority_inner_before_log(
    file: &Path,
    authority: CrdtAuthority,
    recover_missing_from_projection: bool,
    flush_barrier: bool,
    publish_diagnostic: bool,
    before_log: impl FnMut(),
) -> Result<CurrentText> {
    current_text_snapshot_for_file_inner(
        file,
        authority,
        recover_missing_from_projection,
        flush_barrier,
        publish_diagnostic,
        before_log,
    )
    .map(CurrentTextSnapshot::into_current_text)
}

fn current_text_snapshot_for_file_inner(
    file: &Path,
    authority: CrdtAuthority,
    recover_missing_from_projection: bool,
    flush_barrier: bool,
    publish_diagnostic: bool,
    mut before_log: impl FnMut(),
) -> Result<CurrentTextSnapshot> {
    if !authority.editor_attached() {
        return Ok(CurrentTextSnapshot::Detached);
    }

    let hash = agent_doc_fs::document_state_hash(file)?;
    // `#drainingpredecessorrelay` (GH #261): a hub this process stopped hosting
    // at a promoted handoff froze at that instant yet still witnesses
    // `delivery_converged=true`. It is not a replica of the current document, so
    // report the replica as missing here instead of serving its text.
    if relay_authority_retired_for_file(file) {
        if publish_diagnostic {
            before_log();
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "{} file={} authority=multi_replica reason=relay_authority_retired disposition=successor_promoted doc_hash={} process_pid={}",
                    OpsLogEvent::CrdtCurrentTextUnavailable,
                    file.display(),
                    hash,
                    std::process::id(),
                ),
            );
        }
        return Ok(CurrentTextSnapshot::EditorAttachedMissingReplica);
    }
    let mut handle = hub_handle(&hash);
    if handle.is_none() && recover_missing_from_projection {
        recover_missing_hub_from_retained_projection(file, &hash)?;
        handle = hub_handle(&hash);
    }
    // `#relayhubperdoclock`: everything below — the commit barrier, materializing
    // canonical text, hashing it, the `log_op` write — runs under THIS document's
    // lock, never the registry's. Holding the process-global registry lock across
    // this block is what let one busy document time out every other document's
    // 5s authority resolve.
    let Some(handle) = handle else {
        // `#missingreplicanoise`: this line is overwhelmingly benign. Measured
        // 2026-09-20 on agent-loop: 988 emissions across 7 documents in one day,
        // in hours with no install at all, and every sampled one was immediately
        // followed by a successful `crdt_commit_barrier ready=true` and a
        // full-length `crdt_current_text`. It is a probe miss against a hub this
        // process has not attached yet, not the terminal strand.
        //
        // It was nevertheless logged identically to the terminal case, so the
        // real needle — a replica that stays missing after recovery ran — was
        // buried under three orders of magnitude of churn. That cost real
        // diagnostic time more than once. `disposition` is the discriminator:
        // grep `disposition=recovery_exhausted` for the case worth chasing, and
        // `recovery_attempted` says whether the miss was even given a chance to
        // resolve.
        if publish_diagnostic {
            let disposition = missing_replica_disposition(recover_missing_from_projection);
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "{} file={} authority=multi_replica reason=missing_replica disposition={} recovery_attempted={} doc_hash={} process_pid={}",
                    OpsLogEvent::CrdtCurrentTextUnavailable,
                    file.display(),
                    disposition,
                    recover_missing_from_projection,
                    hash,
                    std::process::id(),
                ),
            );
        }
        return Ok(CurrentTextSnapshot::EditorAttachedMissingReplica);
    };
    let mut hub_guard = handle.lock();
    let hub = &mut *hub_guard;

    let ready = if flush_barrier {
        hub.commit_barrier_under_authority(authority)?
    } else {
        hub.commit_barrier_ready()?
    };
    // `#lazily-hot-path` Theme A — carry the convergence *version* alongside the
    // boolean. `delivery_converged=false` repeated across a wedge cannot distinguish
    // "deliveries are churning and never settling" from "nothing has moved at all";
    // a frozen `delivery_version` says the latter outright, which is the difference
    // between suspecting the editor and suspecting the relay.
    let delivery = hub.delivery_convergence_witness();
    let delivery_converged = delivery.converged;
    if !ready {
        let live_editors = hub.live_count();
        // `log_op` resolves turn attribution from the durable state ledger.
        // Never carry the per-document relay mutex across that state boundary:
        // a concurrent controller transition may own the ledger while it waits
        // to publish an editor/relay observation for this same document. That
        // inverse order used to strand every later controller request behind
        // `crdt_current_text` during finalize.
        drop(hub_guard);
        if publish_diagnostic {
            before_log();
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "{} file={} authority=multi_replica reason=sync_pending live_editors={} delivery_converged={} delivery_version={}",
                    OpsLogEvent::CrdtCurrentTextUnavailable,
                    file.display(),
                    live_editors,
                    delivery_converged,
                    delivery.version,
                ),
            );
        }
        return Ok(CurrentTextSnapshot::EditorSyncPending);
    }

    // A reference to the canonical's per-revision
    // materialization, not a copy. Readers queued on this document's lock
    // behind the first one find the same buffer and hash.
    let text = hub.canonical_text_snapshot();
    let live_editors = hub.live_count();
    let quarantined_replicas = hub.quarantined_live_replicas().len();
    let semantics =
        hub.unresolved_prompt_counts()
            .map(
                |(unresolved_prompts, queue_unresolved_prompts)| CurrentDocumentSemantics {
                    unresolved_prompts,
                    queue_unresolved_prompts,
                },
            );
    // Logging crosses into the durable turn-attribution ledger. Release the
    // document-local relay authority first so state-ledger and relay operations
    // have one lock order under concurrent editor callbacks and closeout reads.
    drop(hub_guard);
    if publish_diagnostic {
        before_log();
        // `process_pid` mirrors the `crdt_current_text_unavailable` sibling above.
        // Without it this line says a full-document read happened but not *who*
        // asked: the relay-side log carries no `source=` (only the controller RPC
        // handler adds one), so an in-process caller is anonymous. Chasing a 10s
        // read triple on 2026-07-26 cost two wrong hypotheses for exactly this
        // reason — the pid alone separates controller from supervisor from the
        // editor's cdylib and would have answered it immediately.
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "crdt_current_text file={} authority=multi_replica len={} hash={} live_editors={} delivery_converged={} delivery_version={} quarantined_replicas={} process_pid={}",
                file.display(),
                text.len(),
                text.content_hash(),
                live_editors,
                delivery_converged,
                delivery.version,
                quarantined_replicas,
                std::process::id(),
            ),
        );
    }
    Ok(CurrentTextSnapshot::Current {
        text,
        live_editors,
        delivery_converged,
        delivery_version: delivery.version,
        semantics,
        quarantined_replicas,
    })
}

fn recover_missing_hub_from_retained_projection(file: &Path, hash: &str) -> Result<bool> {
    let Some(projection) = retained_canonical_projections().observe(hash) else {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "crdt_current_text_projection_unavailable file={} authority=multi_replica doc_hash={} recovery=await_controller_canonical_projection",
                file.display(),
                hash,
            ),
        );
        return Ok(false);
    };
    let hub = RelayHub::from_retained_canonical_projection(CANONICAL_CLIENT_ID, &projection)?;
    hub_handle_or_insert_with(hash, || hub);
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "crdt_current_text_projection_restored file={} authority=multi_replica doc_hash={} recovery=retained_lazily_projection",
            file.display(),
            hash,
        ),
    );
    Ok(true)
}

/// Ensure the live document model is usable before a hot-path read gives up on
/// editor authority.
///
/// This is intentionally narrower than the commit barrier: it does not treat
/// markdown or filesystem sidecars as authoritative. When the editor owns the
/// document but Lazily current is missing or not converged, it observes the
/// retained projection and live relay until either reactive source reaches a
/// usable fixed point. No editor request or registration command is emitted.
pub fn ensure_document_model(file: &Path, source: &str) -> Result<CurrentText> {
    let authority = authority_for_file(&file.display().to_string());
    let first = current_text_for_file_with_authority(file, authority)?;
    ensure_document_model_with_current_text_recovery_observer(
        file,
        source,
        first,
        || current_text_for_file_with_authority(file, authority),
        || current_text_for_file_with_authority_recovering_projection(file, authority),
    )
}

/// Ensure the live document model using a caller-supplied current-text observer.
///
/// This keeps the single bounded observe/retry transition in the relay crate while
/// allowing controller clients to request an editor observation outside the
/// controller RPC handler and then poll CP-owned relay state through the
/// controller. The observer must read relay state only; it must not treat disk or
/// filesystem sidecars as fallback authority while an editor is attached.
pub fn ensure_document_model_with_current_text_observer(
    file: &Path,
    source: &str,
    first: CurrentText,
    observe_current_text: impl FnMut() -> Result<CurrentText>,
) -> Result<CurrentText> {
    ensure_document_model_with_current_text_observer_inner(
        file,
        source,
        first,
        observe_current_text,
        None,
    )
}

/// [`ensure_document_model_with_current_text_observer`] plus a final recovery
/// observer that may use the durable CRDT projection after publish/retry timed
/// out.
pub fn ensure_document_model_with_current_text_recovery_observer(
    file: &Path,
    source: &str,
    first: CurrentText,
    observe_current_text: impl FnMut() -> Result<CurrentText>,
    mut observe_recovery_current_text: impl FnMut() -> Result<CurrentText>,
) -> Result<CurrentText> {
    ensure_document_model_with_current_text_observer_inner(
        file,
        source,
        first,
        observe_current_text,
        Some(&mut observe_recovery_current_text),
    )
}

fn ensure_document_model_with_current_text_observer_inner(
    file: &Path,
    source: &str,
    first: CurrentText,
    mut observe_current_text: impl FnMut() -> Result<CurrentText>,
    mut observe_recovery_current_text: Option<&mut dyn FnMut() -> Result<CurrentText>>,
) -> Result<CurrentText> {
    if matches!(first, CurrentText::Detached | CurrentText::Current { .. }) {
        return Ok(first);
    }

    let first_label = current_text_label(&first);
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "{} file={} source={} initial_state={}",
            OpsLogEvent::DocumentModelEnsureStart,
            file.display(),
            source,
            first_label,
        ),
    );
    if let Some(observer) = observe_recovery_current_text.as_mut() {
        match observer() {
            Ok(current @ (CurrentText::Detached | CurrentText::Current { .. })) => {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "document_model_ensure_ready file={} source={} initial_state={} final_state={} recovery=retained_lazily_projection",
                        file.display(),
                        source,
                        first_label,
                        current_text_label(&current),
                    ),
                );
                return Ok(current);
            }
            Ok(CurrentText::EditorAttachedMissingReplica | CurrentText::EditorSyncPending) => {}
            Err(error) => {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "document_model_ensure_projection_observer_deferred file={} source={} initial_state={} reason={error:#}",
                        file.display(),
                        source,
                        first_label,
                    ),
                );
            }
        }
    }
    let ensure_timeout_ms = if matches!(first, CurrentText::EditorAttachedMissingReplica) {
        DOCUMENT_MODEL_ENSURE_MISSING_REPLICA_TIMEOUT_MS
    } else {
        DOCUMENT_MODEL_ENSURE_TIMEOUT_MS
    };

    // Bound how long we wait for the observed projection to advance. A persistent missing
    // replica must fail closed: neither disk nor a durable restart projection can
    // prove the current unsaved editor cut. `EditorSyncPending` keeps the full
    // window because a hub already exists with un-flushed ops worth waiting for.
    let started_at = std::time::Instant::now();
    let mut deadline = started_at + std::time::Duration::from_millis(ensure_timeout_ms);
    // `#ensurewindowsize`: a registration completing during this window is proof
    // the editor is alive and answering, which is exactly what the short
    // missing-replica timeout was guessing about. A large document's bootstrap
    // (observed at 1.3MB on a real session) cannot register inside 400ms, so
    // without this the live editor is judged stale on every single attempt and
    // queue maintenance can never persist. Extend once, to the full timeout; an
    // editor that never registers still fails closed on the short window, so the
    // single-threaded controller keeps its anti-starvation guarantee.
    let registrations_at_start = replica_registration_count(file);
    let mut extended_for_registration = false;
    let mut last_label = first_label;
    let mut last_observer_error: Option<String> = None;
    let mut completed_polls = 0usize;
    loop {
        if !extended_for_registration
            && ensure_timeout_ms < DOCUMENT_MODEL_ENSURE_TIMEOUT_MS
            && replica_registration_count(file) > registrations_at_start
        {
            extended_for_registration = true;
            deadline =
                started_at + std::time::Duration::from_millis(DOCUMENT_MODEL_ENSURE_TIMEOUT_MS);
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "document_model_ensure_window_extended file={} source={} initial_state={} reason=replica_registered_during_window from_ms={} to_ms={}",
                    file.display(),
                    source,
                    first_label,
                    ensure_timeout_ms,
                    DOCUMENT_MODEL_ENSURE_TIMEOUT_MS,
                ),
            );
        }
        if std::time::Instant::now() >= deadline {
            if let Some(observer) = observe_recovery_current_text.as_mut() {
                match observer() {
                    Ok(current @ (CurrentText::Detached | CurrentText::Current { .. })) => {
                        agent_doc_ops_log_io::log_op(
                            file,
                            &format!(
                                "document_model_ensure_ready file={} source={} initial_state={} final_state={} recovery=live_editor_republished_after_timeout",
                                file.display(),
                                source,
                                first_label,
                                current_text_label(&current),
                            ),
                        );
                        return Ok(current);
                    }
                    Ok(
                        current @ (CurrentText::EditorAttachedMissingReplica
                        | CurrentText::EditorSyncPending),
                    ) => {
                        last_label = current_text_label(&current);
                        agent_doc_ops_log_io::log_op(
                            file,
                            &format!(
                                "document_model_ensure_republish_observer_not_ready file={} source={} initial_state={} final_state={} recovery=retry_without_disk_write",
                                file.display(),
                                source,
                                first_label,
                                last_label,
                            ),
                        );
                    }
                    Err(err) => {
                        let detail = format!("{err:#}")
                            .replace('\n', " | ")
                            .chars()
                            .take(240)
                            .collect::<String>();
                        agent_doc_ops_log_io::log_op(
                            file,
                            &format!(
                                "document_model_ensure_republish_observer_error file={} source={} initial_state={} last_state={} error={} recovery=retry_without_disk_write",
                                file.display(),
                                source,
                                first_label,
                                last_label,
                                detail,
                            ),
                        );
                        last_observer_error = Some(detail);
                    }
                }
            }
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    // `#ensurewindowsize`: log the deadline actually granted, not
                    // the long-form constant. This previously always printed 5000
                    // while a missing-replica ensure really got 400ms, which sent
                    // diagnosis after a phantom 5s stall for a long time.
                    "{} file={} source={} initial_state={} final_state={} timeout_ms={} window_extended={} last_observer_error={} recovery=retry_without_disk_write",
                    OpsLogEvent::DocumentModelEnsureFailed,
                    file.display(),
                    source,
                    first_label,
                    last_label,
                    if extended_for_registration {
                        DOCUMENT_MODEL_ENSURE_TIMEOUT_MS
                    } else {
                        ensure_timeout_ms
                    },
                    extended_for_registration,
                    last_observer_error.as_deref().unwrap_or("none"),
                ),
            );
            anyhow::bail!(
                "document model startup/reconciliation failed for {}: editor authority stayed in {last_label} after a bounded Lazily-current observation request; disk remained non-authoritative and was not read as a fallback; last_observer_error={}; recovery=retry_without_disk_write; binary-owned replica re-registration and retained-intent replay continue asynchronously; operator_action=none",
                file.display(),
                last_observer_error.as_deref().unwrap_or("none")
            );
        }
        std::thread::sleep(document_model_ensure_poll_delay(completed_polls));
        completed_polls = completed_polls.saturating_add(1);
        let current = match observe_current_text() {
            Ok(current) => current,
            Err(err) => {
                let detail = format!("{err:#}")
                    .replace('\n', " | ")
                    .chars()
                    .take(240)
                    .collect::<String>();
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "document_model_ensure_observer_error file={} source={} initial_state={} last_state={} error={} recovery=retry_until_deadline",
                        file.display(),
                        source,
                        first_label,
                        last_label,
                        detail,
                    ),
                );
                last_observer_error = Some(detail);
                continue;
            }
        };
        match current {
            CurrentText::Detached | CurrentText::Current { .. } => {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "document_model_ensure_ready file={} source={} initial_state={} final_state={}",
                        file.display(),
                        source,
                        first_label,
                        current_text_label(&current),
                    ),
                );
                return Ok(current);
            }
            CurrentText::EditorAttachedMissingReplica | CurrentText::EditorSyncPending => {
                last_label = current_text_label(&current);
            }
        }
    }
}

fn current_text_label(current: &CurrentText) -> &'static str {
    match current {
        CurrentText::Detached => "detached",
        CurrentText::EditorAttachedMissingReplica => "editor_attached_model_missing",
        CurrentText::EditorSyncPending => "editor_sync_pending",
        CurrentText::Current { .. } => "current",
    }
}

/// The outcome of a live editor-replica IPC delta relayed through the
/// per-document hub (`#crdtauth5`).
#[derive(Debug, Clone)]
pub struct FanOut {
    /// The minted yrs client-id of the origin editor replica.
    pub origin: u64,
    /// The incremental update fanned out (only the new op(s)).
    pub update: Vec<u8>,
    /// The currently-live OTHER replicas that received `update`.
    pub targets: Vec<u64>,
    /// The canonical converged text length (chars) after integrating — for
    /// diagnostics / ops.log only.
    pub canonical_len: usize,
}

/// Result of a CP-authored CRDT write into the controller-owned canonical
/// replica. Disk materialization may use this result as proof that the document
/// file is a projection of the relay, not a separate editor-authoritative path.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CpRelayWrite {
    pub applied: bool,
    pub content_len: usize,
    pub content_hash: String,
    pub update_bytes: usize,
    pub targets: usize,
    pub live_editors: usize,
    pub delivery_converged: bool,
}

struct StrikePublishedTarget {
    file: std::path::PathBuf,
    source: String,
    content: String,
}

thread_local! {
    static STRIKE_PUBLISHED_TARGET: std::cell::RefCell<Option<StrikePublishedTarget>> =
        const { std::cell::RefCell::new(None) };
}

/// Drop any published-strike body left on this thread.
///
/// A strike clears this before it writes, then takes the body after the write
/// returns. `CpRelayWrite` stays hash-only because it is an RPC result
/// (`#stricksnapshotdivergence`).
pub fn clear_strike_published_target() {
    STRIKE_PUBLISHED_TARGET.with(|slot| *slot.borrow_mut() = None);
}

/// Remember the canonical text a strike write actually accepted.
///
/// Equal to the requested target, or any source other than a free-text strike,
/// stores nothing: the caller already has the requested bytes, and this slot
/// must not retain an unrelated document.
pub fn note_strike_published_target(
    file: &std::path::Path,
    source: &str,
    requested: &str,
    published: &str,
) {
    if published == requested
        || !matches!(source, "answered_free_text_projection" | "free_text_strike")
    {
        return;
    }
    STRIKE_PUBLISHED_TARGET.with(|slot| {
        *slot.borrow_mut() = Some(StrikePublishedTarget {
            file: file.to_path_buf(),
            source: source.to_string(),
            content: published.to_string(),
        });
    });
}

/// Take the published body noted for this file and strike source, if one was.
pub fn take_strike_published_target(file: &std::path::Path, source: &str) -> Option<String> {
    STRIKE_PUBLISHED_TARGET.with(|slot| {
        let matches = slot
            .borrow()
            .as_ref()
            .is_some_and(|noted| noted.file == file && noted.source == source);
        if matches {
            slot.borrow_mut().take().map(|noted| noted.content)
        } else {
            None
        }
    })
}

/// Result of one body-aware assistant response cell added to the canonical
/// realtime document. `content` is the exact post-operation canonical projection
/// used by snapshot/commit materialization; it is not a second write request.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResponseCellRelayWrite {
    pub applied: bool,
    pub cell_id: String,
    pub content: String,
    pub content_hash: String,
    pub update_bytes: usize,
    pub targets: usize,
    pub live_editors: usize,
    pub delivery_converged: bool,
}

/// Pending updates plus delivery state for one editor replica.
#[derive(Debug, Clone)]
pub struct ReplicaPull {
    pub client_id: u64,
    pub updates: Vec<PendingReplicaUpdate>,
    pub delivery: ReplicaDeliverySnapshot,
    /// The hub's current history lineage at this pull (`#deliverylineagestamp`).
    /// Each update also carries the lineage it was encoded in.
    pub history_lineage: String,
}

/// Registration payload returned to an editor replica.
///
/// `incremental` means `bootstrap` is a CRDT delta relative to the state vector
/// supplied by the editor. Otherwise it is the complete canonical encoded state.
/// The canonical frontier accompanies both forms so a resumed editor can publish
/// any local suffix the controller did not yet observe.
#[derive(Debug, Clone)]
pub struct ReplicaRegistration {
    pub client_id: u64,
    pub bootstrap: Vec<u8>,
    pub canonical_state_vector: Vec<u8>,
    pub incremental: bool,
    /// The controller still requires an exact editor-visible receipt for its
    /// canonical projection. A replacement editor must not publish its stale
    /// whole buffer over this bootstrap.
    pub canonical_projection_retained: bool,
    /// The controller allocated a temporary empty canonical and is waiting for
    /// this retained editor generation to reseed it. Consumers must reconcile
    /// the retained CRDT projection with the live editor buffer before treating
    /// that temporary projection as document authority.
    pub retained_replica_reseed_pending: bool,
    /// Whether the controller's canonical CRDT frontier causally covers the
    /// retained frontier supplied by this registering editor. `None` means the
    /// editor supplied no usable frontier, so consumers must remain fail-closed.
    pub canonical_covers_retained_frontier: Option<bool>,
    pub canonical_content_hash: String,
    /// The CRDT history the bootstrap belongs to (`#deliverylineagestamp`),
    /// read under the same hub lock as the bootstrap. The editor keeps it and
    /// refuses any later delivery stamped with a different history lineage.
    pub history_lineage: String,
    /// `#attachauthorattribution`: content hashes of the canonical generations
    /// from which only agent-doc's own recorded binary-authored writes lead to
    /// `canonical_content_hash`, newest first
    /// ([`RelayHub::binary_attributed_ancestors`]). A registering editor whose
    /// buffer hashes to one of them holds no operator text the canonical lacks,
    /// so adopting canonical is lossless. Empty when the newest canonical change
    /// was not a recorded binary write.
    pub binary_attributed_ancestor_hashes: Vec<String>,
}

/// Register an editor replica with the document's per-document hub on the live
/// IPC path (`#crdtauth5`, plan phase 5), authority-gated.
///
/// - [`CrdtAuthority::GitAuthoritative`] (**Detached**): refused — `Ok(None)`,
///   and NO hub is allocated. A document with no live editor has no
///   multi-replica session to join; the headless control-plane path is
///   untouched.
/// - [`CrdtAuthority::MultiReplica`] (**EditorAttached**): mints a stable
///   client-id from `identity`, registers it in the per-document hub
///   (bootstrapping it from canonical), and returns
///   `Some((client_id, canonical_bootstrap_state))` so the editor's FFI node
///   starts converged.
///
/// A client-id collision (already registered, or canonical-id collision) is a
/// hard error per the plan's unique-stable-client-id rule.
/// #live-editor-reactive: mark this document open in the process-local reactive
/// `editor_open_docs` authority. Called from the editor replica lifecycle (register /
/// reconnect / update) — an explicit, in-process event, so the reactive authority stays
/// truthful **without any filesystem read**. Every document that reaches the CRDT relay is
/// an agent-doc session document, so `is_agent_doc` is true.
fn mark_editor_open_docs_open(file: &Path) {
    agent_doc_document_realtime::editor_open_docs::editor_open_docs()
        .mark_open(&file.display().to_string(), true);
}

/// Seed the process-exit watcher projection from reliable-sync open pids.
/// Durable hydration runs first, so a controller recycle needs no filesystem lease.
fn mark_editor_attach_open(file: &Path) {
    let doc = file.display().to_string();
    let _ = reliable_sync_editor_live_for_file(file);
    let document_hash = agent_doc_hash::document_id_for_path(file);
    let pids = {
        let plane = agent_doc_reliable_sync_io::global_liveness_plane().lock();
        let projection = plane.projection();
        projection
            .open_pids(&document_hash)
            .into_iter()
            .filter(|pid| projection.pid_alive(*pid))
            .filter_map(|pid| u32::try_from(pid).ok())
            .collect::<Vec<_>>()
    };
    for pid in pids {
        agent_doc_document_realtime::editor_attach::editor_attach().attach(&doc, pid);
    }
}

/// Re-seed the reactive editor-attach watcher projection **only if** the
/// document is not already reactively attached. Called on the high-frequency editor
/// `replica_update` path so durable hydration is not repeated per keystroke;
/// it fires only to recover after a controller recycle (in-memory state lost) or a stale
/// exit mark, matching the phantom-heal reattach next to it. A genuine update proves the
/// editor is alive, so re-asserting `alive` is correct.
fn reseed_editor_attach_if_needed(file: &Path) {
    let doc = file.display().to_string();
    if !agent_doc_document_realtime::editor_attach::editor_attach().is_attached(&doc) {
        mark_editor_attach_open(file);
    }
}

pub fn register_replica_for_file(file: &Path, identity: &str) -> Result<Option<(u64, Vec<u8>)>> {
    register_replica_for_file_incremental(file, identity, None).map(|registration| {
        registration.map(|registration| (registration.client_id, registration.bootstrap))
    })
}

/// Register an editor, returning a state-vector delta when the editor retained
/// its prior encoded replica state across a controller/native-generation handoff.
///
/// An absent or invalid frontier falls back to the full canonical bootstrap.
/// That compatibility fallback is deliberate: an older/corrupt retained hint
/// must not make registration unavailable or weaken the canonical authority.
pub fn register_replica_for_file_incremental(
    file: &Path,
    identity: &str,
    retained_state_vector: Option<&[u8]>,
) -> Result<Option<ReplicaRegistration>> {
    register_replica_for_file_incremental_with_projection_mode(
        file,
        identity,
        retained_state_vector,
        false,
    )
}

/// Register a replica while optionally forcing a full canonical bootstrap.
///
/// A retained canonical projection must never be union-merged with a native
/// editor's cached state. The cached frontier is still carried into registration
/// so the response can prove whether canonical causally covers it.
pub fn register_replica_for_file_incremental_with_projection_mode(
    file: &Path,
    identity: &str,
    retained_state_vector: Option<&[u8]>,
    force_full_bootstrap: bool,
) -> Result<Option<ReplicaRegistration>> {
    register_replica_for_file_incremental_with_liveness(
        file,
        identity,
        retained_state_vector,
        force_full_bootstrap,
        None,
        agent_doc_reliable_sync_io::process_pid_is_live,
    )
}

/// Register an explicit editor-sidecar replica and seed its crash-safe reactive
/// authority before entering the normal authority-gated registration path.
///
/// Existing native plugins publish liveness before `replica_register`. An LSP
/// sidecar has no in-process FFI host, so its `didOpen` carries the sidecar PID
/// and the controller installs the same process-exit watch directly.
pub fn register_editor_replica_for_file_incremental(
    file: &Path,
    identity: &str,
    retained_state_vector: Option<&[u8]>,
    editor_pid: u32,
) -> Result<Option<ReplicaRegistration>> {
    register_editor_replica_for_file_incremental_with_projection_mode(
        file,
        identity,
        retained_state_vector,
        editor_pid,
        false,
    )
}

/// Register a process-scoped editor replica while optionally forcing a full
/// canonical bootstrap without discarding its retained causal frontier.
pub fn register_editor_replica_for_file_incremental_with_projection_mode(
    file: &Path,
    identity: &str,
    retained_state_vector: Option<&[u8]>,
    editor_pid: u32,
    force_full_bootstrap: bool,
) -> Result<Option<ReplicaRegistration>> {
    register_replica_for_file_with_precondition(
        file,
        identity,
        retained_state_vector,
        Some(editor_pid),
        force_full_bootstrap,
        None,
    )
}

/// Atomically reject a stale replacement before retiring its predecessor.
/// The optional hash describes the canonical base of a captured editor delta.
pub fn register_replica_for_file_with_precondition(
    file: &Path,
    identity: &str,
    retained_state_vector: Option<&[u8]>,
    editor_pid: Option<u32>,
    force_full_bootstrap: bool,
    expected_canonical_hash: Option<&str>,
) -> Result<Option<ReplicaRegistration>> {
    register_replica_for_file_with_precondition_and_replacement_mode(
        file,
        identity,
        retained_state_vector,
        editor_pid,
        force_full_bootstrap,
        expected_canonical_hash,
        false,
    )
}

/// Register a candidate replacement without retiring its predecessor until the
/// editor has reconciled the returned canonical bootstrap with its live buffer.
pub fn register_replica_for_file_with_precondition_and_replacement_mode(
    file: &Path,
    identity: &str,
    retained_state_vector: Option<&[u8]>,
    editor_pid: Option<u32>,
    force_full_bootstrap: bool,
    expected_canonical_hash: Option<&str>,
    provisional_replacement: bool,
) -> Result<Option<ReplicaRegistration>> {
    register_replica_for_file_with_retained_history(
        file,
        identity,
        retained_state_vector,
        None,
        editor_pid,
        force_full_bootstrap,
        expected_canonical_hash,
        provisional_replacement,
    )
}

/// [`register_replica_for_file_with_precondition_and_replacement_mode`] for an
/// editor that names the CRDT history its retained replica belongs to
/// (`#deliverylineagestamp`).
///
/// `retained_history_lineage` is the `history_lineage` the editor's previous
/// registration returned. When it differs from the hub's current history, the
/// retained frontier counts op ids of another history: an incremental delta
/// against it would apply by id onto unrelated characters, so the editor gets
/// the full canonical and no coverage proof. `None` (an older editor) keeps the
/// previous behaviour.
#[allow(clippy::too_many_arguments)]
pub fn register_replica_for_file_with_retained_history(
    file: &Path,
    identity: &str,
    retained_state_vector: Option<&[u8]>,
    retained_history_lineage: Option<&str>,
    editor_pid: Option<u32>,
    force_full_bootstrap: bool,
    expected_canonical_hash: Option<&str>,
    provisional_replacement: bool,
) -> Result<Option<ReplicaRegistration>> {
    let result = register_replica_for_file_incremental_with_liveness_and_precondition(
        file,
        identity,
        retained_state_vector,
        force_full_bootstrap,
        editor_pid,
        ReplicaRegistrationPrecondition {
            expected_canonical_hash,
            provisional_replacement,
            retained_history_lineage,
        },
        agent_doc_reliable_sync_io::process_pid_is_live,
    );
    // Failed admission is not an editor-close event. Publish the explicit PID
    // only after success, preserving every prior attachment on rejection.
    if matches!(&result, Ok(Some(_)))
        && let Some(pid) = editor_pid
    {
        agent_doc_document_realtime::editor_attach::editor_attach()
            .attach(&file.display().to_string(), pid);
    }
    result
}

#[cfg(test)]
fn register_replica_for_file_with_liveness(
    file: &Path,
    identity: &str,
    is_pid_live: impl Fn(u32) -> bool,
) -> Result<Option<(u64, Vec<u8>)>> {
    register_replica_for_file_incremental_with_liveness(
        file,
        identity,
        None,
        false,
        None,
        is_pid_live,
    )
    .map(|registration| {
        registration.map(|registration| (registration.client_id, registration.bootstrap))
    })
}

fn register_replica_for_file_incremental_with_liveness(
    file: &Path,
    identity: &str,
    retained_state_vector: Option<&[u8]>,
    force_full_bootstrap: bool,
    registering_editor_pid: Option<u32>,
    is_pid_live: impl Fn(u32) -> bool,
) -> Result<Option<ReplicaRegistration>> {
    register_replica_for_file_incremental_with_liveness_and_precondition(
        file,
        identity,
        retained_state_vector,
        force_full_bootstrap,
        registering_editor_pid,
        ReplicaRegistrationPrecondition::default(),
        is_pid_live,
    )
}

#[derive(Default)]
struct ReplicaRegistrationPrecondition<'a> {
    expected_canonical_hash: Option<&'a str>,
    provisional_replacement: bool,
    /// See [`register_replica_for_file_with_retained_history`].
    retained_history_lineage: Option<&'a str>,
}

fn register_replica_for_file_incremental_with_liveness_and_precondition(
    file: &Path,
    identity: &str,
    retained_state_vector: Option<&[u8]>,
    force_full_bootstrap: bool,
    registering_editor_pid: Option<u32>,
    precondition: ReplicaRegistrationPrecondition<'_>,
    is_pid_live: impl Fn(u32) -> bool,
) -> Result<Option<ReplicaRegistration>> {
    let provisional = precondition.provisional_replacement;
    let registration = register_replica_for_file_incremental_locked(
        file,
        identity,
        retained_state_vector,
        force_full_bootstrap,
        registering_editor_pid,
        precondition,
        is_pid_live,
    )?;
    if registration.is_some() && !provisional {
        retire_superseded_editor_endpoint_elsewhere(file, identity);
    }
    Ok(registration)
}

/// `#staleeditorregprune`: memberships on OTHER documents that the registering
/// editor process still holds under an older editor id.
///
/// A plugin reload mints a new editor id for the same IDE pid. Registration
/// already retires that pid's older generations for the document being
/// registered ([`superseded_editor_process_replica_ids`]), but documents the new
/// endpoint never re-registers kept the dead id. On 2026-10-01 IDE pid 2960722
/// still held 0.2.455-era ids for api.md, contracts.md and agent-loop.md hours
/// later, and every plugin reload fanned out to them and was rejected as
/// `editor_id_mismatch`. Only the same pid with a different editor id is
/// selected: other processes are independent collaborators.
fn superseded_endpoint_members_elsewhere(
    registry: &HashMap<String, HashMap<u64, String>>,
    current_document: &str,
    route: &ReplicaSignalRoute,
) -> Vec<(String, u64, String)> {
    let mut members = registry
        .iter()
        .filter(|(document_hash, _)| document_hash.as_str() != current_document)
        .flat_map(|(document_hash, members)| {
            members.iter().filter_map(move |(client_id, identity)| {
                let member = editor_route_from_replica_identity(identity)?;
                (member.editor_pid == route.editor_pid && member.editor_id != route.editor_id)
                    .then(|| (document_hash.clone(), *client_id, identity.clone()))
            })
        })
        .collect::<Vec<_>>();
    members.sort();
    members
}

/// Retire [`superseded_endpoint_members_elsewhere`]. Runs after the registering
/// document's lock is released and takes each other document's registration
/// lock on its own, so two concurrent registrations cannot deadlock.
fn retire_superseded_editor_endpoint_elsewhere(file: &Path, identity: &str) {
    let Some(route) = editor_route_from_replica_identity(identity) else {
        return;
    };
    let Ok(current_document) = agent_doc_fs::document_state_hash(file) else {
        return;
    };
    let stale = superseded_endpoint_members_elsewhere(
        &replica_identity_registry().lock(),
        &current_document,
        &route,
    );
    for (document_hash, client_id, stale_identity) in stale {
        let lock = match replica_registration_lock(&document_hash) {
            Ok(lock) => lock,
            Err(error) => {
                eprintln!(
                    "[crdt-relay] could not lock {document_hash} to prune a stale editor id: {error:#}"
                );
                continue;
            }
        };
        let _guard = lock.lock();
        let still_registered = replica_identity_registry()
            .lock()
            .get(&document_hash)
            .and_then(|members| members.get(&client_id))
            == Some(&stale_identity);
        if !still_registered {
            continue;
        }
        let removed = hub_handle(&document_hash).is_some_and(|handle| {
            let mut hub = handle.lock();
            let removed = hub.deregister(client_id);
            retained_canonical_projections()
                .retain(&document_hash, hub.retained_canonical_projection());
            removed
        });
        if let Err(error) = forget_replica_identity(&document_hash, client_id) {
            eprintln!("[crdt-relay] could not forget stale editor id {client_id}: {error:#}");
        }
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "crdt_replica_superseded_endpoint_pruned document_hash={document_hash} \
                 client_id={client_id} editor_pid={} stale_identity={stale_identity} \
                 current_editor_id={} hub_removed={removed} (#staleeditorregprune)",
                route.editor_pid, route.editor_id,
            ),
        );
    }
}

fn register_replica_for_file_incremental_locked(
    file: &Path,
    identity: &str,
    retained_state_vector: Option<&[u8]>,
    force_full_bootstrap: bool,
    registering_editor_pid: Option<u32>,
    precondition: ReplicaRegistrationPrecondition<'_>,
    is_pid_live: impl Fn(u32) -> bool,
) -> Result<Option<ReplicaRegistration>> {
    let ReplicaRegistrationPrecondition {
        expected_canonical_hash,
        provisional_replacement,
        retained_history_lineage,
    } = precondition;
    let authority = authority_for_file(&file.display().to_string());
    // `replica_register` is itself a process-scoped proof that an editor has
    // this document open. Do not require the separately-pushed reliable-sync
    // `Open` fact to win a scheduling race first: JetBrains/VS Code can publish
    // that fact and the CRDT registration on different pooled workers, and a
    // nested project used to route the two messages to different controllers.
    //
    // Generic/headless replicas retain the old fail-closed authority gate.
    // An editor registration may allocate the initial hub only while its
    // claimed PID is live; after allocation, the routed hub itself keeps
    // authority MultiReplica until normal deregistration.
    let live_registering_editor = registering_editor_pid.is_some_and(&is_pid_live);
    if !authority.editor_attached() && !live_registering_editor {
        return Ok(None);
    }
    // Registration is the routed controller command that makes this process the
    // document's relay owner. Publish that route before allocating the hub so
    // authority readers cannot observe a live editor member in an unrouted hub
    // and fall back to disk between these two steps.
    register_embedded_relay_route_for_file(file)?;
    let document_hash = agent_doc_fs::document_state_hash(file)?;
    let registration_lock = replica_registration_lock(&document_hash)?;
    let _registration_guard = registration_lock.lock();
    let client_id = mint_client_id(identity);
    // Re-read endpoint authority after acquiring the membership-serialization
    // lock. A delayed request may have been queued while its classloader was
    // current; checking before this lock would let it run after the successor
    // registration and retire that successor with stale evidence.
    let live_registrations = reliable_sync_editor_registrations_for_file(file);
    anyhow::ensure!(
        identity_matches_current_liveness_endpoint(identity, &live_registrations) != Some(false),
        "replica_register_stale_editor_endpoint: identity does not match current reliable-liveness endpoint"
    );
    anyhow::ensure!(
        expected_canonical_hash.is_none() || hub_handle(&document_hash).is_some(),
        "replica_register_canonical_precondition_failed: live canonical model unavailable; existing replica preserved"
    );
    // Gather under the metadata lock, then release it before taking the hub
    // lock. This lock order is deliberate: registration and deregistration can
    // never deadlock each other by holding both registries at once.
    let dead_client_ids = dead_editor_replica_ids(&document_hash, &is_pid_live)?;
    let mut superseded_client_ids =
        superseded_logical_replica_ids(&document_hash, identity, client_id)?;
    superseded_client_ids.extend(superseded_editor_process_replica_ids(
        &document_hash,
        identity,
        client_id,
    )?);
    superseded_client_ids.sort_unstable();
    superseded_client_ids.dedup();
    let mut retired_client_ids = dead_client_ids.clone();
    if !provisional_replacement {
        retired_client_ids.extend(superseded_client_ids.iter().copied());
    }
    retired_client_ids.sort_unstable();
    retired_client_ids.dedup();
    // A replacement controller has no process-local Lazily projection yet. If a
    // live editor retained its native replica across that controller handoff,
    // seeding a new hub from disk creates an older, unrelated CRDT lineage. The
    // registration can detect that the retained frontier is ahead, but a full
    // disk bootstrap then discards the only copy of those accepted operations
    // and strands the editor behind the three-generation ambiguity guard.
    //
    // Start this one cold hub empty instead. The incremental registration below
    // returns the empty canonical frontier, causing the retained native replica
    // to publish its complete missing delta through the ordinary durable
    // document-op path before registration returns. This authority transfer is
    // available only when the controller has neither a hub nor a retained
    // canonical projection and the editor proves it owns retained CRDT state.
    // Existing controller state therefore always wins, and an IDE restart (no
    // retained frontier) bootstraps from a carried unsaved canonical when disk
    // is still the baseline that cut diverged from, otherwise from disk
    // (`#unsavedcanonicalcarry`).
    let restore_fresh_controller_from_retained_replica = retained_state_vector.is_some()
        && expected_canonical_hash.is_none()
        && hub_handle(&document_hash).is_none()
        && retained_canonical_projections()
            .observe(&document_hash)
            .is_none();
    if restore_fresh_controller_from_retained_replica {
        hub_handle_or_insert_with(&document_hash, || {
            let hub = RelayHub::new(CANONICAL_CLIENT_ID);
            hub.begin_retained_replica_reseed();
            hub
        });
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "crdt_replica_register_retained_reseed file={} client_id={} recovery=fresh_controller_retained_replica",
                file.display(),
                client_id,
            ),
        );
    }
    // `#editorauth3`: the same authority transfer when a relay already exists
    // but holds only the disk rung, e.g. a replacement controller seeded it from
    // disk (or from a retained projection equal to disk) before this editor
    // re-registered. An open editor outranks disk, so its retained state reseeds
    // the relay instead of a full bootstrap that the editor would adopt over its
    // own buffer. The reset happens under the hub lock, so a concurrent reader
    // observes either the old cold relay or the empty reseed fence.
    let reseed_cold_relay_from_retained_replica = !restore_fresh_controller_from_retained_replica
        && retained_state_vector.is_some()
        && expected_canonical_hash.is_none()
        && with_hub_seeded_from_file(file, |hub| {
            if !relay_holds_only_disk_rung(hub, file) {
                return false;
            }
            *hub = RelayHub::new(CANONICAL_CLIENT_ID);
            hub.begin_retained_replica_reseed();
            true
        })?;
    if reseed_cold_relay_from_retained_replica {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "crdt_replica_register_retained_reseed file={} client_id={} recovery=cold_relay_editor_authority_ladder",
                file.display(),
                client_id,
            ),
        );
    }
    let restore_fresh_controller_from_retained_replica =
        restore_fresh_controller_from_retained_replica || reseed_cold_relay_from_retained_replica;
    let (
        bootstrap,
        canonical_state_vector,
        incremental,
        canonical_projection_retained,
        canonical_covers_retained_frontier,
        canonical_content_hash,
        history_lineage,
        binary_attributed_ancestors,
    ) = with_hub_seeded_from_file(file, |hub| {
        // Check the command's captured base in the same live-hub transition as
        // generation retirement. Checking after register in the plugin is too
        // late: rejecting the replacement then removes the only remaining peer.
        if let Some(expected) = expected_canonical_hash {
            anyhow::ensure!(
                agent_doc_hash::content_hash(&hub.canonical_text()) == expected,
                "replica_register_canonical_precondition_failed: captured canonical base is stale; existing replica preserved"
            );
        }
        // Metadata readers release their lock before entering the hub. Publish
        // the successor only after its precondition passes, before membership.
        record_replica_identity(&document_hash, client_id, identity, &retired_client_ids)?;
        // `#installreattachambiguous`: the empty reseed hub takes the retained
        // replica's history, which is the op-id namespace its canonical is about
        // to hold. A later registration from that same retained state (the
        // plugin keeps it when this attempt fails before committing, e.g. on a
        // missing publication receipt) then matches, and the coverage proof below
        // answers instead of a lineage mismatch withholding it.
        if restore_fresh_controller_from_retained_replica
            && retained_state_vector.is_some()
            && let Some(history) = retained_history_lineage
            && history != hub.history_lineage()
            && hub.adopt_retained_replica_history(history)
        {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "crdt_replica_register_reseed_history_adopted file={} client_id={} history_lineage={} (#installreattachambiguous #deliverylineagestamp)",
                    file.display(),
                    client_id,
                    history,
                ),
            );
        }
        // `#deliverylineagestamp`: the editor named the history its retained
        // replica belongs to, and it is not this hub's. Its frontier counts op
        // ids of that other history, so neither an incremental delta against it
        // nor a coverage answer about it means anything here. A fresh
        // controller reseeding from that retained replica is the exception: its
        // empty canonical adopts the editor's history.
        let retained_history_foreign = !restore_fresh_controller_from_retained_replica
            && retained_state_vector.is_some()
            && retained_history_lineage.is_some_and(|lineage| lineage != hub.history_lineage());
        if retained_history_foreign {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "crdt_replica_register_history_lineage_mismatch file={} client_id={} retained_history_lineage={} history_lineage={} bootstrap_kind=full (#deliverylineagestamp)",
                    file.display(),
                    client_id,
                    retained_history_lineage.unwrap_or("-"),
                    hub.history_lineage(),
                ),
            );
        }
        let same_history_state_vector = retained_state_vector.filter(|_| !retained_history_foreign);
        // Causal coverage is independent of bootstrap shape. A retained
        // canonical projection forces a full bootstrap, but the supplied
        // native frontier still proves whether adopting that bootstrap can
        // discard any editor-only operation.
        let canonical_covers_retained_frontier = same_history_state_vector.and_then(
            |state_vector| match hub.canonical_covers_state_vector(state_vector) {
                Ok(covers) => Some(covers),
                Err(error) => {
                    agent_doc_ops_log_io::log_op(
                        file,
                        &format!(
                            "crdt_replica_register_frontier_proof_unavailable file={} client_id={} reason=invalid_state_vector error={error}",
                            file.display(),
                            client_id,
                        ),
                    );
                    None
                }
            },
        );
        // Registration/reconnect removes the retiring member and its queue.
        // Preserve that unsettled visible-write obligation under the new
        // identity, and force a full canonical bootstrap so a stale retained
        // native frontier cannot union-merge over it.
        let retained_lineage_unproven = (!restore_fresh_controller_from_retained_replica
            && !hub.controller_projection_established()
            && retained_state_vector.is_some())
            || retained_history_foreign;
        let canonical_projection_retained = !restore_fresh_controller_from_retained_replica
            && (force_full_bootstrap || retained_lineage_unproven || !hub.delivery_converged());
        // `#replicapositiondrift`: a member registered before the canonical
        // history was rebuilt from text re-announces a frontier from the retired
        // history. An incremental bootstrap against it would be applied onto
        // that history by id, so it always gets the full current canonical.
        let lineage_retired = hub.member_lineage_retired(client_id);
        let effective_retained_state_vector = if canonical_projection_retained || lineage_retired {
            None
        } else {
            retained_state_vector
        };
        for retired_client_id in &retired_client_ids {
            hub.deregister(*retired_client_id);
        }
        if !provisional_replacement && !superseded_client_ids.is_empty() {
            hub.fence_replica_generation();
        }
        if hub.is_registered(client_id) {
            // Idempotent re-register (e.g. an editor reconnect that re-announces
            // the same stable identity): reconnect/sync the existing mirror, then
            // derive the response from the current canonical frontier.
            hub.reconnect(client_id)?;
        } else {
            hub.register(client_id)?;
        }
        if lineage_retired && hub.renew_member_lineage(client_id) {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "crdt_replica_register_lineage_renewed file={} client_id={} bootstrap_kind=full (#replicapositiondrift)",
                    file.display(),
                    client_id,
                ),
            );
        }
        let canonical_state_vector = hub.canonical_state_vector();
        let (bootstrap, incremental) = match effective_retained_state_vector {
            Some(_) if restore_fresh_controller_from_retained_replica => {
                // The editor opens its retained encoded state and publishes the
                // complete delta beyond this empty canonical frontier.
                (Vec::new(), true)
            }
            Some(state_vector) => match hub.canonical_covers_state_vector(state_vector) {
                Ok(true) => match hub.canonical_diff(state_vector) {
                    Ok(delta) => (delta, true),
                    Err(error) => {
                        agent_doc_ops_log_io::log_op(
                            file,
                            &format!(
                                "crdt_replica_register_incremental_fallback file={} client_id={} reason=invalid_state_vector error={error}",
                                file.display(),
                                client_id,
                            ),
                        );
                        (hub.canonical_encoded_state(), false)
                    }
                },
                Ok(false) => {
                    agent_doc_ops_log_io::log_op(
                        file,
                        &format!(
                            "crdt_replica_register_incremental_fallback file={} client_id={} reason=retained_frontier_ahead_of_canonical",
                            file.display(),
                            client_id,
                        ),
                    );
                    (hub.canonical_encoded_state(), false)
                }
                Err(error) => {
                    agent_doc_ops_log_io::log_op(
                        file,
                        &format!(
                            "crdt_replica_register_incremental_fallback file={} client_id={} reason=invalid_state_vector error={error}",
                            file.display(),
                            client_id,
                        ),
                    );
                    (hub.canonical_encoded_state(), false)
                }
            },
            None => (hub.canonical_encoded_state(), false),
        };
        // Registration consumes the controller canonical bootstrap. A stale
        // editor baseline is a projection-consumer fault, never authority for a
        // whole-document adopt.
        hub.establish_controller_projection();
        if retained_lineage_unproven {
            // A retained frontier against a relay that never projected the
            // controller canonical may belong to another lineage; an update
            // racing this reply must not union-merge into it.
            hub.require_canonical_projection(client_id);
        }
        if canonical_projection_retained {
            // Otherwise a receipt obligation only (`#editorauth3`): the editor
            // adopts this bootstrap and its typing then relays forward.
            hub.ensure_canonical_projection_receipt(client_id)?;
        }
        let canonical_content_hash = agent_doc_hash::content_hash(&hub.canonical_text());
        let history_lineage = hub.history_lineage().to_string();
        // A replacement controller's writes and its predecessor's are one run.
        binary_write_attribution::seed_hub(file, hub);
        let binary_attributed_ancestors = hub.binary_attributed_ancestors();
        Ok::<_, anyhow::Error>((
            bootstrap,
            canonical_state_vector,
            incremental,
            canonical_projection_retained,
            canonical_covers_retained_frontier,
            canonical_content_hash,
            history_lineage,
            binary_attributed_ancestors,
        ))
    })??;
    if !binary_attributed_ancestors.is_empty() {
        let sources: Vec<&str> = binary_attributed_ancestors
            .iter()
            .map(|ancestor| ancestor.source.as_str())
            .collect();
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "crdt_replica_register_binary_attributed_ancestors file={} client_id={} canonical_hash={} ancestors={} sources={} (#attachauthorattribution)",
                file.display(),
                client_id,
                canonical_content_hash,
                binary_attributed_ancestors.len(),
                sources.join(","),
            ),
        );
    }
    let binary_attributed_ancestor_hashes = binary_attributed_ancestors
        .into_iter()
        .map(|ancestor| ancestor.content_hash)
        .collect();
    // Editor attach is an explicit event → drive the reactive open-docs authority.
    mark_editor_open_docs_open(file);
    // Seed the legacy process-exit watcher from durable reliable-sync open pids.
    mark_editor_attach_open(file);
    // `#ensurewindowsize`: record that a live editor answered for this document.
    // `ensure_document_model` uses this as liveness proof to extend its otherwise
    // very short missing-replica window — see `note_replica_registration`.
    note_replica_registration(file);
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "crdt_replica_register file={} authority=multi_replica client_id={} bootstrap_bytes={} bootstrap_kind={} canonical_state_vector_bytes={} dead_members_pruned={} superseded_generations_pruned={} generation_fenced={} provisional_replacement={}",
            file.display(),
            client_id,
            bootstrap.len(),
            if incremental { "delta" } else { "full" },
            canonical_state_vector.len(),
            dead_client_ids.len(),
            if provisional_replacement {
                0
            } else {
                superseded_client_ids.len()
            },
            !provisional_replacement && !superseded_client_ids.is_empty(),
            provisional_replacement,
        ),
    );
    Ok(Some(ReplicaRegistration {
        client_id,
        bootstrap,
        canonical_state_vector,
        incremental,
        canonical_projection_retained,
        retained_replica_reseed_pending: restore_fresh_controller_from_retained_replica,
        canonical_covers_retained_frontier,
        canonical_content_hash,
        history_lineage,
        binary_attributed_ancestor_hashes,
    }))
}

/// Commit a provisionally registered replacement after the editor accepts its
/// canonical bootstrap. The exact candidate frontier precondition prevents an
/// editor-side reconciliation decision from retiring the predecessor after an
/// unobserved canonical move.
pub fn promote_replica_replacement_for_file(
    file: &Path,
    identity: &str,
    expected_canonical_state_vector: &[u8],
) -> Result<String> {
    let document_hash = agent_doc_fs::document_state_hash(file)?;
    let registration_lock = replica_registration_lock(&document_hash)?;
    let _registration_guard = registration_lock.lock();
    let client_id = mint_client_id(identity);
    let mut superseded_client_ids =
        superseded_logical_replica_ids(&document_hash, identity, client_id)?;
    superseded_client_ids.extend(superseded_editor_process_replica_ids(
        &document_hash,
        identity,
        client_id,
    )?);
    superseded_client_ids.sort_unstable();
    superseded_client_ids.dedup();
    let candidate_recorded = replica_identity_registry()
        .lock()
        .get(&document_hash)
        .and_then(|members| members.get(&client_id))
        .is_some_and(|registered_identity| registered_identity == identity);
    anyhow::ensure!(
        candidate_recorded,
        "replica_promote_precondition_failed: candidate registration unavailable; existing replica preserved"
    );
    with_hub(file, |hub| {
        anyhow::ensure!(
            hub.is_registered(client_id),
            "replica_promote_precondition_failed: candidate membership unavailable; existing replica preserved"
        );
        anyhow::ensure!(
            hub.canonical_state_vector() == expected_canonical_state_vector,
            "replica_promote_precondition_failed: canonical frontier advanced; existing replica preserved"
        );
        for retired_client_id in &superseded_client_ids {
            hub.deregister(*retired_client_id);
        }
        if !superseded_client_ids.is_empty() {
            hub.fence_replica_generation();
        }
        Ok::<_, anyhow::Error>(())
    })??;
    record_replica_identity(&document_hash, client_id, identity, &superseded_client_ids)?;
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "crdt_replica_promote file={} client_id={} superseded_generations_pruned={} generation_fenced={}",
            file.display(),
            client_id,
            superseded_client_ids.len(),
            !superseded_client_ids.is_empty(),
        ),
    );
    current_lineage_for_file(file)?.context("promoted replica is missing its canonical lineage")
}

/// Queue an exact-hash canonical projection receipt for an already registered
/// editor identity.
///
/// The controller uses this after consulting the durable retained-write
/// projection. That durable state can outlive every relay member, so relay
/// delivery convergence alone cannot reveal the obligation during a later IDE
/// restart.
pub fn ensure_canonical_projection_receipt_for_file(
    file: &Path,
    identity: &str,
) -> Result<Option<bool>> {
    let authority = authority_for_file(&file.display().to_string());
    if !authority.editor_attached() {
        return Ok(None);
    }
    let client_id = mint_client_id(identity);
    let Some(queued) = with_existing_hub(file, |hub| {
        hub.ensure_canonical_projection_receipt(client_id)
    })?
    else {
        return Ok(None);
    };
    let queued = queued?;
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "crdt_canonical_projection_receipt file={} client_id={} queued={}",
            file.display(),
            client_id,
            queued,
        ),
    );
    Ok(Some(queued))
}

/// Deregister one editor replica from the document's hub on the live IPC path.
/// Document-open authority is owned independently by reliable-sync liveness;
/// membership replacement and connection churn are not document-close events.
/// Authority-gated like
/// [`register_replica_for_file`]: `Ok(false)` (no hub touched) under Detached;
/// `Ok(true)` when a live-attached hub dropped the mirror.
fn deregister_replica_for_file_locked(
    file: &Path,
    identity: &str,
    document_hash: &str,
) -> Result<bool> {
    let client_id = mint_client_id(identity);
    // A duplicate/late deregistration after eviction must not recreate the hub.
    let removed = with_existing_hub(file, |hub| hub.deregister(client_id))?.unwrap_or(false);
    forget_replica_identity(document_hash, client_id)?;
    let hub_evicted = evict_hub_if_safe(file, document_hash, "replica_deregister");
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "crdt_replica_deregister file={} authority=multi_replica client_id={} removed={} hub_evicted={}",
            file.display(),
            client_id,
            removed,
            hub_evicted,
        ),
    );
    Ok(removed)
}

pub fn deregister_replica_for_file(file: &Path, identity: &str) -> Result<bool> {
    let authority = authority_for_file(&file.display().to_string());
    if !authority.editor_attached() {
        return Ok(false);
    }
    let document_hash = agent_doc_fs::document_state_hash(file)?;
    let registration_lock = replica_registration_lock(&document_hash)?;
    let _registration_guard = registration_lock.lock();
    deregister_replica_for_file_locked(file, identity, &document_hash)
}

/// Deregister one editor sidecar without clearing another editor process's
/// attachment for the same document or a newer logical generation from the
/// same process.
pub fn deregister_editor_replica_for_file(
    file: &Path,
    identity: &str,
    editor_pid: u32,
) -> Result<bool> {
    let document_hash = agent_doc_fs::document_state_hash(file)?;
    let registration_lock = replica_registration_lock(&document_hash)?;
    let _registration_guard = registration_lock.lock();
    let removed = if authority_for_file(&file.display().to_string()).editor_attached() {
        deregister_replica_for_file_locked(file, identity, &document_hash)?
    } else {
        false
    };
    let doc = file.display().to_string();
    let attach = agent_doc_document_realtime::editor_attach::editor_attach();
    // JetBrains refreshes a document by registering `:refresh-N`, atomically
    // swapping the forwarder, then deregistering the retired identity. Both
    // generations share one editor PID. Detaching that PID merely because the
    // old identity went away clears the freshly registered Lazily Source cell
    // and starts an endless missing-replica/re-register loop. Keep the
    // registration lock across this decision and Source mutation so a later
    // generation either already protects the PID or attaches after this close.
    if !replica_identity_registry_has_editor_pid(&document_hash, editor_pid) {
        attach.detach_pid(&doc, editor_pid);
    }
    if !attach.is_attached(&doc) {
        agent_doc_document_realtime::editor_open_docs::editor_open_docs().mark_closed(&doc);
    }
    Ok(removed)
}

/// One relay membership retired by [`reap_exited_editor_replicas`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReapedEditorReplica {
    /// The document whose hub held the membership.
    pub document_hash: String,
    /// The CRDT client id that was retired.
    pub client_id: u64,
    /// The editor replica identity that named the exited process.
    pub identity: String,
    /// Whether the hub still held the member (false when it was already gone).
    pub removed: bool,
    /// `live_count()` for that document after the reap — `0` once the ghost is
    /// the last member, which is what unblocks disk authority.
    pub live_editors_after: usize,
}

/// Retire every relay membership owned by an editor process the OS has proven
/// gone (`#ghostrelaymember`).
///
/// [`RelayHub`] liveness is keyed by opaque CRDT client id and has no idea a
/// process died: `hub.live_count()` — the `live_editors` in `crdt_current_text`,
/// the consistent cut the commit barrier waits on, and the reason
/// `realtime_doc_resolve` answers `authority=editor_buffer` — only ever dropped
/// on a graceful `deregister` or on the *next* registration, which retires dead
/// members through [`dead_editor_replica_ids`]. A crashed or closed editor that
/// never comes back therefore leaves a ghost member live forever.
///
/// Measured 2026-09-20 on `src/sample-app/tasks/sample-session.md`: no
/// JetBrains or `java` process existed anywhere on the box, yet the live
/// controller still logged `live_editors=1 authority=multi_replica` for that
/// document on every resolve. Two operator-visible symptoms follow from the one
/// ghost: closeout waits on a delivery ack that can never arrive (the turn
/// "wedges on finish", and restarting the IDE appears to fix it only because the
/// replacement registration finally prunes the ghost), and every resolve keeps
/// answering from the ghost's canonical relay text instead of the operator's
/// newer on-disk edits, so typed `agent:queue` lines read as "rolled back".
///
/// This makes that reap **eager**: the OS process-exit watcher already proves
/// the death, so the same fact retires the memberships instead of waiting for an
/// editor that may never return. The death fact is authoritative — this does not
/// re-check OS liveness, because the durable liveness plane has already recorded
/// `Alive{false}` for the pid and the relay must not disagree with it.
///
/// Unrecognized (headless / generic) identities carry no editor pid and are
/// never reaped here, exactly as in [`dead_editor_replica_ids`].
pub fn reap_exited_editor_replicas(editor_pid: u32) -> Vec<ReapedEditorReplica> {
    let mut reaped = Vec::new();
    for (document_hash, client_id, identity) in editor_replica_memberships_for_pid(editor_pid) {
        // Same registration → hub lock order as register/deregister, so a
        // concurrent registration for the replacement editor can never deadlock
        // against this reap.
        let Ok(registration_lock) = replica_registration_lock(&document_hash) else {
            continue;
        };
        let _registration_guard = registration_lock.lock();
        let removed = match hub_handle(&document_hash) {
            Some(handle) => {
                let mut hub = handle.lock();
                let removed = hub.deregister(client_id);
                retained_canonical_projections()
                    .retain(&document_hash, hub.retained_canonical_projection());
                removed
            }
            None => false,
        };
        let _ = forget_replica_identity(&document_hash, client_id);
        let live_editors_after =
            hub_handle(&document_hash).map_or(0, |handle| handle.lock().live_count());
        reaped.push(ReapedEditorReplica {
            document_hash,
            client_id,
            identity,
            removed,
            live_editors_after,
        });
    }
    reaped
}

/// Every `(document_hash, client_id, identity)` the identity registry still
/// holds for `editor_pid`, across all documents. Snapshotted under the registry
/// lock and returned by value so the caller takes hub locks with the registry
/// lock released (`#relayhubperdoclock`).
fn editor_replica_memberships_for_pid(editor_pid: u32) -> Vec<(String, u64, String)> {
    let registry = replica_identity_registry().lock();
    let mut memberships = registry
        .iter()
        .flat_map(|(document_hash, members)| {
            members
                .iter()
                .filter(move |(_, identity)| editor_process_id(identity) == Some(editor_pid))
                .map(move |(client_id, identity)| {
                    (document_hash.clone(), *client_id, identity.clone())
                })
        })
        .collect::<Vec<_>>();
    memberships.sort_unstable();
    memberships
}

/// Bound on the per-hunk character diff in [`update_removed_component_marker`].
/// Past it `similar` returns a coarser (still exact) edit script with fewer
/// matched characters, which can only make the guard MORE conservative (a marker
/// whose characters are no longer matched reads as removed).
const MARKER_EDIT_DIFF_DEADLINE: std::time::Duration = std::time::Duration::from_millis(50);

/// Minimum run of a marker line's own non-whitespace characters, kept
/// contiguously by an update, that proves the line was edited in place rather
/// than deleted. Four is the marker frame `<!--`: scattered single-character
/// matches between a deleted marker and unrelated replacement text are diff
/// coincidence, not a surviving line.
const MARKER_EDIT_ANCHOR_CHARS: usize = 4;

/// Whether `line` (already trimmed) is a component marker line: a standalone
/// marker, or an opener prefixed by an ATX heading on its own line
/// (`## Queue: Main <!-- agent:run id="main" -->`) under
/// the shared [`agent_doc_element::element::component_heading_prefix_matches_tag`]
/// rule, so a stale buffer tombstoning a heading-prefixed opener reads as a
/// marker removal too.
fn is_component_marker_line(line: &str) -> bool {
    if !line.ends_with("-->") {
        return false;
    }
    if line.starts_with("<!-- agent:") || line.starts_with("<!-- /agent:") {
        return true;
    }
    let Some(start) = line.find("<!--") else {
        return false;
    };
    line[start + 4..]
        .split_whitespace()
        .next()
        .is_some_and(|tag| {
            agent_doc_element::element::component_heading_prefix_matches_tag(&line[..start], tag)
        })
}

/// `#componentownclose`: whether an editor edit from `before` to `after`
/// **removed** a component marker and broke the pairing. Returns the
/// [`agent_doc_element::element::structural_corruption_reason`] of `after`
/// (a `parse_error: ...`) when it did, `None` otherwise.
///
/// The one predicate both editor paths share: the live relay fence (a replica
/// update) and the editor-op path (`#componentownclose`, a captured op
/// burst that carries only offsets and lengths), so the two can never disagree
/// about which edit warns the operator.
///
/// - Only component *parse* failures count (unclosed / mismatched / unmatched
///   markers). Duplicate boundaries and duplicate singletons have their own
///   repair paths and can be a legitimate transient state during closeout.
/// - `before` must have been structurally sound: an edit to an already broken
///   document did not break it.
/// - `#typingfencerevert` / `#markerlineedit` (GH #239): only a deleted marker
///   line counts. An edit that kept every marker and still fails to parse is
///   operator text in progress (a half-typed code fence, a retyped name).
pub fn edit_removed_component_marker(before: &str, after: &str) -> Option<String> {
    // `#keystrokeproportional`: the answer is `Some` only when a marker line of
    // `before` is lost, and every line outside the changed range is carried into
    // `after` byte for byte. An edit whose changed lines hold no marker line
    // therefore cannot remove one; deciding that costs a prefix/suffix compare
    // instead of two whole-document structural parses per keystroke.
    if !changed_lines_hold_component_marker(before, after) {
        return None;
    }
    let reason = agent_doc_element::element::structural_corruption_reason(after)
        .filter(|reason| reason.starts_with("parse_error:"))?;
    if agent_doc_element::element::structural_corruption_reason(before).is_some() {
        return None;
    }
    update_removed_component_marker(before, after).then_some(reason)
}

/// `#keystrokeproportional`: whether the whole lines of `before` that the edit
/// to `after` touched hold a component marker line (as counted by
/// [`update_removed_component_marker`]).
///
/// The changed range is the span between the longest common byte prefix and
/// suffix, widened to whole lines. Every line of `before` entirely outside that
/// range is also a line of `after`, so a marker line there is never lost.
fn changed_lines_hold_component_marker(before: &str, after: &str) -> bool {
    let (before_bytes, after_bytes) = (before.as_bytes(), after.as_bytes());
    let shorter = before_bytes.len().min(after_bytes.len());
    let prefix = before_bytes
        .iter()
        .zip(after_bytes)
        .take_while(|(left, right)| left == right)
        .count();
    if prefix == before_bytes.len() && prefix == after_bytes.len() {
        return false;
    }
    let suffix = before_bytes[prefix..]
        .iter()
        .rev()
        .zip(after_bytes[prefix..].iter().rev())
        .take(shorter - prefix)
        .take_while(|(left, right)| left == right)
        .count();
    let changed_end = before_bytes.len() - suffix;
    let line_start = before_bytes[..prefix]
        .iter()
        .rposition(|&byte| byte == b'\n')
        .map_or(0, |newline| newline + 1);
    let line_end = before_bytes[changed_end..]
        .iter()
        .position(|&byte| byte == b'\n')
        .map_or(before_bytes.len(), |newline| changed_end + newline);
    // Both ends sit on a line boundary (or the text's ends), so they are char
    // boundaries of `before`.
    before[line_start..line_end]
        .lines()
        .any(|line| is_component_marker_line(line.trim()))
}

/// `#typingfencerevert` / `#markerlineedit` (GH #239): whether merging an editor
/// update **deleted** a component marker line, as opposed to editing characters
/// inside one.
///
/// A stale or truncated buffer tombstones whole marker lines. An operator
/// retyping a component name, adding an attribute, or slipping a key inside
/// `<!--` changes characters inside a marker line that otherwise stays put —
/// operator text, the same as a half-typed code fence. Both leave the document
/// transiently unparseable, so the parse error alone cannot tell them apart;
/// re-counting marker lines by raw text cannot either, because a marker changed
/// in place no longer matches its old text and reads as lost.
///
/// The discriminator is what the update DELETED:
///
/// 1. Markers are counted by raw line text, deliberately blind to code fences (a
///    fence the operator is still typing hides markers from the parser but
///    deletes none of them). No marker line lost by count -> not a removal.
/// 2. Otherwise the change is located with a line diff (identical lines are
///    exact anchors), and each changed hunk that contains a lost marker line is
///    diffed by character. The marker line was **removed** when the hunk deletes
///    it with no replacement lines, or when no contiguous run of at least
///    [`MARKER_EDIT_ANCHOR_CHARS`] of its non-whitespace characters survives the
///    hunk's character diff. A marker line that keeps such a run of its own
///    characters was **edited in place** and is operator text.
///
/// Deleting every character of a marker line (selecting the whole line and
/// typing over it) still reads as a removal; that edit is indistinguishable from
/// a stale buffer tombstoning the marker.
fn update_removed_component_marker(before: &str, after: &str) -> bool {
    use similar::{Algorithm, DiffTag, capture_diff_deadline, capture_diff_slices};

    fn marker_counts(doc: &str) -> std::collections::HashMap<&str, usize> {
        let mut counts = std::collections::HashMap::new();
        for line in doc.lines() {
            let line = line.trim();
            if is_component_marker_line(line) {
                *counts.entry(line).or_insert(0) += 1;
            }
        }
        counts
    }
    let after_counts = marker_counts(after);
    let lost: std::collections::HashSet<&str> = marker_counts(before)
        .into_iter()
        .filter(|(marker, count)| after_counts.get(marker).copied().unwrap_or(0) < *count)
        .map(|(marker, _)| marker)
        .collect();
    if lost.is_empty() {
        return false;
    }

    let before_lines: Vec<&str> = before.split_inclusive('\n').collect();
    let after_lines: Vec<&str> = after.split_inclusive('\n').collect();
    // Peel the identical head and tail so Myers only sees the changed region.
    let mut head = 0usize;
    while head < before_lines.len().min(after_lines.len())
        && before_lines[head] == after_lines[head]
    {
        head += 1;
    }
    let mut tail = 0usize;
    while tail < before_lines.len() - head
        && tail < after_lines.len() - head
        && before_lines[before_lines.len() - 1 - tail] == after_lines[after_lines.len() - 1 - tail]
    {
        tail += 1;
    }
    let before_middle = &before_lines[head..before_lines.len() - tail];
    let after_middle = &after_lines[head..after_lines.len() - tail];

    // Merge adjacent non-equal line ops (Myers emits Delete then Insert for a
    // replacement) into one hunk.
    let mut hunks: Vec<(std::ops::Range<usize>, std::ops::Range<usize>)> = Vec::new();
    for op in capture_diff_slices(Algorithm::Myers, before_middle, after_middle) {
        if op.tag() == DiffTag::Equal {
            continue;
        }
        let (old, new) = (op.old_range(), op.new_range());
        match hunks.last_mut() {
            Some((prev_old, prev_new))
                if prev_old.end == old.start && prev_new.end == new.start =>
            {
                prev_old.end = old.end;
                prev_new.end = new.end;
            }
            _ => hunks.push((old, new)),
        }
    }

    for (old, new) in hunks {
        let old_lines = &before_middle[old];
        let has_lost_marker = old_lines.iter().any(|line| lost.contains(line.trim()));
        if !has_lost_marker {
            continue;
        }
        if new.is_empty() {
            // Whole lines deleted with nothing in their place.
            return true;
        }
        let old_chars: Vec<char> = old_lines.concat().chars().collect();
        let new_chars: Vec<char> = after_middle[new].concat().chars().collect();
        let kept_runs: Vec<std::ops::Range<usize>> = capture_diff_deadline(
            Algorithm::Myers,
            &old_chars,
            0..old_chars.len(),
            &new_chars,
            0..new_chars.len(),
            Some(std::time::Instant::now() + MARKER_EDIT_DIFF_DEADLINE),
        )
        .into_iter()
        .filter(|op| op.tag() == DiffTag::Equal)
        .map(|op| op.old_range())
        .collect();
        let mut line_start = 0usize;
        for line in old_lines {
            let line_end = line_start + line.chars().count();
            if lost.contains(line.trim()) {
                let survived = kept_runs.iter().any(|run| {
                    let start = run.start.max(line_start);
                    let end = run.end.min(line_end);
                    end > start
                        && old_chars[start..end]
                            .iter()
                            .filter(|ch| !ch.is_whitespace())
                            .count()
                            >= MARKER_EDIT_ANCHOR_CHARS
                });
                if !survived {
                    return true;
                }
            }
            line_start = line_end;
        }
    }
    false
}

/// Relay a **raw encoded yrs update** from an editor replica through the
/// document's per-document hub: integrate it into the canonical replica and fan
/// the missing delta out to every OTHER live replica's hub-side mirror
/// (`#crdtauth5`, plan phase 5), authority-gated.
///
/// - [`CrdtAuthority::GitAuthoritative`] (**Detached**): refused — `Ok(None)`,
///   no hub allocated. The headless path never fans deltas.
/// - [`CrdtAuthority::MultiReplica`] (**EditorAttached**): applies the editor's
///   op, integrates canonical, broadcasts, and returns the [`FanOut`] (per-target
///   delta + canonical text length) so the IPC handler can relay the delta back
///   out over the socket to the peers' FFI nodes.
///
/// Per-document isolation is structural: the update only ever reaches THIS
/// document's hub (keyed by [`agent_doc_fs::document_state_hash`]) — `#xdocsuper1/3`.
/// Whether `identity` names an `editor-lsp` bridge replica
/// (`<kind>-lsp:<pid>:<hash>`, `BridgeEditorKind::identity_prefix`).
pub fn bridge_replica_identity(identity: &str) -> bool {
    identity.split_once(':').is_some_and(|(prefix, _)| {
        prefix.ends_with("-lsp")
            && agent_doc_document_realtime::editor_contract::BridgeEditorKind::from_request_source(
                prefix,
            )
            .is_some()
    })
}

/// An update of a bridge replica that the hub does not hold, or whose updates
/// it fences. It was not applied, and the hub was not changed.
#[derive(Debug)]
struct UnrelayableBridgeUpdate;

impl std::fmt::Display for UnrelayableBridgeUpdate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the relay holds no current membership for this bridge replica")
    }
}

impl std::error::Error for UnrelayableBridgeUpdate {}

fn log_bridge_update_refused(file: &Path, identity: &str, client_id: u64, update_bytes: usize) {
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "crdt_replica_update_refused_unknown_bridge_member file={} authority=multi_replica client_id={client_id} identity={identity} update_bytes={update_bytes} recovery=bridge_reregister_from_visible_buffer",
            file.display(),
        ),
    );
}

pub fn relay_replica_update_for_file(
    file: &Path,
    identity: &str,
    update: &[u8],
) -> Result<Option<FanOut>> {
    let authority = authority_for_file(&file.display().to_string());
    if !authority.editor_attached() {
        return Ok(None);
    }
    let client_id = mint_client_id(identity);
    let document_hash = agent_doc_fs::document_state_hash(file)?;
    // A replica update is untrusted wire state. Validate its immutable origin
    // graph before entering `CrdtRelayHub::relay_update`, which otherwise calls
    // `TextCrdt::apply_delta` while holding the per-document hub mutex. A
    // self-origin edge from a retained editor generation used to make text
    // materialization loop forever, pin one CPU, and make unrelated controller
    // RPCs time out behind that mutex. Keep canonical unchanged and turn the
    // invalid member back into a canonical projection consumer.
    if let Err(error) = agent_doc_merge::crdt_sync::decode_update_ops(update) {
        let (canonical_len, projection_queued) =
            with_hub_seeded_from_file(file, |hub| -> Result<_> {
                let projection_queued = if hub.is_registered(client_id) {
                    hub.require_canonical_projection(client_id);
                    hub.ensure_canonical_projection_receipt(client_id)?
                } else {
                    false
                };
                Ok((hub.canonical_text().chars().count(), projection_queued))
            })??;
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "crdt_replica_update_invalid_graph_rejected file={} authority=multi_replica client_id={} update_bytes={} projection_queued={} error={error:#}",
                file.display(),
                client_id,
                update.len(),
                projection_queued,
            ),
        );
        if projection_queued
            && let Err(err) =
                signal_crdt_replica_event(file, CrdtReplicaEventReason::CanonicalProjection, 0)
        {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "crdt_replica_event_signal_failed file={} reason=invalid_graph_canonical_projection error={err}",
                    file.display(),
                ),
            );
        }
        return Ok(Some(FanOut {
            origin: client_id,
            update: Vec::new(),
            targets: Vec::new(),
            canonical_len,
        }));
    }
    // `editors/EDITOR-API.md` section 3.4: a bridge (`<kind>-lsp:` identity)
    // registers synchronously before it publishes, so an update from a bridge
    // member this hub does not hold means this controller generation lost the
    // membership (a relaunch). Refuse it, unapplied, as a lost membership: the
    // bridge re-registers from its visible buffer and rolls the operator text
    // forward. Reattaching and quarantining it, the path for a native editor
    // whose registration is still in flight, drops that text and re-bootstraps
    // canonical over the buffer.
    let bridge = bridge_replica_identity(identity);
    if bridge && !with_hub_seeded_from_file(file, |hub| hub.is_registered(client_id))? {
        log_bridge_update_refused(file, identity, client_id, update.len());
        return Ok(None);
    }
    if !logical_replica_generation_is_current(&document_hash, identity, client_id)? {
        let canonical_len =
            with_hub_seeded_from_file(file, |hub| hub.canonical_text().chars().count())?;
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "crdt_replica_stale_generation_ignored file={} authority=multi_replica client_id={} logical_identity={} canonical_len={} recovery=fence_retired_forwarder",
                file.display(),
                client_id,
                logical_replica_identity(identity),
                canonical_len,
            ),
        );
        return Ok(Some(FanOut {
            origin: client_id,
            update: Vec::new(),
            targets: Vec::new(),
            canonical_len,
        }));
    }
    let retired_history =
        with_hub_seeded_from_file(file, |hub| hub.member_lineage_retired(client_id))?;
    // A replacement controller may receive an incremental update before the
    // editor's registration event reaches the reactive relay projection.
    // Reattach the live member but quarantine that unproven update. The normal
    // controller-to-editor canonical projection repairs the consumer; the stale
    // editor baseline is never adopted as whole-document authority.
    let mut reseed_structure = RetainedReseedStructure::Unchanged;
    let mut live_structure = LiveComponentStructure::Unchanged;
    let relayed = with_hub_seeded_from_file(file, |hub| -> Result<_> {
        let retained_reseed_was_pending = hub.retained_replica_reseed_pending();
        let structure_was_fenced = hub.component_structure_fenced();
        let registered = hub.is_registered(client_id);
        let decision = decide_cold_start_replica_update(
            registered,
            hub.controller_projection_established(),
            hub.replica_updates_fenced(client_id),
            !registered && relay_holds_only_disk_rung(hub, file),
        );
        // `#q-a1916b38ef89`: a bridge's update is applied or refused, never
        // quarantined. The member can leave between the check above and this
        // lock, when a request the bridge gave up on runs late.
        if bridge && decision != ColdStartReplicaUpdateDecision::Relay {
            return Err(anyhow::Error::new(UnrelayableBridgeUpdate));
        }
        // #replica-structure-guard: capture the clean pre-update canonical so a
        // connected editor buffer whose merged result structurally breaks the
        // canonical (e.g. deleting a component close marker) is detected
        // before that text can become authoritative.
        let before_text = hub.canonical_text();
        let (packet, reattached, canonical_projection_pending, editor_reseed_requested) =
            match decision {
                ColdStartReplicaUpdateDecision::Relay => (
                    Some(hub.relay_update(client_id, update)?),
                    false,
                    false,
                    false,
                ),
                ColdStartReplicaUpdateDecision::ReprojectCanonical => {
                    if !registered {
                        hub.register(client_id)?;
                    }
                    hub.establish_controller_projection();
                    // The member's lineage is unproven against this relay: fence
                    // its updates until the canonical projection is received.
                    hub.require_canonical_projection(client_id);
                    hub.ensure_canonical_projection_receipt(client_id)?;
                    (None, !registered, true, false)
                }
                // Leave the relay untouched: no membership, no established
                // projection, nothing queued over the editor's buffer.
                ColdStartReplicaUpdateDecision::RequestEditorReseed => (None, false, false, true),
            };
        let mut markers_removed = None;
        // `#reconcilesyntheticbase`: a region-scoped restore rides the normal
        // delta in `packet.update` and names `origin` among its targets, so the
        // editor that produced the update converges from that delta like any
        // peer. It deliberately does NOT force a whole-document canonical
        // projection: overwriting that editor's buffer is the same wholesale
        // reset — for one member instead of all of them — that the narrow
        // repair exists to avoid.
        let isolation_regions_restored = packet
            .as_ref()
            .is_some_and(|packet| packet.component_isolation_reconciled);
        // `#queuelineclobber`: the region-scoped repair refused to publish a
        // result that would have dropped text this member just typed, so the
        // raw union was published instead. Surface it: the member's characters
        // landed outside the component it was editing and the only repair
        // available would delete them, so this is the record that a real
        // cross-component materialization happened (`#reconcilesyntheticbase`).
        let isolation_refused_lossy = packet
            .as_ref()
            .is_some_and(|packet| packet.component_isolation_refused_lossy);
        if packet.is_some() {
            let after_text = hub.canonical_text();
            // Narrow to component *parse* failures (unclosed / mismatched /
            // unmatched markers) — the structural break a stale or truncated
            // editor buffer introduces and that no later normalization can
            // repair. Duplicate boundaries and duplicate singletons are
            // deliberately excluded: those have dedicated repair paths
            // (preflight boundary dedup, response-cell singleton repair) and
            // can be a legitimate transient canonical state during closeout.
            if let Some(reason) = edit_removed_component_marker(&before_text, &after_text) {
                // `#componentownclose` (live path): the update removed a
                // component marker and broke the pairing. The editor buffer is
                // operator-visible text and stays authoritative, so nothing is
                // restored over it and nothing is pushed back to the editor:
                // restoring `before_text` here is what reverted operator text.
                // Instead the hub fences the canonical. It keeps the operator's
                // ops, but it is not current text and does not pass the commit
                // barrier, so the last valid revision stays the persisted and
                // committed one. The first op that repairs the markers releases
                // the fence and is adopted normally.
                hub.fence_component_structure();
                markers_removed = Some(reason);
            }
        }
        live_structure = LiveComponentStructure::observe(structure_was_fenced, hub);
        // A retained editor reseed is allowed to restore operator text, but its
        // document cut is not authority for durable queue-attempt state. Repair
        // the just-materialized canonical before any consumer can observe the
        // handoff as complete. This is intentionally limited to the one
        // pending->settled edge, not every editor keystroke.
        reseed_structure = RetainedReseedStructure::observe(retained_reseed_was_pending, hub);
        log_empty_retained_reseed_held(file, retained_reseed_was_pending, hub);
        let queue_attempt_projection =
            if retained_reseed_was_pending && !hub.retained_replica_reseed_pending() {
                reconcile_settled_retained_reseed_on_hub(file, hub)?
            } else {
                (false, 0)
            };
        // A single retained editor can accumulate megabytes of tombstones while
        // its visible document stays tiny. Once this update is visible to every
        // live member, rotate that history through the same replace-capable epoch
        // fence used by Compact Exchange. The pending re-bootstrap makes the
        // editor persist the compact frontier, so later controller recycles do
        // not require the old multi-megabyte resume suffix again (#336).
        //
        // The state size is measured only when the
        // size check needs it (`encoded_state_len_exceeds`) or a deferral is
        // reported. A deferred compaction leaves the state unchanged, so the
        // size read after it is the size the check saw.
        let automatic_history_was_requested = hub.automatic_history_compaction_requested();
        let automatic_text_bytes = hub.canonical_text_snapshot().as_str().len();
        let automatic_limit_bytes = automatic_history_compaction_limit(automatic_text_bytes);
        let automatic_history_compaction = if packet.is_some() {
            hub.compact_oversized_history()?
        } else {
            None
        };
        let automatic_history_compaction_deferred = (packet.is_some()
            && automatic_history_compaction.is_none()
            && !automatic_history_was_requested
            && hub.automatic_history_compaction_requested())
        .then(|| {
            (
                hub.canonical_encoded_state().len(),
                automatic_text_bytes,
                automatic_limit_bytes,
            )
        });
        Ok((
            packet,
            reattached,
            canonical_projection_pending,
            editor_reseed_requested,
            markers_removed,
            isolation_refused_lossy,
            isolation_regions_restored,
            queue_attempt_projection,
            automatic_history_compaction,
            automatic_history_compaction_deferred,
        ))
    })?;
    // `#q-2ee6b28990cc`: the hub restated an edit from a history a text
    // rebuild retired, or refused it whole. A refusal is answered like a lost
    // membership: the editor registers again from its visible buffer, which
    // still shows the edit, and rolls it forward.
    if retired_history {
        let refused = relayed
            .as_ref()
            .is_err_and(|error| error.is::<RetiredHistoryEdit>());
        if refused || relayed.is_ok() {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "crdt_replica_update_from_retired_history file={} authority=multi_replica client_id={} update_bytes={} {} (#q-2ee6b28990cc)",
                    file.display(),
                    client_id,
                    update.len(),
                    if refused {
                        "outcome=refused recovery=reregister_from_visible_buffer"
                    } else {
                        "outcome=restated"
                    },
                ),
            );
        }
        if refused {
            return Ok(None);
        }
    }
    if relayed
        .as_ref()
        .is_err_and(|error| error.is::<UnrelayableBridgeUpdate>())
    {
        log_bridge_update_refused(file, identity, client_id, update.len());
        return Ok(None);
    }
    let (
        packet,
        reattached,
        canonical_projection_pending,
        editor_reseed_requested,
        markers_removed,
        isolation_refused_lossy,
        isolation_regions_restored,
        queue_attempt_projection,
        automatic_history_compaction,
        automatic_history_compaction_deferred,
    ) = relayed?;
    if editor_reseed_requested {
        // `#editorauth3`: the editor authority ladder. The relay holds only the
        // disk rung, so the editor that sent this frame is the authority. Its
        // re-registration with a retained frontier reseeds the relay from the
        // editor (`crdt_replica_register_retained_reseed`); projecting disk over
        // it is the api.md 2026-09-29 rollback.
        let signal =
            signal_crdt_replica_event(file, CrdtReplicaEventReason::EditorReplicaReregister, 0)
                .map_or_else(|err| format!("failed:{err}"), |()| "requested".to_string());
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "crdt_replica_update_editor_reseed_requested file={} authority=multi_replica client_id={} update_bytes={} reregister={} recovery=editor_authority_ladder",
                file.display(),
                client_id,
                update.len(),
                signal,
            ),
        );
        return Ok(Some(FanOut {
            origin: client_id,
            update: Vec::new(),
            targets: Vec::new(),
            canonical_len: with_hub_seeded_from_file(file, |hub| {
                hub.canonical_text().chars().count()
            })?,
        }));
    }
    reseed_structure.surface(file, "replica_update");
    live_structure.surface(file, "replica_update");
    if isolation_regions_restored {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "crdt_component_isolation_regions_restored file={} authority=multi_replica client_id={} reason=member_ops_materialized_outside_edited_component recovery=region_scoped_delta_fanout",
                file.display(),
                client_id,
            ),
        );
    }
    if isolation_refused_lossy {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "crdt_component_isolation_reconcile_refused file={} authority=multi_replica client_id={} reason=member_insertion_would_be_lost recovery=raw_union_published_operator_text_preserved",
                file.display(),
                client_id,
            ),
        );
    }
    if let Some(reason) = markers_removed {
        // `#componentownclose`: the edit itself is recorded once per
        // introduction; the editor diagnostic (`live_structure.surface` above)
        // names the markers and the repair.
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "{} file={} authority=multi_replica client_id={} reason={} recovery=editor_text_kept canonical_adoption=refused commit=refused #componentownclose",
                LIVE_STRUCTURE_FENCED_EVENT,
                file.display(),
                client_id,
                reason.split_whitespace().collect::<Vec<_>>().join("_"),
            ),
        );
    }
    // An editor update proves the doc is open → keep the reactive open-docs authority
    // truthful (also re-seeds it after a recycle-driven phantom-heal reattach).
    mark_editor_open_docs_open(file);
    // Re-seed the legacy process-exit watcher only if not already attached
    // (recovers after a recycle/stale-exit without a per-update durable-state read).
    reseed_editor_attach_if_needed(file);
    if reattached {
        // The normal register RPC records identity metadata. Preserve the same
        // invariant when an update is the first event after controller recycle;
        // otherwise a later IDE restart could leave this auto-healed member
        // invisible to dead-process pruning.
        let document_hash = agent_doc_fs::document_state_hash(file)?;
        let dead_client_ids = dead_editor_replica_ids(
            &document_hash,
            agent_doc_reliable_sync_io::process_pid_is_live,
        )?;
        if !dead_client_ids.is_empty() {
            with_existing_hub(file, |hub| {
                for dead_client_id in &dead_client_ids {
                    hub.deregister(*dead_client_id);
                }
            })?;
        }
        record_replica_identity(&document_hash, client_id, identity, &dead_client_ids)?;
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "crdt_replica_reattach_on_update file={} authority=multi_replica client_id={} recovery=lazy_canonical_projection dead_members_pruned={}",
                file.display(),
                client_id,
                dead_client_ids.len(),
            ),
        );
    }
    if canonical_projection_pending {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "crdt_replica_update_quarantined file={} authority=multi_replica client_id={} recovery=lazy_canonical_projection",
                file.display(),
                client_id,
            ),
        );
        if let Err(err) =
            signal_crdt_replica_event(file, CrdtReplicaEventReason::CanonicalProjection, 0)
        {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "crdt_replica_event_signal_failed file={} reason=canonical_projection error={err}",
                    file.display(),
                ),
            );
        }
    }
    if queue_attempt_projection.0
        && let Err(err) = signal_crdt_replica_event(
            file,
            CrdtReplicaEventReason::CanonicalProjection,
            queue_attempt_projection.1,
        )
    {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "crdt_replica_event_signal_failed file={} reason=handoff_queue_attempt_projection error={err}",
                file.display(),
            ),
        );
    }
    if let Some(compaction) = automatic_history_compaction {
        let signal =
            signal_crdt_replica_event(file, CrdtReplicaEventReason::CanonicalProjection, 0)
                .map_or_else(|err| format!("failed:{err}"), |()| "requested".to_string());
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "crdt_history_auto_compacted file={} authority=multi_replica client_id={} before_bytes={} after_bytes={} text_bytes={} limit_bytes={} rebootstrap={} recovery=fresh_epoch",
                file.display(),
                client_id,
                compaction.before_bytes,
                compaction.after_bytes,
                compaction.text_bytes,
                compaction.limit_bytes,
                signal,
            ),
        );
    }
    if let Some((before_bytes, text_bytes, limit_bytes)) = automatic_history_compaction_deferred {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "crdt_history_auto_compaction_deferred file={} authority=multi_replica client_id={} before_bytes={} text_bytes={} limit_bytes={} gate=visible_delivery_projected_false recovery=retained_until_visible_projection",
                file.display(),
                client_id,
                before_bytes,
                text_bytes,
                limit_bytes,
            ),
        );
    }
    let canonical_len =
        with_hub_seeded_from_file(file, |hub| hub.canonical_text().chars().count())?;
    let (origin, update, targets) = packet
        .map(|packet| (packet.origin, packet.update, packet.targets))
        .unwrap_or_else(|| (client_id, Vec::new(), Vec::new()));
    if !targets.is_empty()
        && !update.is_empty()
        && let Err(err) =
            signal_crdt_replica_event(file, CrdtReplicaEventReason::Fanout, targets.len())
    {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "crdt_replica_event_signal_failed file={} reason=fanout error={err}",
                file.display(),
            ),
        );
    }
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "crdt_replica_fanout file={} authority=multi_replica origin={} targets={} update_bytes={} canonical_len={}",
            file.display(),
            origin,
            targets.len(),
            update.len(),
            canonical_len,
        ),
    );
    Ok(Some(FanOut {
        origin,
        update,
        targets,
        canonical_len,
    }))
}

/// Apply a CP-authored full-document update through the CRDT relay.
///
/// This is the controller→editor direction for recovered/finalized writes. It
/// refuses to create a relay hub from disk while an editor is attached, and it
/// only mutates the canonical replica when the caller's `expected_current`
/// byte-matches the current CP canonical text after the live-editor commit
/// barrier has flushed inbound editor ops. That baseline check is the guard that
/// keeps unsaved editor-buffer changes from being overwritten by a stale binary
/// recovery response.
/// `#attachauthorattribution`: apply a write agent-doc itself authored, recorded
/// in the hub's binary-authored run and its durable copy.
fn apply_binary_authored_on_hub(
    hub: &mut RelayHub,
    file: &Path,
    expected_current: &str,
    content: &str,
    scope: Option<&agent_doc_element::ComponentWriteScope>,
    source: &str,
) -> Result<agent_doc_document_realtime::crdt_relay::BroadcastPacket> {
    binary_write_attribution::seed_hub(file, hub);
    let packet =
        hub.apply_binary_authored_replace_scoped(expected_current, content, scope, source)?;
    binary_write_attribution::persist_hub(file, hub);
    Ok(packet)
}

/// One CP write's compare-and-swap target and its author label.
#[derive(Clone, Copy)]
struct CpHubWrite<'a> {
    expected_current: &'a str,
    content: &'a str,
    scope: Option<&'a agent_doc_element::ComponentWriteScope>,
    source: &'a str,
}

/// Apply a CP full-document replace against an already-resolved relay `hub`.
///
/// Shared by the first-attempt and durable-projection-recovery paths of
/// [`apply_cp_write_for_file`] so both enforce the identical commit-barrier and
/// `expected_current` baseline guards. Fails closed (`retry_crdt_merge`) when the
/// hub canonical diverges from `expected_current`, so recovering a hub from the
/// durable projection can never overwrite unsaved editor state that the caller
/// did not compact against.
fn apply_cp_write_on_hub(
    hub: &mut RelayHub,
    file: &Path,
    authority: CrdtAuthority,
    write: CpHubWrite<'_>,
    require_zero_live_replicas: bool,
) -> Result<CpRelayWrite> {
    let CpHubWrite {
        expected_current,
        content,
        scope,
        source,
    } = write;
    if require_zero_live_replicas && hub.live_count() != 0 {
        anyhow::bail!(
            "CP relay write refused for {}: coordinated_detach_lost live_replicas={}",
            file.display(),
            hub.live_count(),
        );
    }
    let ready = hub.commit_barrier_under_authority(authority)?;
    if !ready {
        anyhow::bail!(
            "CP relay write refused for {}: editor_sync_pending; disk is a non-authoritative projection",
            file.display()
        );
    }
    let canonical = hub.canonical_text();
    let before_hash = agent_doc_hash::content_hash(&canonical);
    if canonical == content {
        // A retained transition can re-evaluate after its first publication
        // but before the editor ACK advances. Its CAS baseline is then stale
        // even though the requested target is already canonical. Treat that
        // exact target as an idempotent fixed point; delivery convergence is
        // still reported from the existing frontier below, so this cannot
        // manufacture an ACK or hide an unrelated concurrent edit.
        //
        // The exact target can also have arrived through a retained editor's
        // durable document-op frontier before this binary-owned CP Effect ran.
        // No CRDT mutation is needed in that ordering, but the Effect's exact
        // expected-cut -> target derivation is still authoritative provenance.
        // Record it now so a later registration can prove that adopting this
        // canonical over the expected editor cut loses no operator text.
        binary_write_attribution::seed_hub(file, hub);
        if hub.attest_binary_authored_target(expected_current, content, source)? {
            binary_write_attribution::persist_hub(file, hub);
        }
        return Ok(CpRelayWrite {
            applied: false,
            content_len: content.len(),
            content_hash: before_hash,
            update_bytes: 0,
            targets: 0,
            live_editors: hub.live_count(),
            delivery_converged: hub.delivery_converged(),
        });
    }
    if canonical != expected_current {
        anyhow::bail!(
            "CP relay write refused for {}: expected_hash={} current_hash={} recovery=retry_crdt_merge",
            file.display(),
            agent_doc_hash::content_hash(expected_current),
            agent_doc_hash::content_hash(&canonical)
        );
    }
    // `#attachauthorattribution`: every CP write is agent-doc's own op, so the
    // hub records it in its binary-authored write run.
    let packet = apply_binary_authored_on_hub(hub, file, expected_current, content, scope, source)?;
    // `#cpwritecomponentscoped`: the ops log is the only place a scoped write is
    // distinguishable from an unscoped one after the fact, and `unresolvable` is
    // the signal worth chasing — a steady-state CP write that names components it
    // cannot resolve is declaring the wrong scope.
    if let Some(scope) = scope {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "crdt_cp_write_component_scope file={} outcome={} components=[{}]",
                file.display(),
                match packet.component_scope {
                    agent_doc_document_realtime::crdt_relay::ComponentScopeOutcome::Enforced =>
                        "enforced",
                    agent_doc_document_realtime::crdt_relay::ComponentScopeOutcome::Unresolvable =>
                        "unresolvable",
                    agent_doc_document_realtime::crdt_relay::ComponentScopeOutcome::NotRequested =>
                        "not_requested",
                },
                scope
                    .components()
                    .iter()
                    .map(|component| format!("{}:{}", component.name, component.occurrence))
                    .collect::<Vec<_>>()
                    .join(","),
            ),
        );
    }
    let targets = packet.targets.len();
    Ok(CpRelayWrite {
        applied: true,
        content_len: content.len(),
        content_hash: agent_doc_hash::content_hash(content),
        update_bytes: packet.update.len(),
        targets,
        live_editors: hub.live_count(),
        // If canonical content advanced while a durable editor owner has no
        // registered replica, nobody has observed that frontier yet.
        delivery_converged: hub.delivery_converged() && targets > 0,
    })
}

/// `#responsecellweldguard` (GH #86 follow-up): the response-cell target is
/// binary-computed but, unlike every other canonical target, it was applied
/// without the semantic guard. A response that lands inside a tracked
/// component (`- [ ] [#id] push### Re: push ...`) was therefore accepted by the
/// write and only refused later by commit, stranding the cycle. Validate the
/// target here: a weld this write introduced is moved back into `exchange` by
/// the same byte-preserving repair `agent-doc repair` uses, and a weld the
/// repair cannot prove is refused with the canonical left unchanged. A weld
/// that predates this write is not this write's to judge, so it passes through
/// to the existing commit-side remedy.
fn guard_response_cell_target_against_tracked_weld(
    file: &Path,
    before: &str,
    mut outcome: agent_doc_merge::response_cell::ResponseCellAddOutcome,
) -> Result<agent_doc_merge::response_cell::ResponseCellAddOutcome> {
    use agent_doc_template::guard_no_conversation_content_inside_tracked_components as guard;
    if !outcome.applied || guard(&outcome.content).is_ok() || guard(before).is_err() {
        return Ok(outcome);
    }
    let repaired =
        agent_doc_template::repair_response_welded_inside_backlog_item(&outcome.content)?
            .filter(|repaired| guard(repaired).is_ok());
    let Some(repaired) = repaired else {
        anyhow::bail!(
            "response cell add refused for {}: the response target would embed binary conversation content inside a tracked component and the weld repair cannot prove a safe placement; canonical is unchanged",
            file.display()
        );
    };
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "crdt_response_cell_weld_repaired file={} cell_id={} welded_hash={} repaired_hash={} (#responsecellweldguard)",
            file.display(),
            outcome.cell_id,
            agent_doc_hash::content_hash(&outcome.content),
            agent_doc_hash::content_hash(&repaired),
        ),
    );
    outcome.content = repaired;
    Ok(outcome)
}

/// Land the turn's recap in the same canonical cut as its response
/// (`#agentrecap`). Returns whether the recap changed the document. A recap is
/// never worth a closeout, so a failure is logged and the response still lands.
fn apply_recap_to_outcome(
    file: &Path,
    outcome: &mut agent_doc_merge::response_cell::ResponseCellAddOutcome,
    recap: &str,
) -> bool {
    match agent_doc_element::recap::replace_recap_in_document(&outcome.content, recap) {
        Ok(content) if content != outcome.content => {
            outcome.content = content;
            true
        }
        Ok(_) => false,
        Err(err) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "crdt_recap_skipped file={} cell_id={} error={} (#agentrecap)",
                    file.display(),
                    outcome.cell_id,
                    format!("{err:#}").replace('\n', " | "),
                ),
            );
            false
        }
    }
}

fn apply_response_cell_on_hub(
    hub: &mut RelayHub,
    file: &Path,
    authority: CrdtAuthority,
    committed_content: Option<&str>,
    response: &str,
    recap: Option<&str>,
) -> Result<ResponseCellRelayWrite> {
    let ready = hub.commit_barrier_under_authority(authority)?;
    if !ready {
        anyhow::bail!(
            "response cell add refused for {}: editor_sync_pending",
            file.display()
        );
    }
    let canonical = hub.canonical_text();
    let normalized =
        agent_doc_element::element::repair_single_unmatched_duplicate_component_close(&canonical)
            .unwrap_or_else(|| canonical.clone());
    let repaired_scaffolding = normalized != canonical;
    let outcome = if let Some(committed_content) = committed_content {
        agent_doc_merge::response_cell::supersede_uncommitted_response_tail(
            &normalized,
            committed_content,
            response,
        )?
    } else {
        agent_doc_merge::response_cell::add_response_cell(&normalized, response)?
    };
    let mut outcome = guard_response_cell_target_against_tracked_weld(file, &normalized, outcome)?;
    let recap_applied =
        recap.is_some_and(|recap| apply_recap_to_outcome(file, &mut outcome, recap));
    let applied = repaired_scaffolding || outcome.applied || recap_applied;
    let (update_bytes, targets) = if applied {
        let packet = apply_binary_authored_on_hub(
            hub,
            file,
            &canonical,
            &outcome.content,
            None,
            "response_cell",
        )?;
        (packet.update.len(), packet.targets.len())
    } else {
        (0, 0)
    };
    Ok(ResponseCellRelayWrite {
        applied,
        cell_id: outcome.cell_id,
        content_hash: agent_doc_hash::content_hash(&outcome.content),
        content: outcome.content,
        update_bytes,
        targets,
        live_editors: hub.live_count(),
        delivery_converged: hub.delivery_converged(),
    })
}

/// Apply one idempotent assistant-response cell directly to the controller's
/// canonical CRDT document. The semantic operation is evaluated while the hub is
/// locked and after its inbound barrier, so concurrent operator text is part of
/// the apply-time canonical instead of a stale caller-provided baseline.
pub fn add_response_cell_for_file(
    file: &Path,
    committed_content: Option<&str>,
    response: &str,
    recap: Option<&str>,
    source: &str,
) -> Result<Option<ResponseCellRelayWrite>> {
    let authority = authority_for_file(&file.display().to_string());
    if !authority.editor_attached() {
        return Ok(None);
    }

    let Some(result) = with_existing_hub(file, |hub| {
        apply_response_cell_on_hub(hub, file, authority, committed_content, response, recap)
    })?
    else {
        // A durable projection can lag an attached editor that has not yet
        // re-registered after controller restart. Reconstructing the response
        // operation from that projection could drop live typing or document
        // components. Defer to the existing IPC retry path until the live
        // canonical relay model is present.
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "crdt_response_cell_add_deferred file={} source={} reason=missing_live_canonical_model recovery=wait_for_editor_replica",
                file.display(),
                source,
            ),
        );
        return Ok(None);
    };
    let result = result?;

    if result.targets > 0
        && result.update_bytes > 0
        && let Err(err) = signal_crdt_replica_event(
            file,
            CrdtReplicaEventReason::ResponseCellAdd,
            result.targets,
        )
    {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "crdt_replica_event_signal_failed file={} reason=response_cell_add error={err}",
                file.display()
            ),
        );
    }
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "{} file={} source={} cell_id={} applied={} content_hash={} update_bytes={} targets={} live_editors={} delivery_converged={}",
            OpsLogEvent::CrdtResponseCellAdd,
            file.display(),
            source,
            result.cell_id,
            result.applied,
            result.content_hash,
            result.update_bytes,
            result.targets,
            result.live_editors,
            result.delivery_converged,
        ),
    );
    Ok(Some(result))
}

fn apply_salient_response_on_hub(
    hub: &mut RelayHub,
    file: &Path,
    authority: CrdtAuthority,
    cycle_id: &str,
    body: &str,
) -> Result<ResponseCellRelayWrite> {
    let ready = hub.commit_barrier_under_authority(authority)?;
    if !ready {
        anyhow::bail!(
            "salient response upsert refused for {}: editor_sync_pending",
            file.display()
        );
    }
    let canonical = hub.canonical_text();
    let outcome = agent_doc_merge::salient_response::upsert_salient_response_node(
        &canonical, cycle_id, body,
    )?;
    let (update_bytes, targets) = if outcome.applied {
        let packet = apply_binary_authored_on_hub(
            hub,
            file,
            &canonical,
            &outcome.content,
            None,
            "salient_response",
        )?;
        (packet.update.len(), packet.targets.len())
    } else {
        (0, 0)
    };
    Ok(ResponseCellRelayWrite {
        applied: outcome.applied,
        cell_id: outcome.cell_id,
        content_hash: agent_doc_hash::content_hash(&outcome.content),
        content: outcome.content,
        update_bytes,
        targets,
        live_editors: hub.live_count(),
        delivery_converged: hub.delivery_converged(),
    })
}

/// Append or replace the one non-final salient response node for an open cycle.
/// The semantic operation is evaluated against the controller canonical under
/// the same inbound barrier as final response-cell insertion.
pub fn upsert_salient_response_for_file(
    file: &Path,
    cycle_id: &str,
    body: &str,
    source: &str,
) -> Result<Option<ResponseCellRelayWrite>> {
    let authority = authority_for_file(&file.display().to_string());
    if !authority.editor_attached() {
        return Ok(None);
    }
    let Some(result) = with_existing_hub(file, |hub| {
        apply_salient_response_on_hub(hub, file, authority, cycle_id, body)
    })?
    else {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "crdt_salient_response_upsert_deferred file={} source={} reason=missing_live_canonical_model recovery=wait_for_editor_replica",
                file.display(),
                source,
            ),
        );
        return Ok(None);
    };
    let result = result?;
    if result.targets > 0
        && result.update_bytes > 0
        && let Err(err) = signal_crdt_replica_event(
            file,
            CrdtReplicaEventReason::SalientResponseUpsert,
            result.targets,
        )
    {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "crdt_replica_event_signal_failed file={} reason=salient_response_upsert error={err}",
                file.display()
            ),
        );
    }
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "crdt_salient_response_upsert file={} source={} cell_id={} applied={} content_hash={} update_bytes={} targets={} live_editors={} delivery_converged={}",
            file.display(),
            source,
            result.cell_id,
            result.applied,
            result.content_hash,
            result.update_bytes,
            result.targets,
            result.live_editors,
            result.delivery_converged,
        ),
    );
    Ok(Some(result))
}

pub fn apply_cp_write_for_file(
    file: &Path,
    expected_current: &str,
    content: &str,
    source: &str,
) -> Result<Option<CpRelayWrite>> {
    apply_cp_write_for_file_scoped(file, expected_current, content, source, None)
}

/// Apply a CP write only while the controller canonical has no live replica.
///
/// Coordinated focused extraction keeps the editor endpoint registered while
/// temporarily removing its relay member. This fence is checked under the hub
/// lock, before the canonical CAS, so a raced reattach cannot receive a
/// half-committed cross-document transfer.
pub fn apply_detached_cp_write_for_file(
    file: &Path,
    expected_current: &str,
    content: &str,
    source: &str,
) -> Result<Option<CpRelayWrite>> {
    apply_cp_write_for_file_scoped_with_detach_fence(
        file,
        expected_current,
        content,
        source,
        None,
        true,
    )
}

/// [`apply_cp_write_for_file`] for a CP write that declared which components it
/// mutates (`#cpwritecomponentscoped`).
///
/// With a scope the relay diffs only those component bodies, so the write cannot
/// emit an edit for any other component; a target that moved text outside its own
/// scope is refused before anything reaches a replica.
pub fn apply_cp_write_for_file_scoped(
    file: &Path,
    expected_current: &str,
    content: &str,
    source: &str,
    scope: Option<&agent_doc_element::ComponentWriteScope>,
) -> Result<Option<CpRelayWrite>> {
    apply_cp_write_for_file_scoped_with_detach_fence(
        file,
        expected_current,
        content,
        source,
        scope,
        false,
    )
}

fn apply_cp_write_for_file_scoped_with_detach_fence(
    file: &Path,
    expected_current: &str,
    content: &str,
    source: &str,
    scope: Option<&agent_doc_element::ComponentWriteScope>,
    require_zero_live_replicas: bool,
) -> Result<Option<CpRelayWrite>> {
    let authority = authority_for_file(&file.display().to_string());
    if !authority.editor_attached() {
        return Ok(None);
    }
    // The document-op plane feeds the canonical independently of the transient
    // registered-replica count. A zero-live hub is therefore still a current CRDT
    // authority; demoting it to disk here would reintroduce the frozen-canonical
    // wedge this path used to work around. The CAS below remains the safety gate.
    // First attempt against an already-registered live relay hub. When the editor
    // is attached but this process has no registered replica (a transient gap after
    // a controller recycle / editor restart, or the FFI replica dropped), the hub
    // is absent and `with_existing_hub` returns `None`.
    let write = CpHubWrite {
        expected_current,
        content,
        scope,
        source,
    };
    let result = if let Some(result) = with_existing_hub(file, |hub| {
        apply_cp_write_on_hub(hub, file, authority, write, require_zero_live_replicas)
    })? {
        result
    } else {
        // Recover the hub from the durable `.yrs` projection before failing —
        // symmetric with the read path
        // ([`current_text_for_file_with_authority_recovering_projection`]). The
        // projection is the last-known relay canonical, not raw disk, so this does
        // not smuggle a non-authoritative disk image in: the `expected_current`
        // baseline check inside [`apply_cp_write_on_hub`] still fails closed with
        // `retry_crdt_merge` if the recovered canonical diverges from what the
        // caller compacted against. Without this, a compact/CP write hard-fails
        // the whole operation (observed: JB `Compact Exchange` →
        // `crdt_cp_write ... no registered replica yet`, #cpcwritemissingreplica).
        let hash = agent_doc_fs::document_state_hash(file)?;
        let recovered = recover_missing_hub_from_retained_projection(file, &hash)?;
        match if recovered {
            with_existing_hub(file, |hub| {
                apply_cp_write_on_hub(hub, file, authority, write, require_zero_live_replicas)
            })?
        } else {
            None
        } {
            Some(result) => {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "crdt_cp_write_recovered_missing_replica file={} source={} authority=multi_replica doc_hash={} recovery=retained_lazily_projection",
                        file.display(),
                        source,
                        hash,
                    ),
                );
                result
            }
            None => {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "crdt_cp_write_deferred file={} source={} authority=multi_replica reason=missing_relay_model recovered_projection={} recovery=observe_lazily_current_register_crdt",
                        file.display(),
                        source,
                        recovered,
                    ),
                );
                anyhow::bail!(
                    "CP relay write unavailable for {}; editor is the current authority but the CRDT relay has no registered replica yet",
                    file.display()
                );
            }
        }
    };
    let result = result?;
    if result.targets > 0 && result.update_bytes > 0 {
        if let Err(err) =
            signal_crdt_replica_event(file, CrdtReplicaEventReason::CpWrite, result.targets)
        {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "crdt_replica_event_signal_failed file={} reason=cp_write error={err}",
                    file.display(),
                ),
            );
        }
        // `#netadv3` F9: the wake above is one shot. Keep re-sending it until
        // the projection ACK makes the visible-delivery receipt true.
        schedule_pending_delivery_rewake(file);
    }
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "crdt_cp_write file={} source={} authority=multi_replica applied={} content_len={} content_hash={} update_bytes={} targets={} live_editors={} delivery_converged={}",
            file.display(),
            source,
            result.applied,
            result.content_len,
            result.content_hash,
            result.update_bytes,
            result.targets,
            result.live_editors,
            result.delivery_converged,
        ),
    );
    Ok(Some(result))
}

/// `#netadv3` F9: what the pending-delivery re-wake loop does next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingDeliveryRewake {
    /// Every live replica visibly projected the canonical cut (or this process
    /// hosts no hub for it any more): the wake was answered, stop.
    Stop,
    /// A live replica still owes its projection ACK: wake it again after the
    /// given delay.
    Rewake(std::time::Duration),
}

/// First re-wake delay; doubles per attempt up to [`PENDING_DELIVERY_REWAKE_MAX`].
pub const PENDING_DELIVERY_REWAKE_INITIAL: std::time::Duration =
    std::time::Duration::from_millis(250);
/// Cap on the re-wake delay.
pub const PENDING_DELIVERY_REWAKE_MAX: std::time::Duration = std::time::Duration::from_secs(30);

/// Pure policy for the re-wake loop (`formal/tla/VisibleDeliveryReceiptNet.tla`,
/// `ResendWake`; its `WakeOneShot` wedge is the shipped one-shot wake).
///
/// `projected` is the hub's strict receipt (`None` = no hub here); `found` is
/// how many live editor registrations the previous wake found. With no live
/// registration there is nothing to wake: re-registration owns that case, and
/// waking nobody forever would only spin.
pub fn pending_delivery_rewake_step(
    attempt: u32,
    projected: Option<bool>,
    found: usize,
) -> PendingDeliveryRewake {
    if projected != Some(false) || found == 0 {
        return PendingDeliveryRewake::Stop;
    }
    let delay = PENDING_DELIVERY_REWAKE_INITIAL
        .saturating_mul(1u32 << attempt.min(16))
        .min(PENDING_DELIVERY_REWAKE_MAX);
    PendingDeliveryRewake::Rewake(delay)
}

/// Documents with a re-wake loop running in this process (single flight).
static PENDING_DELIVERY_REWAKE_ACTIVE: std::sync::LazyLock<Mutex<HashSet<String>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashSet::new()));

/// Re-send the `deliver_crdt_remote` wake until the visible-delivery receipt
/// holds (`#netadv3` F9).
///
/// The wake is a hint ("pull now"), and the pull reads the CURRENT canonical,
/// so re-sending it is idempotent. Before this, one lost wake left the update
/// queued with no pull, no ACK and no streak charge unless a foreground waiter
/// happened to be parked on the barrier; an idle document stayed invisible
/// until the operator touched the editor. Only the process that serves the hub
/// runs the loop; the loop stops on the receipt, on the hub leaving this
/// process, or when no live registration remains to be woken.
fn schedule_pending_delivery_rewake(file: &Path) {
    if cfg!(test) || !process_serves_relay_hub() {
        return;
    }
    let Ok(key) = agent_doc_fs::document_state_hash(file) else {
        return;
    };
    if !PENDING_DELIVERY_REWAKE_ACTIVE.lock().insert(key.clone()) {
        return;
    }
    let file = file.to_path_buf();
    let spawned = std::thread::Builder::new()
        .name("agent-doc-crdt-rewake".to_string())
        .spawn({
            let key = key.clone();
            move || {
                let mut found = 1usize;
                let mut attempt = 0u32;
                loop {
                    let projected = with_existing_hub(&file, |hub| {
                        hub.visible_delivery_projected()
                    })
                    .ok()
                    .flatten();
                    match pending_delivery_rewake_step(attempt, projected, found) {
                        PendingDeliveryRewake::Stop => break,
                        PendingDeliveryRewake::Rewake(delay) => std::thread::sleep(delay),
                    }
                    // Re-check after the delay: the ACK usually lands first.
                    let projected = with_existing_hub(&file, |hub| {
                        hub.visible_delivery_projected()
                    })
                    .ok()
                    .flatten();
                    if projected != Some(false) {
                        break;
                    }
                    attempt = attempt.saturating_add(1);
                    found = match signal_crdt_replica_event_with_counts(
                        &file,
                        CrdtReplicaEventReason::CpWrite,
                        1,
                    ) {
                        Ok(outcome) => {
                            agent_doc_ops_log_io::log_op(
                                &file,
                                &format!(
                                    "crdt_replica_rewake file={} attempt={} found={} notified={} reason=visible_delivery_pending",
                                    file.display(),
                                    attempt,
                                    outcome.found,
                                    outcome.notified,
                                ),
                            );
                            outcome.found
                        }
                        // A failed send is exactly the loss this loop exists
                        // for; keep the previous count and try again.
                        Err(error) => {
                            agent_doc_ops_log_io::log_op(
                                &file,
                                &format!(
                                    "crdt_replica_rewake_failed file={} attempt={} error={error:#}",
                                    file.display(),
                                    attempt,
                                ),
                            );
                            found
                        }
                    };
                }
                PENDING_DELIVERY_REWAKE_ACTIVE.lock().remove(&key);
            }
        });
    if spawned.is_err() {
        PENDING_DELIVERY_REWAKE_ACTIVE.lock().remove(&key);
    }
}

/// Pull supervisor-to-editor updates queued for this replica. The returned
/// updates remain pending until [`observe_replica_projection_for_file`] proves
/// the editor's complete visible state covers them.
pub fn pull_replica_updates_for_file(file: &Path, identity: &str) -> Result<Option<ReplicaPull>> {
    let authority = authority_for_file(&file.display().to_string());
    if !authority.editor_attached() {
        return Ok(None);
    }
    let client_id = mint_client_id(identity);
    let Some(pull) = with_existing_hub(file, |hub| {
        // Another registration retired this member, such as one its client gave
        // up on that ran late. An error would leave the client nothing to act
        // on; a missing member registers again.
        if !hub.is_registered(client_id) {
            return Ok::<_, anyhow::Error>(Err("not_registered"));
        }
        // `#replicapositiondrift`: a member registered before the canonical
        // history was rebuilt from text still holds the retired history in its
        // editor replica, and every queued delta reuses that history's op ids
        // for different characters. Never hand it one; answer like a missing
        // member so the editor re-registers from its visible buffer.
        if hub.member_lineage_retired(client_id) {
            return Ok(Err("lineage_retired"));
        }
        let updates = hub.pending_updates(client_id)?;
        let delivery = hub
            .delivery_snapshot()
            .into_iter()
            .find(|entry| entry.client_id == client_id)
            .ok_or_else(|| anyhow::anyhow!("replica {client_id} is not registered"))?;
        let recovery_now = hub.claim_nonconverging_recovery(client_id)?;
        let history_lineage = hub.history_lineage().to_string();
        Ok(Ok((updates, delivery, recovery_now, history_lineage)))
    })?
    else {
        // Passive polls carry no editor state with which to rebuild an evicted
        // canonical. Registration or an authoritative update must re-contact
        // first; otherwise a stale poll recreates the phantom zero-member hub.
        return Ok(None);
    };
    let (updates, delivery, recovery_now, history_lineage) = match pull? {
        Ok(pull) => pull,
        Err(reason) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "crdt_replica_pull_refused file={} authority=multi_replica client_id={client_id} reason={reason} recovery=reregister",
                    file.display(),
                ),
            );
            return Ok(None);
        }
    };
    // `#droppedreplicapull`: a member dropped from the delivery cut is
    // disconnected, so its pending queue was cleared and later broadcasts skip
    // it. An editor that keeps pulling as that member therefore receives
    // `updates=0` forever while its visible buffer never gets the response the
    // canonical already holds; the native save that would settle the retained
    // write can never come. Observed 2026-10-01 on
    // `tasks/agent-doc/agent-doc-bugs.md` and `src/haiven-dev/tasks/fpe.md`
    // after a dynamic plugin reload: `crdt_replica_dropped_from_delivery_cut`,
    // then minutes of `crdt_replica_pull ... updates=0` from the SAME client.
    // A pull is proof the endpoint is alive and serving this document, so
    // answer it with the typed invalidation the frontends already consume
    // (`missing_replica`): they re-register atomically, and registration's
    // state-vector bootstrap delivers everything the member missed.
    if !delivery.live {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "crdt_replica_pull_refused file={} authority=multi_replica client_id={} reason=replica_disconnected recovery=reregister",
                file.display(),
                client_id,
            ),
        );
        return Ok(None);
    }
    // Only log a pull that actually delivers work or advances the ack frontier.
    // The editor replica forwarder polls this ~4×/second while attached; logging
    // every empty steady-state poll floods ops.log (observed growing it to
    // ~800MB and starving the session) without recording anything actionable
    // (#crdtpullspam).
    //
    // `#pullnoackdeadlock`: that guard assumed an unacked head is transient. A
    // replica that pulls forever and never ACKs keeps
    // `current_generation != last_ack_generation` true permanently, so every
    // pull logged and the flood came back anyway — 23372 lines on
    // `tasks/agent-doc/agent-doc-bugs2.md` for ONE undelivered generation. Once
    // the replica has stopped holding the delivery barrier, log the one-shot
    // recovery claim and then stay quiet: repeating it per pull records nothing
    // new. `#pullthenstallbarrier` can release via expired waits before the
    // redelivery count reaches 51, so the relay owns the latch instead of this
    // adapter inferring the transition from one counter value.
    let wedged = !delivery.holds_delivery_barrier && !updates.is_empty();
    if (!wedged
        && (!updates.is_empty() || delivery.current_generation != delivery.last_ack_generation))
        || recovery_now
    {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "crdt_replica_pull file={} authority=multi_replica client_id={} updates={} current_generation={} last_ack_generation={} redeliveries={}{}",
                file.display(),
                client_id,
                updates.len(),
                delivery.current_generation,
                delivery.last_ack_generation,
                delivery.redeliveries_without_ack,
                if recovery_now {
                    " barrier=released reason=delivery_without_progress recovery=replica_reregister_requested"
                } else {
                    ""
                },
            ),
        );
    }
    if recovery_now {
        signal_nonconverging_replica_recovery(
            file,
            client_id,
            delivery.redeliveries_without_ack,
            "replica_pull",
        );
    }
    Ok(Some(ReplicaPull {
        client_id,
        updates,
        delivery,
        history_lineage,
    }))
}

/// Classify one failed send from
/// [`agent_doc_ipc_io::send_message_to_pid_recovering_build_mismatch`].
///
/// **Contract: the caller must have used the recovery-attempting send.** A
/// typed `BuildMismatch` whose reload delivery itself failed is terminal: the
/// listener answered with a version rejection and the one recovery for that
/// rejection did not deliver. Neither version number changes by retrying the
/// same handshake.
///
/// A stale sender is not that failure.
/// [`agent_doc_ipc_io::BuildMismatchRecoveryRefusal::keeps_live_editor_replica`]
/// is true only for `sender_executable_replaced`: this process is the outdated
/// binary, and counting that withhold as `definitive_refusal` made
/// `barrier_wait` disconnect the newer editor's replica at `redeliveries=0`
/// (`DropFromDeliveryCut`). Observed 2026-11-17 on
/// `tasks/agent-doc/agent-doc-bugs.md` (`listener=0.35.578`, `client=0.35.577`,
/// editor pid 2860357). `reload_already_requested_for_listener_build` stays
/// terminal: the listener already reloaded, the mismatch survived, and the
/// write path projects the retained target to disk instead of waiting for a
/// replica that cannot re-register.
///
/// `#refusedreceiptveto`: a receipt rejection was already counted; a failed
/// build-mismatch recovery was collected into `build_mismatches`, logged as
/// `crdt_replica_build_mismatch_recovery_failed`, and then classified
/// `definitive_refusal=false`. So the authority resolver kept an attachment
/// latch for an endpoint that could not speak to it, `decide_authority_recovery`
/// stayed in its `FailClosed` arm, and the replica could never be rebuilt.
/// Observed 2026-09-28 02:43 on `tasks/agent-doc/agent-doc-bugs.md` after the
/// controller advanced to a build the editor's loaded cdylib predated:
/// `listener=0.35.418+1790563363, client=0.35.418+1790545416`.
///
/// Deliberately NOT applied to the native-save send path, which does not attempt
/// the reload recovery: a build mismatch observed there is a first observation,
/// not an exhausted one, and must stay retryable.
const fn recovering_send_error_is_definitive(
    receipt_rejected: bool,
    build_mismatch_recovery_failed: bool,
    reload_withheld_while_listener_live: bool,
) -> bool {
    if reload_withheld_while_listener_live {
        return false;
    }
    receipt_rejected || build_mismatch_recovery_failed
}

/// A missing PID-scoped socket is conclusive only when the process is gone too.
/// A live process may be between listener generations, so `ENOENT` alone remains
/// retryable; pairing it with OS process death proves this endpoint cannot serve.
fn ipc_socket_absent_for_dead_process(error: &anyhow::Error, editor_pid: u64) -> bool {
    let socket_absent = error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound)
    });
    let process_dead = u32::try_from(editor_pid)
        .ok()
        .is_none_or(|pid| !agent_doc_reliable_sync_io::process_pid_is_live(pid));
    socket_absent && process_dead
}

/// Ask the editor host to discard and rebuild a replica that stopped making
/// visible-delivery progress.
///
/// Barrier release restores availability, but it is not a visible-state
/// receipt. This signal is deliberately callable by both the pull path and the
/// bounded convergence waiter: a completely silent replica cannot pull the
/// update that would otherwise trigger its own recovery.
fn signal_nonconverging_replica_recovery(
    file: &Path,
    client_id: u64,
    redeliveries_without_ack: u32,
    source: &str,
) {
    match signal_crdt_replica_event_with_counts(
        file,
        CrdtReplicaEventReason::EditorReplicaReregister,
        1,
    ) {
        Ok(outcome) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "crdt_nonconverging_replica_recovery file={} client_id={} redeliveries={} source={} reregister={} found={} notified={} disposition={:?}",
                    file.display(),
                    client_id,
                    redeliveries_without_ack,
                    source,
                    outcome.diagnosis(),
                    outcome.found,
                    outcome.notified,
                    outcome.nonconverging_disposition(),
                ),
            );
            match outcome.nonconverging_disposition() {
                NonconvergingReplicaDisposition::DropFromDeliveryCut => {
                    drop_definitively_refused_replica(file, client_id, source);
                }
                // `#netadv3` F10: nothing reached the endpoint, so nothing was
                // learned. Re-arm the claim (with backoff) so a later pull or
                // expired wait asks again instead of latching forever.
                NonconvergingReplicaDisposition::Retry => {
                    rearm_nonconverging_replica_recovery(file, client_id, source, "retryable");
                }
                NonconvergingReplicaDisposition::AwaitRebuild => {}
            }
        }
        Err(error) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "crdt_nonconverging_replica_recovery_deferred file={} client_id={} redeliveries={} source={} error={error:#}",
                    file.display(),
                    client_id,
                    redeliveries_without_ack,
                    source,
                ),
            );
            rearm_nonconverging_replica_recovery(file, client_id, source, "send_error");
        }
    }
}

/// Re-arm a recovery claim whose signal did not reach the endpoint
/// (`#netadv3` F10, `formal/tla/VisibleDeliveryReceiptNet.tla`).
fn rearm_nonconverging_replica_recovery(file: &Path, client_id: u64, source: &str, cause: &str) {
    if let Ok(Some(true)) =
        with_existing_hub(file, |hub| hub.rearm_nonconverging_recovery(client_id))
    {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "crdt_nonconverging_replica_recovery_rearmed file={} client_id={} source={} cause={}",
                file.display(),
                client_id,
                source,
                cause,
            ),
        );
    }
}

/// Apply [`NonconvergingReplicaDisposition::DropFromDeliveryCut`].
///
/// `#refusedreceiptveto`: the refusal classification existed and was logged,
/// but no caller acted on it, so a replica whose endpoint answered and refused
/// stayed in the live delivery cut and held `visible_delivery_projected` false
/// forever — the native-save gate never opened and closeout could never settle.
/// See `formal/tla/VisibleDeliveryReceipt.tla`, whose wedge configuration
/// proves this is the edge that removes the deadlock.
fn drop_definitively_refused_replica(file: &Path, client_id: u64, source: &str) {
    match with_existing_hub(file, |hub| hub.drop_definitively_refused_replica(client_id)) {
        Ok(Some(true)) => agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "crdt_replica_dropped_from_delivery_cut file={} client_id={} source={} reason=endpoint_definitively_refused recovery=disconnect_replica_state_retained",
                file.display(),
                client_id,
                source,
            ),
        ),
        // The hub refused: the member reconnected, ACKed, or still holds the
        // barrier. All three mean it is converging again, so leaving it alone
        // is correct.
        Ok(Some(false)) | Ok(None) => {}
        Err(error) => agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "crdt_replica_drop_from_delivery_cut_deferred file={} client_id={} source={} error={error:#}",
                file.display(),
                client_id,
                source,
            ),
        ),
    }
}

/// D2 delivery: if the editor `identity` was flagged for a **replace-capable
/// re-bootstrap** (an out-of-band deletion the additive CRDT delta cannot
/// express), return the corrected canonical text and clear the flag. `Ok(None)`
/// when nothing is pending or the doc is not editor-attached. The editor may
/// replace its buffer only after proving the visible editor buffer and local
/// native replica still match the expected baseline; otherwise it republishes the
/// editor buffer through the relay and lets operator text win.
pub fn pull_rebootstrap_for_file(file: &Path, identity: &str) -> Result<Option<String>> {
    let authority = authority_for_file(&file.display().to_string());
    if !authority.editor_attached() {
        return Ok(None);
    }
    let client_id = mint_client_id(identity);
    let text = with_existing_hub(file, |hub| {
        if hub.pending_rebootstrap_members().contains(&client_id) {
            let text = hub.rebootstrap_text();
            hub.clear_rebootstrap(client_id);
            Some(text)
        } else {
            None
        }
    })?
    .flatten();
    if text.is_some() {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "crdt_rebootstrap_pull file={} authority=multi_replica identity={} action=replace_buffer",
                file.display(),
                identity,
            ),
        );
    }
    Ok(text)
}

/// Publish one editor's complete visible state into the relay delivery
/// projection.
///
/// This is state ingress, not a per-update command receipt: the editor reports
/// the same full-buffer observation it already emits for current-document
/// authority, and the hub derives which queued generations that state covers.
pub fn observe_replica_projection_for_file(
    file: &Path,
    identity: &str,
    visible_content_hash: &str,
) -> Result<Option<bool>> {
    let authority = authority_for_file(&file.display().to_string());
    if !authority.editor_attached() {
        return Ok(None);
    }
    let client_id = mint_client_id(identity);
    let Some(observation) = with_existing_hub(file, |hub| {
        let prior_lineage = hub.lineage().to_string();
        let automatic_history_was_requested = hub.automatic_history_compaction_requested();
        // Only a requested epoch compaction can
        // rotate the lineage inside this observation, so the pre-compaction
        // state size is encoded only then, not on every visible projection.
        let state_bytes_before = if hub.compact_epoch_requested() {
            hub.canonical_encoded_state().len()
        } else {
            0
        };
        let text_bytes = hub.canonical_text_snapshot().as_str().len();
        let limit_bytes = automatic_history_compaction_limit(text_bytes);
        let projected = hub.observe_delivery_projection(client_id, visible_content_hash)?;
        let compacted = (hub.lineage() != prior_lineage).then(|| CompactEpochOutcome {
            prior_lineage,
            lineage: hub.lineage().to_string(),
            state_bytes_before,
            state_bytes_after: hub.canonical_encoded_state().len(),
            rebootstrap_members: hub.pending_rebootstrap_members().len(),
        });
        let automatic_history_compaction = if automatic_history_was_requested {
            compacted
                .as_ref()
                .map(|outcome| AutomaticHistoryCompaction {
                    before_bytes: outcome.state_bytes_before,
                    after_bytes: outcome.state_bytes_after,
                    text_bytes,
                    limit_bytes,
                })
        } else {
            None
        };
        Ok::<_, anyhow::Error>((projected, compacted, automatic_history_compaction))
    })?
    else {
        return Ok(None);
    };
    let (projected, compacted, automatic_history_compaction) = observation?;
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "crdt_replica_projection_observed file={} authority=multi_replica client_id={} content_hash={} projected={}",
            file.display(),
            client_id,
            visible_content_hash,
            projected,
        ),
    );
    if let Some(outcome) = compacted {
        let signal =
            signal_crdt_replica_event(file, CrdtReplicaEventReason::CanonicalProjection, 0)
                .map_or_else(|err| format!("failed:{err}"), |()| "requested".to_string());
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "crdt_compact_epoch_settled_from_projection file={} client_id={} prior_lineage={} lineage={} state_bytes_before={} state_bytes_after={} rebootstrap_members={} content_hash={} rebootstrap={}",
                file.display(),
                client_id,
                outcome.prior_lineage,
                outcome.lineage,
                outcome.state_bytes_before,
                outcome.state_bytes_after,
                outcome.rebootstrap_members,
                visible_content_hash,
                signal,
            ),
        );
    }
    if let Some(compaction) = automatic_history_compaction {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "crdt_history_auto_compacted file={} authority=multi_replica client_id={} before_bytes={} after_bytes={} text_bytes={} limit_bytes={} trigger=visible_projection recovery=fresh_epoch",
                file.display(),
                client_id,
                compaction.before_bytes,
                compaction.after_bytes,
                compaction.text_bytes,
                compaction.limit_bytes,
            ),
        );
    }
    if projected {
        let project_root = agent_doc_project_root_io::resolve_ipc_project_root(file);
        agent_doc_editor_transport_health_io::clear_after_proven_delivery(
            &project_root,
            file,
            "crdt_replica_projection_observed",
        )?;
    }
    Ok(Some(projected))
}

/// Push an ephemeral awareness/presence update for an editor replica through the
/// document's hub (`#crdtauth5`). Authority-gated; presence is NOT part of the
/// document CRDT, never persisted, never committed. Returns the deterministic
/// presence snapshot of all live replicas for fan-out, or `None` under Detached.
pub fn set_replica_awareness_for_file(
    file: &Path,
    identity: &str,
    state: AwarenessState,
) -> Result<Option<Vec<(u64, AwarenessState)>>> {
    let authority = authority_for_file(&file.display().to_string());
    if !authority.editor_attached() {
        return Ok(None);
    }
    let client_id = mint_client_id(identity);
    let Some(snapshot) = with_existing_hub(file, |hub| {
        hub.set_awareness(client_id, state);
        hub.awareness_snapshot()
    })?
    else {
        return Ok(None);
    };
    Ok(Some(snapshot))
}

/// Recover the per-document canonical replica from a durable `state.db` recovery
/// projection on supervisor restart (plan phase 6). Live editors re-sync newer
/// ops when they re-register. The ledger projection is a recovery input only,
/// never authority.
///
/// Idempotent on an existing hub: if a live hub for the document already exists,
/// the stale disk projection is reconciled into it (in-memory wins) rather than
/// replacing it.
pub fn recover_hub_from_projection(
    file: &Path,
    projection: &[u8],
    lineage: Option<&str>,
) -> Result<()> {
    let hash = agent_doc_fs::document_state_hash(file)?;
    if let Some(handle) = hub_handle(&hash) {
        // A live hub already holds the authority — disk is recovery-only, so
        // reconcile the projection into it (in-memory wins) instead of clobbering.
        handle.lock().reconcile_disk_projection(projection)?;
        return Ok(());
    }
    // Decoding the projection is the expensive part, so it runs before the
    // registry lock is taken at all.
    let hub =
        RelayHub::recover_from_projection_with_lineage(CANONICAL_CLIENT_ID, projection, lineage)?;
    let mut hub = Some(hub);
    hub_handle_or_insert_with(&hash, || hub.take().expect("hub built above"));
    Ok(())
}

/// Result of refreshing the durable CRDT recovery projection before a process
/// recycle/reload boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DurableProjectionCheckpoint {
    /// No live editor owns the document. Git/disk authority is already durable and
    /// the relay projection is intentionally untouched.
    Detached,
    /// The foreground path did not have a ready live model to checkpoint. A
    /// background repair request was recorded; the turn/recycle hot path should
    /// continue without treating the stale `.yrs` projection as authoritative.
    Deferred { reason: String },
    /// A live editor relay was checkpointed into the `state.db` recovery ledger.
    Checkpointed {
        bytes: usize,
        changed: bool,
        live_editors: usize,
        text_len: usize,
        text_hash: String,
    },
}

/// Flush the live relay's canonical replica to the durable `state.db` recovery
/// projection before a recycle/reload tears down the process that owns the hub.
///
/// This is **not** the closeout hot path and persisted state is not authority. It is
/// a bounded pre-recycle checkpoint: under detached/headless authority it skips
/// without allocating a hub; under editor authority it requires a live, converged
/// document model and writes the recovery projection from the in-memory canonical
/// replica in one serialized state-ledger instruction.
pub fn checkpoint_durable_projection_for_file(
    file: &Path,
    source: &str,
) -> Result<DurableProjectionCheckpoint> {
    let authority = authority_for_file(&file.display().to_string());
    if !authority.editor_attached() {
        return Ok(DurableProjectionCheckpoint::Detached);
    }
    let document_hash = agent_doc_fs::document_state_hash(file)?;
    let Some(projection) = retained_canonical_projections().observe(&document_hash) else {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "crdt_projection_observe_deferred file={} source={} reason=controller_projection_unavailable",
                file.display(),
                source,
            ),
        );
        return Ok(DurableProjectionCheckpoint::Deferred {
            reason: "controller_projection_unavailable".to_string(),
        });
    };
    let projected = RelayHub::from_retained_canonical_projection(CANONICAL_CLIENT_ID, &projection)?;
    let canonical_text = projected.canonical_text();
    let live_editors = hub_handle(&document_hash)
        .map(|handle| handle.lock().live_count())
        .unwrap_or_default();
    let text_len = canonical_text.len();
    let text_hash = agent_doc_hash::content_hash(&canonical_text);
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "crdt_projection_observed file={} source={} storage=controller_lazily_projection bytes={} live_editors={} text_len={} text_hash={}",
            file.display(),
            source,
            projection.state.len(),
            live_editors,
            text_len,
            text_hash,
        ),
    );
    Ok(DurableProjectionCheckpoint::Checkpointed {
        bytes: projection.state.len(),
        changed: false,
        live_editors,
        text_len,
        text_hash,
    })
}

/// The **authority-gated commit barrier** at the live finalize commit point
/// (`#crdtauth4`, plan phase 4).
///
/// This replaces the fragile patch-ack quiescence proof for the EditorAttached
/// path: before the snapshot is committed to git, every currently-live editor
/// replica is flushed into the canonical replica on a **consistent cut**, so a
/// commit can only snapshot a state that provably holds every live editor's last
/// ops. It is a checkpoint, **not a global lock** — a slow / disconnected editor
/// is excluded from the cut (and contributes on reconnect), so finalize never
/// blocks forever on a stalled editor.
///
/// Returns whether a snapshot is safe to commit:
/// - [`CrdtAuthority::GitAuthoritative`] (**Detached**): trivially `true`, no hub
///   work, no allocation of a hub — the headless commit path is unchanged.
/// - [`CrdtAuthority::MultiReplica`] (**EditorAttached**): drives the per-document
///   hub's commit barrier and returns its consistent-cut result.
///
/// Under editor authority this barrier establishes the inbound editor→canonical
/// cut only. Outbound delivery is a reactive receipt projection consumed by the
/// controller's commit Effect; it is not request/ACK authority for this
/// transition.
pub fn commit_barrier_for_file(file: &Path) -> bool {
    commit_barrier_verdict_for_file(file).is_ready()
}

/// [`commit_barrier_for_file`] with the refusal reason (`#inflighttypinghold`
/// (3)), so a refused commit can name a quarantined editor replica instead of
/// the generic convergence wait.
pub fn commit_barrier_verdict_for_file(file: &Path) -> CommitBarrierVerdict {
    let file_str = file.display().to_string();
    let authority = authority_for_file(&file_str);
    commit_barrier_verdict_for_file_with_authority(file, authority)
}

/// [`commit_barrier_for_file`] with an explicitly-resolved authority — the
/// deterministically-testable core. Callers that already hold a resolved
/// [`CrdtAuthority`] (e.g. from a backbone projection) should use this to avoid a
/// second authority hydration/read.
pub fn commit_barrier_for_file_with_authority(file: &Path, authority: CrdtAuthority) -> bool {
    commit_barrier_verdict_for_file_with_authority(file, authority).is_ready()
}

/// [`commit_barrier_for_file_with_authority`] with the refusal reason.
pub fn commit_barrier_verdict_for_file_with_authority(
    file: &Path,
    authority: CrdtAuthority,
) -> CommitBarrierVerdict {
    commit_barrier_for_file_with_authority_and_delivery(file, authority, false)
}

/// Commit barrier for a semantic response cell whose CRDT projection and
/// `ResponseCellAdded` fact are already durable in the realtime backbone.
///
/// The durable intent is already authoritative. Editor delivery remains an
/// asynchronously folded receipt Source and is derived by the controller before
/// its native-save/commit Effect runs; the barrier does not wait for an ACK.
pub fn commit_barrier_for_durable_response_cell(file: &Path) -> bool {
    commit_barrier_verdict_for_durable_response_cell(file).is_ready()
}

/// [`commit_barrier_for_durable_response_cell`] with the refusal reason.
pub fn commit_barrier_verdict_for_durable_response_cell(file: &Path) -> CommitBarrierVerdict {
    let file_str = file.display().to_string();
    let authority = authority_for_file(&file_str);
    commit_barrier_for_file_with_authority_and_delivery(file, authority, false)
}

fn commit_barrier_for_file_with_authority_and_delivery(
    file: &Path,
    authority: CrdtAuthority,
    require_delivery_convergence: bool,
) -> CommitBarrierVerdict {
    if !authority.editor_attached() {
        // Detached / headless: the CRDT is ephemeral, git is the source of truth,
        // and there are no live editor replicas to flush. The barrier is trivially
        // satisfied and NO hub is touched — the headless path is byte-for-byte
        // unchanged.
        return CommitBarrierVerdict::Ready;
    }
    match with_existing_hub(file, |hub| {
        // `#staleinmem` — reconcile an out-of-band disk correction only when no
        // live editor can hold a newer projection. While an editor is live, its
        // CRDT replica is authoritative and an ordinary IDE save can make disk
        // temporarily differ from both the committed baseline and the canonical
        // text. Rebuilding from that intermediate save rotates the lineage and
        // can quarantine the very keystrokes still arriving from the editor.
        // Flush the live replicas below instead; explicit controller writes use
        // the normal CRDT publication path.
        let structure_was_fenced = hub.component_structure_fenced();
        let mut disk_fence = None;
        if hub.live_count() == 0
            && let Ok(on_disk) = std::fs::read_to_string(file)
        {
            // `#componentownclose` gap 3: an out-of-band disk text whose
            // markers no longer pair is kept, but fenced, never committed.
            match DiskStructureFence::reconcile_against_baseline(hub, &on_disk) {
                Ok((rebuilt, fence)) => {
                    if rebuilt {
                        agent_doc_ops_log_io::log_op(
                            file,
                            &format!(
                                "crdt_canonical_rebuilt_from_baseline file={} authority=multi_replica disk_len={}",
                                file.display(),
                                on_disk.len()
                            ),
                        );
                    }
                    disk_fence = fence;
                }
                Err(e) => agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "crdt_canonical_baseline_reconcile_error file={} error={}",
                        file.display(),
                        e
                    ),
                ),
            }
        }
        let structure_released = structure_was_fenced && !hub.component_structure_fenced();
        hub.commit_barrier_under_authority(authority).map(|ready| {
            (
                ready,
                hub.visible_delivery_projected(),
                hub.live_count(),
                disk_fence,
                structure_released,
                hub.quarantined_live_replicas(),
            )
        })
    }) {
        Ok(Some(Ok((
            ready,
            visible_delivery_projected,
            live_editors,
            disk_fence,
            structure_released,
            quarantined_replicas,
        )))) => {
            if let Some(fence) = disk_fence {
                fence.surface(file, "commit_barrier_disk_reconcile");
            } else if structure_released {
                clear_component_structure_refusal(
                    file,
                    "crdt_disk_component_markers_repaired",
                    "commit_barrier_disk_reconcile",
                    "action=repaired_disk_adopted",
                );
            }
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "{} file={} authority=multi_replica ready={} delivery_required={} visible_delivery_projected={} live_editors={} quarantined_replicas={}",
                    OpsLogEvent::CrdtCommitBarrier,
                    file.display(),
                    ready,
                    require_delivery_convergence,
                    visible_delivery_projected,
                    live_editors,
                    quarantined_replicas.len(),
                ),
            );
            // `#clobberfollowups` (2): a live editor whose updates are
            // quarantined holds operator text the canonical lacks. Committing
            // the canonical now publishes a cut without that text, which is what
            // sealed `206af5eef3` on 2026-10-27 through the local late-projection
            // fallback. Refuse until the editor rolls forward onto canonical (its
            // projection receipt releases the quarantine) or departs.
            if ready && !quarantined_replicas.is_empty() {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "crdt_commit_barrier_refused_quarantined_replica file={} authority=multi_replica quarantined_replicas={} live_editors={} recovery=await_editor_roll_forward_no_commit (#clobberfollowups)",
                        file.display(),
                        quarantined_replicas
                            .iter()
                            .map(u64::to_string)
                            .collect::<Vec<_>>()
                            .join(","),
                        live_editors,
                    ),
                );
                return CommitBarrierVerdict::Refused(CommitBarrierRefusal::QuarantinedReplica);
            }
            CommitBarrierVerdict::from_ready(
                ready && (!require_delivery_convergence || visible_delivery_projected),
            )
        }
        Ok(Some(Err(e))) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "crdt_commit_barrier_error file={} authority=multi_replica error={}",
                    file.display(),
                    e
                ),
            );
            CommitBarrierVerdict::CONVERGENCE_PENDING
        }
        Ok(None) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "crdt_commit_barrier_deferred file={} authority=multi_replica reason=missing_relay_model recovery=observe_lazily_current_register_crdt",
                    file.display(),
                ),
            );
            CommitBarrierVerdict::CONVERGENCE_PENDING
        }
        Err(e) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "crdt_commit_barrier_registry_error file={} error={}",
                    file.display(),
                    e
                ),
            );
            CommitBarrierVerdict::CONVERGENCE_PENDING
        }
    }
}

/// Record the just-committed on-disk content as this document's hub baseline so a
/// later out-of-band disk correction (a `git checkout HEAD` / `reset` recovery the
/// hub did not author) is detectable at the next commit barrier (`#staleinmem`).
/// Call right after a successful git commit.
///
/// - [`CrdtAuthority::GitAuthoritative`] (**Detached**): no-op — there is no live
///   canonical replica / hub to mark, and no hub is allocated.
/// - [`CrdtAuthority::MultiReplica`] (**EditorAttached**): records the baseline on
///   an already-allocated hub. Does NOT allocate a hub — a document that never
///   engaged the multi-replica path is left untouched.
pub fn record_committed_baseline_for_file(file: &Path) {
    let authority = authority_for_file(&file.display().to_string());
    if !authority.editor_attached() {
        return;
    }
    let on_disk = match std::fs::read_to_string(file) {
        Ok(s) => s,
        Err(e) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "crdt_record_committed_baseline_read_error file={} error={}",
                    file.display(),
                    e
                ),
            );
            return;
        }
    };
    let hash = match agent_doc_fs::document_state_hash(file) {
        Ok(h) => h,
        Err(e) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "crdt_record_committed_baseline_hash_error file={} error={}",
                    file.display(),
                    e
                ),
            );
            return;
        }
    };
    let registration_lock = match replica_registration_lock(&hash) {
        Ok(lock) => lock,
        Err(e) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "crdt_record_committed_baseline_registration_lock_error file={} error={}",
                    file.display(),
                    e
                ),
            );
            return;
        }
    };
    let _registration_guard = registration_lock.lock();
    if let Some(handle) = hub_handle(&hash) {
        let mut hub = handle.lock();
        hub.record_committed_baseline(&on_disk);
        after_hub_operation(&hash, file, &hub, false);
    }
    evict_hub_if_safe(file, &hash, "committed_baseline");
}

/// Authority-gated reconciliation of an explicit cold restart projection into
/// an already-live Lazily replica.
///
/// Under [`CrdtAuthority::MultiReplica`] the in-memory canonical replica is the
/// authority and the supplied projection is restart evidence only. A possibly stale
/// projection is reconciled into the live replica, which can only add ops the
/// live replica genuinely lost (a crash gap) and can never regress live text —
/// in-memory wins. Returns `Some(changed)` where `changed` is whether the disk
/// held ops the live replica was missing.
///
/// Under [`CrdtAuthority::GitAuthoritative`] there is no live in-memory authority
/// to reconcile against, so the durable document baseline remains sufficient and
/// this returns `None`.
/// Force the live canonical replica for `file` to `text`, unconditionally
/// (`#jb-compact-commit-stale-relay-canonical`). Authority-gated like
/// [`reconcile_disk_projection_for_file`]: when no editor is attached (headless)
/// there is no live canonical to converge and the caller's disk/snapshot write is
/// already authoritative, so this returns `Ok(None)`. When a relay hub exists it
/// adopts `text` as the canonical and returns `Ok(Some(changed))`.
///
/// The single caller is the authoritative-compaction commit: with durable Open
/// authority but zero registered relay members, the commit's
/// `try_resolve_current_document_content` keeps
/// editor authority and returns the FROZEN pre-compact canonical, so the commit
/// lands pre-compact content in HEAD and Compact Exchange leaves the summary
/// uncommitted. Converging the lazily canonical to the compacted content first
/// makes that read resolve the compacted document.
pub fn adopt_authoritative_text_for_file(file: &Path, text: &str) -> Result<Option<bool>> {
    let file_str = file.display().to_string();
    let authority = authority_for_file(&file_str);
    if !authority.editor_attached() {
        return Ok(None);
    }
    let Some(changed) = with_existing_hub(file, |hub| hub.adopt_authoritative_text(text))? else {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "crdt_adopt_authoritative_text_deferred file={} authority=multi_replica reason=missing_relay_model",
                file.display(),
            ),
        );
        return Ok(None);
    };
    let changed = changed?;
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "crdt_adopt_authoritative_text file={} authority=multi_replica changed={} content_len={} content_hash={}",
            file.display(),
            changed,
            text.len(),
            agent_doc_hash::content_hash(text),
        ),
    );
    Ok(Some(changed))
}

/// Fence an already-converged Compact Exchange snapshot into a fresh CRDT epoch.
///
/// The caller must first prove all live editor buffers and disk hold
/// the current canonical text. This function rebuilds that canonical from one
/// snapshot insertion, rotates its lineage, and queues every live member for
/// replace-capable re-bootstrap. An attached document with no relay model fails
/// closed rather than silently
/// retaining pre-compaction history. `Ok(None)` means the document is detached
/// and therefore has no live CRDT epoch to compact.
pub fn request_authoritative_epoch_compaction_for_file(
    file: &Path,
) -> Result<Option<CompactEpochRequestOutcome>> {
    let file_str = file.display().to_string();
    let authority = authority_for_file(&file_str);
    if !authority.editor_attached() {
        return Ok(None);
    }
    let Some(outcome) = with_existing_hub(file, |hub| {
        let prior_lineage = hub.lineage().to_string();
        let state_bytes_before = hub.canonical_encoded_state().len();
        let fenced = hub.request_authoritative_epoch_compaction()?;
        Ok::<_, anyhow::Error>(if fenced {
            CompactEpochRequestOutcome::Fenced(CompactEpochOutcome {
                prior_lineage,
                lineage: hub.lineage().to_string(),
                state_bytes_before,
                state_bytes_after: hub.canonical_encoded_state().len(),
                rebootstrap_members: hub.pending_rebootstrap_members().len(),
            })
        } else {
            CompactEpochRequestOutcome::Retained {
                lineage: prior_lineage,
                state_bytes: state_bytes_before,
            }
        })
    })?
    else {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "crdt_compact_epoch_request_deferred file={} authority=multi_replica reason=missing_relay_model",
                file.display(),
            ),
        );
        anyhow::bail!(
            "cannot request CRDT epoch compaction for {}: editor authority is attached but the live relay model is missing",
            file.display(),
        );
    };
    let outcome = outcome?;
    match &outcome {
        CompactEpochRequestOutcome::Fenced(outcome) => agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "crdt_compact_epoch file={} prior_lineage={} lineage={} state_bytes_before={} state_bytes_after={} rebootstrap_members={}",
                file.display(),
                outcome.prior_lineage,
                outcome.lineage,
                outcome.state_bytes_before,
                outcome.state_bytes_after,
                outcome.rebootstrap_members,
            ),
        ),
        CompactEpochRequestOutcome::Retained {
            lineage,
            state_bytes,
        } => agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "crdt_compact_epoch_request_retained file={} lineage={} state_bytes={} settlement=final_visible_projection",
                file.display(),
                lineage,
                state_bytes,
            ),
        ),
    }
    Ok(Some(outcome))
}

/// Fold a durably-replicated document-op **delta frame** into the relay canonical
/// for `file` — the `#docop-plane` P2 ingest that keeps the canonical un-frozen when
/// a connected editor's CRDT member registration has lapsed (`live_editors == 0`).
///
/// `delta` is the `serde_json` `Vec<lazily::TextOp>` body a plugin pushes over the
/// reliable-sync RPC (a `document_op` frame payload / `ReplicaState::diff` output).
/// Returns `Ok(Some(text_changed))` when a live relay model exists, `Ok(None)` when
/// there is no hub (headless — nothing to feed). Safe regardless of `live_editors`:
/// applying the delta is idempotent + commutative, so a duplicate / out-of-order /
/// stale frame converges rather than corrupting the canonical.
pub fn apply_document_op_delta_for_file(file: &Path, delta: &[u8]) -> Result<Option<bool>> {
    Ok(
        apply_document_op_delta_for_file_in_lineage(file, None, delta)?
            .map(|outcome| matches!(outcome, DocumentOpDeltaOutcome::Applied { changed: true })),
    )
}

/// Lineage-fenced durable document-op ingest. Stale/ambiguous frames are
/// terminally quarantined so reliable-sync can ACK them instead of retrying
/// forever or union-applying an obsolete CRDT history.
pub fn apply_document_op_delta_for_file_in_lineage(
    file: &Path,
    lineage: Option<&str>,
    delta: &[u8],
) -> Result<Option<DocumentOpDeltaOutcome>> {
    let mut reseed_structure = RetainedReseedStructure::Unchanged;
    let mut live_structure = LiveComponentStructure::Unchanged;
    let Some(result) = with_existing_hub(file, |hub| -> Result<_> {
        let retained_reseed_was_pending = hub.retained_replica_reseed_pending();
        let structure_was_fenced = hub.component_structure_fenced();
        let outcome = hub.apply_document_op_delta_in_lineage(lineage, delta)?;
        reseed_structure = RetainedReseedStructure::observe(retained_reseed_was_pending, hub);
        log_empty_retained_reseed_held(file, retained_reseed_was_pending, hub);
        live_structure = LiveComponentStructure::observe(structure_was_fenced, hub);
        let queue_attempt_projection =
            if retained_reseed_was_pending && !hub.retained_replica_reseed_pending() {
                reconcile_settled_retained_reseed_on_hub(file, hub)?
            } else {
                (false, 0)
            };
        let fence = if outcome.requires_origin_projection() {
            // A stale-lineage outcome is terminal even if its historical body is
            // unreadable. Preserve that ACK-safe behavior; a valid frame also
            // supplies the causal peer evidence needed to fence its live author.
            let origin_ids: Vec<_> = agent_doc_merge::crdt_sync::decode_update_ops(delta)
                .map(|ops| {
                    ops.into_iter()
                        // An insertion is authored by `id.peer()`. A deletion
                        // retains the inserted character id and records its
                        // author in the newer delete clock, so fence the latter.
                        .map(|op| op.deleted.unwrap_or(op.id).peer())
                        .collect()
                })
                .unwrap_or_default();
            hub.fence_registered_document_op_origins(origin_ids)?
        } else {
            DocumentOpOriginFence::default()
        };
        Ok((outcome, fence, queue_attempt_projection))
    })?
    else {
        return Ok(None);
    };
    let (outcome, fence, queue_attempt_projection) = result?;
    reseed_structure.surface(file, "document_op");
    live_structure.surface(file, "document_op");
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "{} file={} authority=multi_replica outcome={:?} frame_lineage={} delta_len={} fenced_registered_origins={} projections_queued={}",
            OpsLogEvent::CrdtDocumentOpDeltaIngested,
            file.display(),
            outcome,
            lineage.unwrap_or("legacy-unscoped"),
            delta.len(),
            fence.registered_origins,
            fence.projections_queued,
        ),
    );
    if fence.projections_queued > 0
        && let Err(err) = signal_crdt_replica_event(
            file,
            CrdtReplicaEventReason::CanonicalProjection,
            fence.registered_origins,
        )
    {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "crdt_replica_event_signal_failed file={} reason=stale_document_op_origin_projection error={err}",
                file.display(),
            ),
        );
    }
    if queue_attempt_projection.0
        && let Err(err) = signal_crdt_replica_event(
            file,
            CrdtReplicaEventReason::CanonicalProjection,
            queue_attempt_projection.1,
        )
    {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "crdt_replica_event_signal_failed file={} reason=handoff_queue_attempt_projection error={err}",
                file.display(),
            ),
        );
    }
    Ok(Some(outcome))
}

/// `#componentownclose`: what one relay ingest did to a pending retained
/// editor reseed's structural fence.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RetainedReseedStructure {
    /// No reseed was pending, or it is still pending on an empty / valid cut.
    Unchanged,
    /// The reseeded text has a component parse failure, so the hub keeps the
    /// fence up: nothing is adopted as canonical, snapshot, or commit.
    Refused(String),
    /// A pending reseed completed on structurally valid text.
    Promoted,
}

/// First line of the binary-written editor diagnostic. The JetBrains plugin
/// renders `.agent-doc/state/editor-route-errors/<doc>.txt` as the editor's
/// `⚠ agent-doc:` status label, so the refusal is visible without opening a
/// log. The marker lets promotion clear only this diagnostic, never a route
/// failure the plugin itself saved.
pub const RESEED_STRUCTURE_REFUSAL_HEADER: &str =
    "Error: agent-doc refused to adopt the editor buffer as this document's canonical text: ";

impl RetainedReseedStructure {
    fn observe(was_pending: bool, hub: &RelayHub) -> Self {
        if !was_pending {
            return Self::Unchanged;
        }
        if !hub.retained_replica_reseed_pending() {
            return Self::Promoted;
        }
        hub.retained_replica_reseed_structural_refusal()
            .map_or(Self::Unchanged, Self::Refused)
    }

    fn surface(&self, file: &Path, source: &str) {
        match self {
            Self::Unchanged => {}
            Self::Refused(reason) => surface_component_structure_refusal(
                file,
                "crdt_replica_reseed_structural_refused",
                source,
                reason,
                "action=keep_reseed_fence canonical=not_adopted",
            ),
            Self::Promoted => clear_component_structure_refusal(
                file,
                "crdt_replica_reseed_structural_cleared",
                source,
                "action=reseed_promoted",
            ),
        }
    }
}

/// ops.log event for a live editor update that removed a component marker
/// and broke the pairing (`#componentownclose`, live path).
pub const LIVE_STRUCTURE_FENCED_EVENT: &str = "crdt_replica_update_component_structure_fenced";

/// `#componentownclose` (live path): what one relay ingest did to the hub's
/// live component-structure fence.
#[derive(Debug, Clone, PartialEq, Eq)]
enum LiveComponentStructure {
    /// The fence was not up and is not up.
    Unchanged,
    /// The canonical's markers do not pair: the operator's text is kept, but
    /// nothing adopts it as canonical, snapshot, or commit.
    Fenced(String),
    /// The operator's edit repaired the markers and the canonical was adopted.
    Released,
}

impl LiveComponentStructure {
    fn observe(was_fenced: bool, hub: &RelayHub) -> Self {
        if hub.component_structure_fenced()
            && let Some(reason) = hub.component_structure_refusal()
        {
            return Self::Fenced(reason);
        }
        if was_fenced && !hub.component_structure_fenced() {
            return Self::Released;
        }
        Self::Unchanged
    }

    fn surface(&self, file: &Path, source: &str) {
        match self {
            Self::Unchanged => {}
            Self::Fenced(reason) => surface_component_structure_refusal(
                file,
                "crdt_replica_update_component_markers_removed",
                source,
                reason,
                "action=editor_text_kept canonical=not_adopted commit=refused",
            ),
            Self::Released => clear_component_structure_refusal(
                file,
                "crdt_replica_update_component_markers_repaired",
                source,
                "action=repaired_buffer_adopted",
            ),
        }
    }
}

/// The diagnostic text written for the editor status label.
pub fn reseed_structure_refusal_diagnostic(file: &Path, reason: &str) -> String {
    format!(
        "{RESEED_STRUCTURE_REFUSAL_HEADER}{reason}\n\n{}\n",
        agent_doc_element::element::component_structure_repair_guidance(
            &file.display().to_string(),
            reason,
        )
    )
}

fn surface_component_structure_refusal(
    file: &Path,
    event: &str,
    source: &str,
    reason: &str,
    action: &str,
) {
    let diagnostic = reseed_structure_refusal_diagnostic(file, reason);
    let Some(path) =
        agent_doc_controller::editor_route_error::editor_route_error_path_for_file(file)
    else {
        return;
    };
    // One receipt per distinct refusal, not one per keystroke while the
    // operator is still repairing the markers.
    if std::fs::read_to_string(&path).is_ok_and(|saved| saved == diagnostic) {
        return;
    }
    let written = path
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| std::fs::write(&path, &diagnostic));
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "{event} file={} source={source} reason={} {action} operator_action=repair_component_markers_or_restore_from_last_commit diagnostic={} #componentownclose",
            file.display(),
            reason.split_whitespace().collect::<Vec<_>>().join("_"),
            match written {
                Ok(()) => path.display().to_string(),
                Err(err) => format!("write_failed:{err}"),
            },
        ),
    );
}

fn clear_component_structure_refusal(file: &Path, event: &str, source: &str, action: &str) {
    let Some(path) =
        agent_doc_controller::editor_route_error::editor_route_error_path_for_file(file)
    else {
        return;
    };
    let ours = std::fs::read_to_string(&path)
        .is_ok_and(|saved| saved.starts_with(RESEED_STRUCTURE_REFUSAL_HEADER));
    if ours && std::fs::remove_file(&path).is_ok() {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "{event} file={} source={source} {action} #componentownclose",
                file.display(),
            ),
        );
    }
}

/// ops.log event for a captured editor-op burst that removed a component
/// marker (`#componentownclose`).
pub const EDITOR_OPS_MARKERS_REMOVED_EVENT: &str = "editor_ops_component_markers_removed";

/// ops.log event for a captured editor-op burst that repaired the markers a
/// marker diagnostic named (`#componentownclose`).
pub const EDITOR_OPS_MARKERS_REPAIRED_EVENT: &str = "editor_ops_component_markers_repaired";

/// What [`check_editor_ops_component_markers`] decided about one captured
/// editor-op burst.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditorOpsMarkerCheck {
    /// The burst left the component structure as it was (still sound, still
    /// broken, or broken only by text the operator is still typing).
    Unchanged,
    /// The burst removed a component marker; the `⚠ agent-doc:` marker
    /// diagnostic names the parse failure.
    MarkersRemoved(String),
    /// The burst turned a document whose markers did not pair into one whose
    /// markers do, and any marker diagnostic was cleared.
    MarkersRepaired,
}

impl EditorOpsMarkerCheck {
    /// The FFI return code: `0` unchanged, `1` markers removed (diagnostic
    /// shown), `2` markers repaired (diagnostic cleared).
    pub fn code(&self) -> i32 {
        match self {
            Self::Unchanged => 0,
            Self::MarkersRemoved(_) => 1,
            Self::MarkersRepaired => 2,
        }
    }
}

/// `#componentownclose` (gap 1 of the todo-collapse fix): run the
/// component-marker check on the editor buffer before a captured editor-op
/// burst is recorded.
///
/// The op path carries only offsets and lengths, so nothing downstream of it
/// can see that a deleted range held a component marker. While the editor
/// replica is detached (for example across an install recycle) no relay update
/// carries the edit either, so without this check the operator learns about a
/// deleted `<!-- /agent:NAME -->` only when a later adoption refuses it. The
/// editor reports the text the burst was typed into (`before`) and the buffer
/// it produced (`after`); the check uses [`edit_removed_component_marker`],
/// the live relay fence's own predicate, and surfaces the same `⚠ agent-doc:`
/// marker diagnostic (`.agent-doc/state/editor-route-errors/<doc>.txt`).
///
/// It only warns: the editor text is never changed, and the burst is still
/// recorded. A later burst that makes the markers pair again clears the
/// diagnostic. The diagnostic is written once per distinct refusal, so the
/// relay path and this path never log the same break twice.
pub fn check_editor_ops_component_markers(
    file: &Path,
    before: &str,
    after: &str,
) -> EditorOpsMarkerCheck {
    if edit_removed_component_marker(before, after).is_some() {
        // The diagnostic names the same parse failure the relay fence reports,
        // so both paths write identical text.
        let reason = agent_doc_element::element::component_parse_failure(after)
            .unwrap_or_else(|| "component markers do not pair".to_string());
        surface_component_structure_refusal(
            file,
            EDITOR_OPS_MARKERS_REMOVED_EVENT,
            "editor_ops",
            &reason,
            "action=editor_text_kept warn=edit_time",
        );
        return EditorOpsMarkerCheck::MarkersRemoved(reason);
    }
    if agent_doc_element::element::component_parse_failure(after).is_none()
        && agent_doc_element::element::component_parse_failure(before).is_some()
    {
        clear_component_structure_refusal(
            file,
            EDITOR_OPS_MARKERS_REPAIRED_EVENT,
            "editor_ops",
            "action=repaired_buffer_kept",
        );
        return EditorOpsMarkerCheck::MarkersRepaired;
    }
    EditorOpsMarkerCheck::Unchanged
}

/// Current canonical lineage returned to a newly registered editor.
pub fn current_lineage_for_file(file: &Path) -> Result<Option<String>> {
    with_existing_hub(file, |hub| hub.lineage().to_string())
}

/// Current CRDT history lineage of the document's hub (`#deliverylineagestamp`).
pub fn current_history_lineage_for_file(file: &Path) -> Result<Option<String>> {
    with_existing_hub(file, |hub| hub.history_lineage().to_string())
}

pub fn reconcile_disk_projection_for_file(file: &Path, projection: &[u8]) -> Result<Option<bool>> {
    let file_str = file.display().to_string();
    let authority = authority_for_file(&file_str);
    if !authority.editor_attached() {
        // Headless: no live canonical replica is authoritative; the durable
        // document baseline is sufficient.
        return Ok(None);
    }
    let Some(changed) = with_existing_hub(file, |hub| hub.reconcile_disk_projection(projection))?
    else {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "crdt_disk_demotion_reconcile_deferred file={} authority=multi_replica reason=missing_relay_model",
                file.display(),
            ),
        );
        return Ok(None);
    };
    let changed = changed?;
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "crdt_disk_demotion_reconcile file={} authority=multi_replica disk_added_ops={}",
            file.display(),
            changed
        ),
    );
    Ok(Some(changed))
}

/// Route a settled out-of-band disk change into the live canonical replica — the
/// in-process host seam the controller watcher calls when it observes a
/// `FileWatchChangeObserved` for a document (`plan-crdt-scramble-and-disk-propagation.md`
/// Phase C1). Mirrors [`reconcile_disk_projection_for_file`]: authority-gated,
/// fail-open sync barrier, then the hub method.
///
/// Under [`CrdtAuthority::GitAuthoritative`] (no live editor) there is no live
/// canonical replica to reconcile against — disk is already authoritative and the
/// headless load path owns it — so this returns `Ok(None)`. Under
/// [`CrdtAuthority::MultiReplica`] the disk text is routed through
/// [`RelayHub::apply_disk_change`], returning `Ok(Some(outcome))`.
///
/// The editor-side propagation of a `RebuiltFromDisk` correction still needs the
/// replace-capable delivery (Phase D2) — this seam integrates the change into the
/// canonical replica and reports the outcome; it does not yet push a deletion into
/// the live editor buffer.
pub fn apply_disk_change_for_file(file: &Path, on_disk: &str) -> Result<Option<DiskChangeOutcome>> {
    let authority = authority_for_file(&file.display().to_string());
    if !authority.editor_attached() {
        // Headless: no live canonical replica; the baseline-wins load path owns
        // stale disk. Nothing to reconcile here.
        return Ok(None);
    }
    let Some(outcome) = with_existing_hub(file, |hub| hub.apply_disk_change(on_disk))? else {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "crdt_disk_change_reconcile_deferred file={} authority=multi_replica reason=missing_relay_model",
                file.display(),
            ),
        );
        return Ok(None);
    };
    let outcome = outcome?;
    if matches!(outcome, DiskChangeOutcome::RebuiltFromDisk { live_members } if live_members > 0)
        && let Err(err) = signal_crdt_replica_event(file, CrdtReplicaEventReason::Rebootstrap, 0)
    {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "crdt_replica_event_signal_failed file={} reason=rebootstrap error={err}",
                file.display(),
            ),
        );
    }
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "crdt_disk_change_reconcile file={} authority=multi_replica outcome={outcome:?}",
            file.display(),
        ),
    );
    Ok(Some(outcome))
}

/// Wake every live Lazily editor replica through its process-scoped endpoint.
///
/// This notification is advisory: the durable Lazily outbox remains authoritative
/// and a later observation/reconnect drains it. No filesystem wake sidecar is
/// created, and one unavailable replica cannot fail the canonical transition.
/// What reconciling the hub's replica cache against process liveness found
/// (`#deliveryackcut`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReplicaReconcile {
    /// Members whose editor process is gone. Fully deregistered — the cache
    /// entry was wrong, so it is removed, not tombstoned.
    pub removed_dead: Vec<u64>,
    /// Members that are not ACKing but whose editor process IS alive. These are
    /// not stale cache entries; the process exists and owes us a replica, so the
    /// correct action is to make it re-register (refill), never to drop it.
    pub live_unacked: Vec<u64>,
}

/// Reconcile the per-document replica cache against ground truth
/// (`#deliveryackcut`).
///
/// The hub's member set is a **cache** of which editor replicas exist and are
/// live. When delivery stalls, that cache is what is wrong — so invalidate it
/// against the authority (the editor pid recorded in the replica identity) and
/// refill, rather than parking a zombie entry in it.
///
/// This is the same reconciliation `register_replica_for_file_with_liveness`
/// already performs via [`dead_editor_replica_ids`]; it simply had no trigger
/// except an editor announcing itself, so a stall could never repair it.
///
/// The two outcomes are deliberately different, because the failures are:
/// a dead pid means the entry is garbage and is removed outright, while a live
/// pid with no ACK means a real process with a stale replica, which the caller
/// refills through the existing re-registration nudge.
pub fn reconcile_replicas_against_process_liveness(file: &Path) -> Result<ReplicaReconcile> {
    reconcile_replicas_against_liveness_with(file, agent_doc_reliable_sync_io::process_pid_is_live)
}

/// Errors here are never retried, and that is deliberate. Since
/// `#relaylockpoison` the registries use `parking_lot`, which does not poison,
/// so the only remaining failure is
/// [`agent_doc_fs::document_state_hash`] failing to canonicalize — the document
/// was deleted or renamed mid-write. Retrying cannot conjure it back, and the
/// enclosing write already fails closed on a vanished document.
///
/// Retry that *is* useful happens one level up: this runs at the ACK deadline of
/// a single write attempt, and the CRDT write convergence loop retries the whole
/// attempt under its own backoff, which re-runs this reconciliation.
fn reconcile_replicas_against_liveness_with(
    file: &Path,
    is_pid_live: impl Fn(u32) -> bool,
) -> Result<ReplicaReconcile> {
    let document_hash = agent_doc_fs::document_state_hash(file)?;
    let dead = dead_editor_replica_ids(&document_hash, is_pid_live)?;
    // Lock order matches `register_replica_for_file_with_liveness`: take the
    // metadata lock, release it, then take the hub lock. Never both at once, so
    // registration and reconciliation cannot deadlock each other.
    let outcome = with_existing_hub(file, |hub| {
        let mut removed_dead = Vec::new();
        for client_id in &dead {
            if hub.deregister(*client_id) {
                removed_dead.push(*client_id);
            }
        }
        let live_unacked = hub
            .delivery_snapshot()
            .into_iter()
            .filter(|entry| entry.live && entry.pending_updates > 0)
            .map(|entry| entry.client_id)
            .collect::<Vec<_>>();
        ReplicaReconcile {
            removed_dead,
            live_unacked,
        }
    })?
    .unwrap_or_default();
    // Forget every DEAD identity, not just the ones the hub still held. Gating
    // this on `removed_dead` stranded an identity whose hub member was already
    // gone: the next pass re-detects it as dead, `deregister` returns false, so
    // `removed_dead` is empty and the forget never runs again. Draining `dead`
    // is idempotent and self-healing instead.
    for client_id in &dead {
        forget_replica_identity(&document_hash, *client_id)?;
    }
    Ok(outcome)
}

/// Whether every live replica for `file` has drained its fan-out
/// (`#deliveryackcut`), or `None` when this process hosts no hub for `file`.
///
/// The `None` is the point. This used to answer `Ok(true)` — "converged" — for a
/// document the calling process cannot observe at all, because `hub_registry` is a
/// process-local static and a CLI asking its own registry finds nothing. That is
/// absence coerced into the most dangerous available answer: a caller learns
/// "delivery finished" about a hub living in another process, which may still have
/// unacked fan-out queued.
///
/// It is *not* the same shape as `LivenessProjection::pid_alive`'s presumed-alive
/// default, which is deliberate and has the 500ms process-exit watcher reaping
/// behind it. Nothing reaps behind this one, so the honest answer is `None` and the
/// caller decides. Cross-process consumers should ask the controller — see
/// `project_controller::await_delivery_convergence_for_file`.
pub fn delivery_converged_for_file(file: &Path) -> Result<Option<bool>> {
    with_existing_hub(file, |hub| hub.delivery_converged())
}

/// Whether every live replica has supplied visible projection proof for every
/// queued update, or `None` when this process hosts no hub for `file`.
///
/// Unlike [`delivery_converged_for_file`], this never treats a bounded
/// non-convergence release as success. Persistence and retained-closeout code
/// must use this strict witness; admission may use the bounded barrier.
pub fn visible_delivery_projected_for_file(file: &Path) -> Result<Option<bool>> {
    with_existing_hub(file, |hub| hub.visible_delivery_projected())
}

/// `#lazily-hot-path` Theme A — [`RelayHub::delivery_convergence_witness`] for `file`,
/// or `None` when this process hosts no hub for it.
///
/// Deliberately **not** defaulted to "converged" the way
/// [`delivery_converged_for_file`] is: a witness is a suppression key, and inventing
/// a version for a hub that does not exist here would let a caller conclude "nothing
/// changed" about a document it cannot observe at all. `hub_registry` is a
/// process-local static, so an absent hub means *ask the process that owns it* — the
/// CLI-side retry loops (compact's commit-observe and CRDT-merge retries) therefore
/// need a controller-side await, exactly like the visible-write receipt push, rather
/// than a direct call to this function.
pub fn delivery_convergence_witness_for_file(
    file: &Path,
) -> Result<Option<agent_doc_document_realtime::crdt_relay::DeliveryConvergenceWitness>> {
    with_existing_hub(file, |hub| hub.delivery_convergence_witness())
}

/// Await the delivery-convergence cell without polling the per-document hub.
///
/// With `after_version`, this is a revision-cursor subscription: it returns as
/// soon as the cell differs from the caller's observation (or is converged).
/// Without a cursor, it preserves the older "await convergence until deadline"
/// contract used by compact/preflight. `None` remains the honest answer when
/// this process does not host the document hub.
pub fn await_delivery_convergence_for_file(
    file: &Path,
    after_version: Option<u64>,
    wait: std::time::Duration,
) -> Result<Option<agent_doc_document_realtime::crdt_relay::DeliveryConvergenceWitness>> {
    let document_hash = agent_doc_fs::document_state_hash(file)?;
    let deadline = std::time::Instant::now().checked_add(wait);

    loop {
        let Some(handle) = hub_handle(&document_hash) else {
            return Ok(None);
        };
        let (witness, subscription) = {
            let hub = handle.lock();
            (
                hub.delivery_convergence_witness(),
                hub.delivery_convergence_subscription(),
            )
        };

        if witness.converged
            || after_version.is_some_and(|after| witness.version != after)
            || wait.is_zero()
        {
            return Ok(Some(witness));
        }

        let Some(deadline) = deadline else {
            subscription.wait_for_change(witness.version, wait);
            continue;
        };
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        let slice = barrier_wait_charge_slice(remaining);
        if remaining.is_zero() || !subscription.wait_for_change(witness.version, slice) {
            // `#silentreplicabarrier`: the wait reached its deadline without the
            // delivery epoch moving, so nothing was delivered, ACKed, enqueued or
            // disconnected while we parked. That is the one observation that
            // distinguishes a replica which is slowly converging from one that has
            // stopped answering entirely, so charge it against the live barrier
            // holders. A replica that merely pulls without ACKing clears this
            // streak and stays bounded by `MAX_REDELIVERIES_WITHOUT_ACK` instead.
            let (released, recoveries) = {
                let mut hub = handle.lock();
                let released = hub.charge_barrier_wait_without_progress();
                let delivery = hub.delivery_snapshot();
                let mut recoveries = Vec::new();
                for client_id in &released {
                    if hub.claim_nonconverging_recovery(*client_id)? {
                        let redeliveries_without_ack = delivery
                            .iter()
                            .find(|entry| entry.client_id == *client_id)
                            .map(|entry| entry.redeliveries_without_ack)
                            .unwrap_or_default();
                        recoveries.push((*client_id, redeliveries_without_ack));
                    }
                }
                (released, recoveries)
            };
            if !released.is_empty() {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "crdt_replica_barrier_released_without_progress file={} clients={} waits={}",
                        file.display(),
                        released
                            .iter()
                            .map(u64::to_string)
                            .collect::<Vec<_>>()
                            .join(","),
                        agent_doc_document_realtime::crdt_relay::MAX_BARRIER_WAITS_WITHOUT_PROGRESS,
                    ),
                );
            }
            // `#silentreplicabarrier`: unlike a pull-then-stall replica, a
            // completely silent member can never reach the pull-side recovery
            // hook. The bounded waiter is the observer that proved the stall,
            // so it must also send the one-shot rebuild request.
            for (client_id, redeliveries_without_ack) in recoveries {
                signal_nonconverging_replica_recovery(
                    file,
                    client_id,
                    redeliveries_without_ack,
                    "barrier_wait",
                );
            }
            // `#silentbarrierneverreleases`: one expired wait used to charge once
            // and return, so the 12-charge allowance needed TWELVE separate await
            // calls. Preflight makes one (3.4s) and then defers, which made the
            // release unreachable in practice —
            // `crdt_replica_barrier_released_without_progress` had never once
            // fired across 11.9 MB of ops history while a silent editor held
            // closeout until the operator restarted the IDE. Measured 2026-09-20
            // on `src/sample-app/tasks/sample-session.md`: ZERO replica
            // pulls between 19:41:00Z and 19:47:28Z, `delivery_version` frozen at
            // 60 from 19:41:46Z to 19:44:45Z, cleared only by the IDE restart at
            // 19:44:32Z.
            //
            // Each slice is still a real expired convergence wait that observed
            // no delivery-epoch movement — the same observation, spent across the
            // caller's whole budget instead of one call. A replica that is merely
            // slow moves the epoch and exits the loop above; only total silence
            // accumulates charges.
            //
            // Safe to make reachable only because the release is now firewalled
            // from being read as an editor receipt: it flips `delivery_converged`
            // (availability) but never `visible_delivery_projected`, and the
            // serialized-atomic-write path gates its "editor acknowledged" branch
            // on the latter.
            if released.is_empty() && slice < remaining {
                continue;
            }
            return delivery_convergence_witness_for_file(file);
        }
    }
}

/// Await the next delivery-cell revision even when the availability barrier is
/// already converged.
///
/// Strict persistence callers cannot use convergence as a terminal condition:
/// a silent-replica release makes that barrier true without manufacturing the
/// later visible-editor ACK. This subscription observes only the revision edge
/// and never charges or releases the availability barrier.
pub fn await_delivery_revision_change_for_file(
    file: &Path,
    after_version: u64,
    wait: std::time::Duration,
) -> Result<Option<agent_doc_document_realtime::crdt_relay::DeliveryConvergenceWitness>> {
    let document_hash = agent_doc_fs::document_state_hash(file)?;
    let Some(handle) = hub_handle(&document_hash) else {
        return Ok(None);
    };
    let deadline = std::time::Instant::now().checked_add(wait);
    loop {
        let (witness, subscription) = {
            let hub = handle.lock();
            (
                hub.delivery_convergence_witness(),
                hub.delivery_convergence_subscription(),
            )
        };
        if witness.version != after_version || wait.is_zero() {
            return Ok(Some(witness));
        }
        let remaining = deadline
            .map(|deadline| deadline.saturating_duration_since(std::time::Instant::now()))
            .unwrap_or(wait);
        if remaining.is_zero() || !subscription.wait_for_change(after_version, remaining) {
            return delivery_convergence_witness_for_file(file);
        }
    }
}

/// How long one charged sub-wait parks for (`#silentbarrierneverreleases`).
///
/// Sized so a caller spending its whole budget can exhaust
/// [`MAX_BARRIER_WAITS_WITHOUT_PROGRESS`] charges inside a single await, with a
/// floor so a tiny budget cannot spin.
fn barrier_wait_charge_slice(remaining: std::time::Duration) -> std::time::Duration {
    const MIN_SLICE: std::time::Duration = std::time::Duration::from_millis(50);
    let slices =
        agent_doc_document_realtime::crdt_relay::MAX_BARRIER_WAITS_WITHOUT_PROGRESS.max(1) + 1;
    (remaining / slices).max(MIN_SLICE).min(remaining)
}

pub fn signal_crdt_replica_event(
    file: &Path,
    reason: CrdtReplicaEventReason,
    targets: usize,
) -> Result<()> {
    signal_crdt_replica_event_counting(file, reason, targets).map(|_| ())
}

/// [`signal_crdt_replica_event`] reporting how many live editor registrations
/// were actually notified.
///
/// `#ensurereregister` — the unit-returning form cannot distinguish "asked every
/// live editor to re-register" from "there was nobody to ask": with an empty
/// registration list the send loop simply never runs and it still returns
/// `Ok(())`, which callers log as `reregister=requested`. That false-positive
/// diagnostic is actively misleading during a missing-replica wedge, because it
/// reads as "the binary nudged the editor and the editor ignored it" and points
/// diagnosis at the editor plugin when in fact no message was ever sent.
/// How a replica-event signal resolved (`#mrnh`).
///
/// `notified` alone cannot distinguish "the liveness plane holds no
/// registration" from "registrations exist but every delivery failed" — both
/// are `0`. Those demand opposite responses, and conflating them sent this
/// investigation after payload size and generation fencing when the plane
/// already reported `live_editors=1`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ReplicaSignalRoute {
    pub editor_id: String,
    pub editor_pid: u64,
}

/// A live route whose build-mismatch recovery was definitively refused.
///
/// This preserves the typed refusal emitted by the IPC adapter so terminal
/// guidance does not have to infer it from an ops-log line.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ReplicaSignalBuildMismatchRefusal {
    pub route: ReplicaSignalRoute,
    pub refusal: agent_doc_ipc_io::BuildMismatchRecoveryRefusal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplicaSignalOutcome {
    /// Distinct live editor routes discovered from reliable-sync liveness and
    /// the CRDT replica registry.
    pub found: usize,
    /// Registrations an IPC message or build-mismatch recovery request was
    /// successfully delivered to.
    pub notified: usize,
    /// Routes rejected specifically because sender and listener builds differ
    /// and the reload-only compatibility request also failed.
    pub build_mismatches: Vec<ReplicaSignalRoute>,
    pub build_mismatch_refusals: Vec<ReplicaSignalBuildMismatchRefusal>,
    /// Live native-save registrations fenced before delivery because their
    /// reported plugin generation did not exactly match this controller.
    pub generation_mismatches: usize,
    /// Routes whose listener ANSWERED and explicitly rejected the event.
    ///
    /// Distinct from every other zero-delivery shape: a rejection proves the
    /// endpoint is alive and will not serve this document, so retrying it cannot
    /// succeed, whereas an absent or timing-out endpoint should be retried. The
    /// two used to be indistinguishable — both produced `notified == 0` — which
    /// left the authority resolver holding an attachment latch it could never
    /// open. See `formal/tla/EditorReplicaStrand.tla`.
    pub definitive_refusals: usize,
    /// Routes whose socket pathname was absent and whose owning process no
    /// longer exists. Unlike a generic missing socket, this pair is proof that
    /// the endpoint cannot still serve the document.
    pub dead_endpoints: Vec<ReplicaSignalRoute>,
    /// Delivery was intentionally not attempted because the shared durable
    /// transport-health policy currently treats this endpoint as unregistered.
    /// The bounded probe window will later admit one request; until then this
    /// must not be mistaken for a fresh network failure or another refusal.
    pub endpoint_unregistered: bool,
}

/// Result of one native-editor save request.
///
/// A `projection_changed` receipt is deliberately not a definitive endpoint
/// refusal: the editor is alive and is protecting a newer visible cut.  It is
/// nevertheless a different recovery state from a timeout or transport fault.
/// Keep that typed fact beside the ordinary signal counts so the retained
/// persistence Effect can bound its visible-buffer reconciliation without
/// parsing an ops-log line or treating every delivery failure as operator
/// text drift.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeSaveOutcome {
    pub signal: ReplicaSignalOutcome,
    pub projection_unconverged: usize,
    /// Bridge routes (`editors/EDITOR-API.md` section 3.8) whose save request
    /// is staged for their next pull and whose client has not answered it
    /// yet. Not a delivery failure: the receipt arrives asynchronously.
    pub awaiting_receipts: usize,
}

impl NativeSaveOutcome {
    /// [`ReplicaSignalOutcome::classify`], except that a save no route has
    /// applied yet, with a bridge receipt still owed, is
    /// [`ReplicaSignalClass::AwaitingReceipt`] rather than a delivery failure.
    pub fn classify(&self) -> ReplicaSignalClass {
        if self.awaiting_receipts > 0
            && self.signal.notified == 0
            && !self.signal.endpoint_unregistered
        {
            return ReplicaSignalClass::AwaitingReceipt(self.awaiting_receipts);
        }
        self.signal.classify()
    }

    pub fn diagnosis(&self) -> String {
        self.classify().token()
    }
}

impl std::ops::Deref for NativeSaveOutcome {
    type Target = ReplicaSignalOutcome;

    fn deref(&self) -> &Self::Target {
        &self.signal
    }
}

/// Fold one completed replica/native-save delivery attempt into the shared
/// editor transport-health machine. The network loop itself never retries:
/// this is one bounded effect after the attempt, so health accounting adds no
/// IPC latency or blocking retry path.
/// Health label of the native-save transport; its success is the only
/// replica-side signal that proves the requested revision reached disk.
const NATIVE_EDITOR_SAVE_TRANSPORT: &str = "native_editor_save_request";

fn native_save_projection_unconverged(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        agent_doc_ipc_protocol::classify_socket_delivery_failure(cause.to_string())
            == Some(agent_doc_ipc_protocol::SocketDeliveryFailure::ProjectionUnconverged)
    })
}

/// Classify the aggregate relay result for transport-health accounting.
///
/// An exhausted build mismatch is still definitive for authority recovery: the
/// old listener cannot serve the new controller. It is not evidence that the
/// endpoint refuses this document, though, so it resets an older refusal run as
/// an unsupported transport generation instead of extending it (GH #284).
fn replica_signal_transport_health_failure(
    outcome: &ReplicaSignalOutcome,
) -> Option<agent_doc_ipc_protocol::SocketDeliveryFailure> {
    let document_refusals = outcome
        .definitive_refusals
        .saturating_sub(outcome.build_mismatches.len());
    if document_refusals > 0 {
        Some(agent_doc_ipc_protocol::SocketDeliveryFailure::Rejected)
    } else if !outcome.build_mismatches.is_empty() {
        Some(agent_doc_ipc_protocol::SocketDeliveryFailure::Unsupported)
    } else {
        None
    }
}

fn record_replica_signal_transport_health(
    file: &Path,
    delivery_id: Option<&str>,
    transport: &str,
    outcome: &ReplicaSignalOutcome,
) -> Result<()> {
    let project_root = agent_doc_project_root_io::resolve_ipc_project_root(file);
    if outcome.notified > 0 {
        // An exact native-save receipt is visible-delivery proof: the editor
        // persisted the requested revision, so the whole episode recovers.
        if transport == NATIVE_EDITOR_SAVE_TRANSPORT {
            return agent_doc_editor_transport_health_io::clear_after_proven_delivery(
                &project_root,
                file,
                transport,
            );
        }
        // `#crosstransportclear`: any other success (a replica-notify ACK)
        // recovers only its own transport's refusal run. Deleting the row on
        // that ACK reset a refusing native-save endpoint's run to 1 on every
        // retry, so it never degraded and the session wedged.
        agent_doc_editor_transport_health_io::note_transport_success(
            &project_root,
            file,
            transport,
        )?;
        return Ok(());
    }
    let Some(failure) = replica_signal_transport_health_failure(outcome) else {
        return Ok(());
    };
    let degraded = agent_doc_editor_transport_health_io::record_failure(
        &project_root,
        file,
        delivery_id,
        transport,
        failure,
        |consecutive_failures| {
            agent_doc_supervisor::lifecycle::write_wedged_from_ipc_failures(
                consecutive_failures,
                true,
                agent_doc_ipc_protocol::EDITOR_TRANSPORT_DEGRADE_FAILURE_THRESHOLD,
            )
        },
    )?;
    if degraded {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "replica_signal_transport_degraded file={} transport={} definitive_refusals={} action=supervisor_observes_editor_transport_health",
                file.display(),
                transport,
                outcome.definitive_refusals,
            ),
        );
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NativeSaveGenerationMismatch {
    route: ReplicaSignalRoute,
    editor_kind: String,
    running: String,
    /// Oldest plugin generation that speaks this binary's native-save protocol.
    protocol_floor: String,
    /// [`agent_doc_reliable_sync_io::liveness::NativeSaveCompatibility::token`].
    reason: &'static str,
}

/// A live registration of an `editor-lsp` bridge kind that advertises
/// `lazily_transport_receipts_v1`: its native save is a staged request and a
/// typed receipt, not a PID-scoped `persist_current`.
fn bridge_receipt_registration(
    registration: &agent_doc_reliable_sync_io::liveness::EditorRegistration,
) -> bool {
    agent_doc_document_realtime::editor_contract::BridgeEditorKind::parse(&registration.editor_kind)
        .is_some()
        && agent_doc_document_realtime::editor_contract::has_capability(
            &registration.capabilities,
            agent_doc_document_realtime::editor_contract::LAZILY_TRANSPORT_RECEIPTS_CAPABILITY,
        )
}

fn native_save_capable_editor_kind(editor_kind: &str) -> bool {
    matches!(
        editor_kind.trim().to_ascii_lowercase().as_str(),
        "jetbrains" | "intellij" | "idea" | "jb" | "vscode" | "vs-code" | "code"
    )
}

fn suppressed_native_save_outcome(
    endpoint_unregistered: bool,
    found: usize,
    generation_mismatches: usize,
) -> Option<ReplicaSignalOutcome> {
    endpoint_unregistered.then(|| ReplicaSignalOutcome {
        found,
        notified: 0,
        build_mismatches: Vec::new(),
        build_mismatch_refusals: Vec::new(),
        generation_mismatches,
        definitive_refusals: 0,
        dead_endpoints: Vec::new(),
        endpoint_unregistered: true,
    })
}

/// Split liveness-plane registrations into those whose editor process is live
/// and those whose process has exited (GH 90). Pure apart from `is_live`.
fn partition_live_editor_registrations(
    registrations: Vec<agent_doc_reliable_sync_io::liveness::EditorRegistration>,
    is_live: impl Fn(u32) -> bool,
) -> (
    Vec<agent_doc_reliable_sync_io::liveness::EditorRegistration>,
    Vec<agent_doc_reliable_sync_io::liveness::EditorRegistration>,
) {
    registrations
        .into_iter()
        .partition(|registration| u32::try_from(registration.pid).ok().is_some_and(&is_live))
}

fn generation_fenced_native_save_routes(
    registrations: Vec<agent_doc_reliable_sync_io::liveness::EditorRegistration>,
) -> (Vec<ReplicaSignalRoute>, Vec<NativeSaveGenerationMismatch>) {
    let mut routes = HashSet::new();
    let mut mismatches = Vec::new();
    for registration in registrations {
        // Zed currently persists through LSP didSave and intentionally has no
        // PID-scoped persist_current endpoint. Unknown/staged adapters cannot
        // acquire a disk-writing effect merely by minting a replica identity.
        if !native_save_capable_editor_kind(&registration.editor_kind) {
            continue;
        }
        let route = ReplicaSignalRoute {
            editor_id: registration.editor_id,
            editor_pid: registration.pid,
        };
        // GH #236: admit by native-save protocol compatibility. Comparing with
        // the primary classic package version alone fenced the distinct
        // release-paired 262 and 263 packages.
        let compatibility = agent_doc_reliable_sync_io::liveness::editor_native_save_compatibility(
            &registration.editor_kind,
            &registration.editor_version,
        );
        if compatibility.admits_native_save() {
            routes.insert(route);
            continue;
        }
        let Some(floor) = compatibility.floor() else {
            continue;
        };
        mismatches.push(NativeSaveGenerationMismatch {
            route,
            editor_kind: registration.editor_kind,
            running: registration.editor_version,
            protocol_floor: floor.to_string(),
            reason: compatibility.token(),
        });
    }
    let mut routes = routes.into_iter().collect::<Vec<_>>();
    routes.sort_by(|left, right| {
        (left.editor_pid, left.editor_id.as_str())
            .cmp(&(right.editor_pid, right.editor_id.as_str()))
    });
    (routes, mismatches)
}

/// Ask one live replica endpoint to persist the exact visible editor revision.
///
/// Routes come only from generation-bearing reliable-sync registrations. A
/// replica identity is sufficient for CRDT notification, but never for a
/// disk-writing effect. Delivery stops after the first terminal editor receipt:
/// disk is a single projection and a save from every collaborative head would
/// add no evidence.
pub fn request_native_save_for_current_projection(
    file: &Path,
    expected_content_hash: &str,
    expected_content_len: usize,
) -> Result<NativeSaveOutcome> {
    let canonical = file.canonicalize().unwrap_or_else(|_| file.to_path_buf());
    let _ = reliable_sync_editor_live_for_file(&canonical);
    // A supervisor can outlive the editor backend that was current when its
    // process-local projection was first hydrated. Advance from the shared
    // durable journal before every delivery attempt so route selection observes
    // backend closes/restarts without requiring a supervisor re-exec (#169).
    refresh_durable_liveness(&canonical)?;
    let document_hash = agent_doc_hash::document_id_for_path(&canonical);
    // GH 90: re-resolved on every attempt, and filtered on pid liveness BEFORE
    // the generation fence. A long-lived process's liveness projection can
    // still hold a registration whose editor process exited (nothing publishes
    // editor death into that plane), and the fence used to report that dead
    // pid's old plugin version as the blocker — "align the installed editor
    // plugin" against a plugin that was already aligned in the only live
    // editor. `live_replica_signal_routes` already filters the same way.
    let (registrations, dead_registrations) = partition_live_editor_registrations(
        agent_doc_reliable_sync_io::global_liveness_plane()
            .lock()
            .projection()
            .live_registrations(&document_hash),
        agent_doc_reliable_sync_io::process_pid_is_live,
    );
    for dead in &dead_registrations {
        agent_doc_ops_log_io::log_op(
            &canonical,
            &format!(
                "native_editor_save_dead_registration_skipped file={} editor_pid={} editor_id={} editor_kind={} running={} content_hash={} reason=editor_process_not_live",
                canonical.display(),
                dead.pid,
                dead.editor_id,
                dead.editor_kind,
                dead.editor_version,
                expected_content_hash,
            ),
        );
    }
    // `editors/EDITOR-API.md` section 3.8: a bridge on the liveness plane has
    // no PID-scoped endpoint; its save is staged for its next pull and
    // answered by a typed receipt (`sidecar_persist`).
    let (bridge_registrations, registrations): (Vec<_>, Vec<_>) = registrations
        .into_iter()
        .partition(bridge_receipt_registration);
    let (routes, generation_mismatches) = generation_fenced_native_save_routes(registrations);

    let found = routes.len() + generation_mismatches.len() + bridge_registrations.len();
    let project_root = agent_doc_project_root_io::resolve_ipc_project_root(&canonical);
    // The durable refusal run is the endpoint-admission authority shared with
    // socket writes. Re-sending persist_current while this verdict is active
    // can only ask the same listener to repeat its explicit NO and, worse,
    // moves the refusal timestamp so the bounded probe window never opens.
    // Return a typed suppressed outcome; the retained controller keeps the
    // exact projection durable while session-check surfaces the operator gate.
    if let Some(outcome) = suppressed_native_save_outcome(
        agent_doc_editor_transport_health_io::endpoint_unregistered(&project_root, &canonical)
            .unwrap_or(false),
        found,
        generation_mismatches.len(),
    ) {
        agent_doc_ops_log_io::log_op(
            &canonical,
            &format!(
                "native_editor_save_request_skipped file={} content_hash={} routes_found={} reason=endpoint_unregistered_after_refusals threshold={} action=await_bounded_probe_or_endpoint_recovery",
                canonical.display(),
                expected_content_hash,
                found,
                agent_doc_ipc_protocol::EDITOR_ENDPOINT_UNREGISTER_REFUSAL_THRESHOLD,
            ),
        );
        return Ok(NativeSaveOutcome {
            signal: outcome,
            projection_unconverged: 0,
            awaiting_receipts: 0,
        });
    }
    let mut notified = 0usize;
    let mut native_save_definitive_refusals = 0usize;
    let mut projection_unconverged = 0usize;
    let mut build_mismatches = Vec::new();
    for mismatch in &generation_mismatches {
        agent_doc_ops_log_io::log_op(
            &canonical,
            &format!(
                "native_editor_save_request_generation_deferred file={} editor_pid={} editor_id={} editor_kind={} running={} native_save_protocol_floor={} content_hash={} reason=plugin_generation_mismatch compatibility={} fallback=exact_disk",
                canonical.display(),
                mismatch.route.editor_pid,
                mismatch.route.editor_id,
                mismatch.editor_kind,
                mismatch.running,
                mismatch.protocol_floor,
                expected_content_hash,
                mismatch.reason,
            ),
        );
    }
    for route in routes {
        match agent_doc_ipc_io::send_persist_current_to_editor(
            &project_root,
            route.editor_pid,
            &route.editor_id,
            &canonical.to_string_lossy(),
            expected_content_hash,
            expected_content_len,
        ) {
            Ok(true) => {
                notified = 1;
                break;
            }
            Ok(false) => {
                agent_doc_ops_log_io::log_op(
                    &canonical,
                    &format!(
                        "native_editor_save_request_rejected file={} editor_pid={} editor_id={} content_hash={} content_len={} reason=editor_receipt_rejected",
                        canonical.display(),
                        route.editor_pid,
                        route.editor_id,
                        expected_content_hash,
                        expected_content_len,
                    ),
                );
            }
            Err(error) => {
                if native_save_projection_unconverged(&error) {
                    projection_unconverged += 1;
                }
                if agent_doc_ipc_io::is_ipc_build_mismatch_error(&error) {
                    build_mismatches.push(route.clone());
                }
                if agent_doc_ipc_io::is_ipc_receipt_rejected_error(&error) {
                    native_save_definitive_refusals += 1;
                }
                agent_doc_ops_log_io::log_op(
                    &canonical,
                    &format!(
                        "native_editor_save_request_deferred file={} editor_pid={} content_hash={} error={error:#}",
                        canonical.display(),
                        route.editor_pid,
                        expected_content_hash,
                    ),
                );
            }
        }
    }
    let mut awaiting_receipts = 0usize;
    if notified == 0 {
        for registration in &bridge_registrations {
            let answer = sidecar_persist::bridge_native_save(
                &canonical,
                &registration.editor_id,
                expected_content_hash,
                expected_content_len,
            );
            let reason = match answer {
                sidecar_persist::BridgeNativeSave::Answered(
                    sidecar_persist::SidecarPersistOutcome::Saved,
                ) => {
                    notified = 1;
                    "bridge_receipt_saved"
                }
                // The buffer shows another revision: the editor is protecting
                // a newer visible cut, which is not a refusal of the document.
                sidecar_persist::BridgeNativeSave::Answered(
                    sidecar_persist::SidecarPersistOutcome::Rejected,
                ) => {
                    projection_unconverged += 1;
                    "bridge_receipt_rejected"
                }
                sidecar_persist::BridgeNativeSave::Answered(
                    sidecar_persist::SidecarPersistOutcome::Deferred,
                ) => "bridge_receipt_deferred",
                sidecar_persist::BridgeNativeSave::AwaitingReceipt => {
                    awaiting_receipts += 1;
                    "bridge_receipt_awaited"
                }
                // The registration names receipts only while its client saves
                // on request, so a missing opt-in here is this process's
                // view, not the bridge's: the sidecar registry is local to the
                // controller, which stages the request on its own retry (or
                // once the bridge registers with a relaunched controller).
                sidecar_persist::BridgeNativeSave::NotMember => {
                    awaiting_receipts += 1;
                    "bridge_receipt_owed_to_controller"
                }
            };
            agent_doc_ops_log_io::log_op(
                &canonical,
                &format!(
                    "native_editor_save_request_bridge file={} editor_pid={} editor_id={} editor_kind={} content_hash={} content_len={} outcome={reason}",
                    canonical.display(),
                    registration.pid,
                    registration.editor_id,
                    registration.editor_kind,
                    expected_content_hash,
                    expected_content_len,
                ),
            );
            if notified > 0 {
                break;
            }
        }
    }
    let outcome = ReplicaSignalOutcome {
        found,
        notified,
        build_mismatches,
        build_mismatch_refusals: Vec::new(),
        generation_mismatches: generation_mismatches.len(),
        definitive_refusals: native_save_definitive_refusals,
        dead_endpoints: Vec::new(),
        endpoint_unregistered: false,
    };
    record_replica_signal_transport_health(
        &canonical,
        Some(expected_content_hash),
        NATIVE_EDITOR_SAVE_TRANSPORT,
        &outcome,
    )?;
    Ok(NativeSaveOutcome {
        signal: outcome,
        projection_unconverged,
        awaiting_receipts,
    })
}

/// How a signal outcome classifies, independent of its printed token.
///
/// `#refusedreceiptveto`: the token and the action a caller must take were
/// derived separately, and only the token was ever computed. So
/// `definitively_refused_by_all` — whose own documentation says the caller must
/// "stop treating the endpoint as serving this document" — was logged and
/// discarded, and the refused replica kept vetoing the visible-delivery receipt
/// forever. Deriving both from one classification is what stops them drifting
/// apart again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplicaSignalClass {
    /// No registration was found at all: a stale-attachment wedge inside
    /// agent-doc.
    NoLiveRegistration,
    /// Every live route was fenced because its plugin is older than the
    /// native-save protocol floor (GH #236: not merely a different package
    /// version). The retained write keeps its exact-disk fallback.
    PluginGenerationMismatch(usize),
    /// The shared refusal-run policy suppressed this targeted delivery until
    /// its bounded probe window opens.
    EndpointUnregistered(usize),
    /// Every live route ANSWERED and refused.
    DefinitivelyRefusedByAll(usize),
    /// Every discovered route is proven not to serve: its listener refused, or
    /// its socket is absent and its owning process no longer exists.
    DefinitivelyUnservedByAll(usize),
    /// Routes exist but none could be reached: a delivery fault.
    DeliveryFailedToAll(usize),
    /// Some, but not all, routes were reached.
    PartiallyRequested { notified: usize, found: usize },
    /// Every discovered route was reached.
    Requested(usize),
    /// No route applied the save yet, and this many bridge routes have it
    /// staged for their next pull and owe its receipt (native save only).
    AwaitingReceipt(usize),
}

/// What the caller must do with a live replica after its recovery signal
/// answered. Pure policy; the adapter applies the effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NonconvergingReplicaDisposition {
    /// A live endpoint accepted the request; leave the replica in the delivery
    /// cut and let the rebuild land.
    AwaitRebuild,
    /// Absent, unreachable, or generation-fenced endpoints are retryable. Leave
    /// the replica alone; a later signal may reach it.
    ///
    /// Must never collapse into [`Self::DropFromDeliveryCut`]: a timeout or a
    /// missing socket owned by a still-live process is not proof the endpoint
    /// stopped serving, and treating it as one would turn this into a silent
    /// `--force-disk`. A missing socket paired with OS process death is classified
    /// separately as definitive unserviceability.
    Retry,
    /// Every route is proven not to serve (answered refusal or dead process).
    /// Retrying cannot succeed, so stop treating the endpoint as serving this
    /// document and drop it from the delivery cut. Modelled as `DropRefusedFromDeliveryCut` in
    /// `formal/tla/VisibleDeliveryReceipt.tla`.
    DropFromDeliveryCut,
}

impl ReplicaSignalOutcome {
    /// Classify this outcome once; [`Self::diagnosis`] and
    /// [`Self::nonconverging_disposition`] both derive from it.
    pub fn classify(&self) -> ReplicaSignalClass {
        if self.endpoint_unregistered {
            return ReplicaSignalClass::EndpointUnregistered(self.found);
        }
        match (self.found, self.notified) {
            (0, _) => ReplicaSignalClass::NoLiveRegistration,
            (found, 0) if self.generation_mismatches == found => {
                ReplicaSignalClass::PluginGenerationMismatch(found)
            }
            // Every live route ANSWERED and refused. This is not a delivery
            // fault and retrying cannot fix it, so it must not share a token
            // with one: the caller's correct response is to stop treating the
            // endpoint as serving this document, not to try again.
            (found, 0) if self.definitive_refusals == found => {
                ReplicaSignalClass::DefinitivelyRefusedByAll(found)
            }
            (found, 0) if self.definitive_refusals + self.dead_endpoints.len() == found => {
                ReplicaSignalClass::DefinitivelyUnservedByAll(found)
            }
            (found, 0) => ReplicaSignalClass::DeliveryFailedToAll(found),
            (found, notified) if notified < found => {
                ReplicaSignalClass::PartiallyRequested { notified, found }
            }
            (_, notified) => ReplicaSignalClass::Requested(notified),
        }
    }

    /// The diagnosis token for ops logs. `found == 0` is a stale-attachment
    /// wedge inside agent-doc; `found > 0` with `notified == 0` is a delivery
    /// failure to a registration that *does* exist.
    pub fn diagnosis(&self) -> String {
        self.classify().token()
    }
}

impl ReplicaSignalClass {
    /// Whether this outcome means no automatic path can converge, so the
    /// operator must inspect the editor endpoint.
    ///
    /// `#refusedsaveopaque`: this question used to be answered by string-matching
    /// diagnosis tokens at the consumer, and the list named
    /// `delivery_failed_to_all` and `no_live_registration` while omitting
    /// `definitively_refused_by_all` — the STRONGEST of the three. "Could not be
    /// reached" and "nothing is registered" asked the operator to look; "was
    /// reached, answered, and refused" reported `operator_action=none`. Observed
    /// 2026-09-28 on `src/haiven-dev/tasks/sdk.md`: `IPC receipt rejected` every
    /// ~90s against `editor_replica_reregister=definitively_refused_by_all:1`
    /// while session-check told the operator the controller owned the next
    /// attempt — true, and useless, because that attempt could never succeed.
    ///
    /// Deriving it from the class by exhaustive match is the point: a new class
    /// cannot default into "nothing to do" by being absent from a token list.
    ///
    /// A generation mismatch remains retryable, but it also needs operator
    /// attention: the plugin is below the native-save protocol floor, and
    /// retrying the same binary/plugin pair cannot change either generation.
    /// It never fails a closeout (GH #236): updating the plugin is not
    /// possible on an IDE build no package covers, so the retained write keeps
    /// its exact-disk fallback while the operator is told what would help.
    pub const fn needs_operator_inspection(self) -> bool {
        match self {
            Self::NoLiveRegistration
            | Self::PluginGenerationMismatch(_)
            | Self::EndpointUnregistered(_)
            | Self::DeliveryFailedToAll(_)
            | Self::DefinitivelyRefusedByAll(_)
            | Self::DefinitivelyUnservedByAll(_) => true,
            Self::PartiallyRequested { .. } | Self::Requested(_) | Self::AwaitingReceipt(_) => {
                false
            }
        }
    }

    /// The diagnosis token for ops logs; [`Self::from_diagnosis_token`]
    /// reads it back.
    pub fn token(self) -> String {
        match self {
            Self::NoLiveRegistration => "no_live_registration".to_string(),
            Self::PluginGenerationMismatch(found) => format!("plugin_generation_mismatch:{found}"),
            Self::EndpointUnregistered(found) => {
                format!("endpoint_unregistered_after_refusals:{found}")
            }
            Self::DefinitivelyRefusedByAll(found) => format!("definitively_refused_by_all:{found}"),
            Self::DefinitivelyUnservedByAll(found) => {
                format!("definitively_unserved_by_all:{found}")
            }
            Self::DeliveryFailedToAll(found) => format!("delivery_failed_to_all:{found}"),
            Self::PartiallyRequested { notified, found } => format!("requested:{notified}/{found}"),
            Self::Requested(notified) => format!("requested:{notified}"),
            Self::AwaitingReceipt(awaiting) => format!("awaiting_receipt:{awaiting}"),
        }
    }

    /// Recover the class from a [`ReplicaSignalOutcome::diagnosis`] token.
    ///
    /// Consumers that only hold the logged string can still ask the typed
    /// question instead of re-deriving it from substrings. Unknown tokens answer
    /// `None` rather than guessing a class.
    pub fn from_diagnosis_token(token: &str) -> Option<Self> {
        let (name, rest) = match token.split_once(':') {
            Some((name, rest)) => (name, Some(rest)),
            None => (token, None),
        };
        // `requested` is the one token with two shapes: `requested:N` for a full
        // fan-out and `requested:N/M` for a partial one. Parsing only the first
        // number collapsed the partial case into the full one — caught by the
        // round-trip test, not by reading the code.
        let counts = |rest: Option<&str>| -> Option<(usize, Option<usize>)> {
            let rest = rest?;
            match rest.split_once('/') {
                Some((notified, found)) => {
                    Some((notified.parse().ok()?, Some(found.parse().ok()?)))
                }
                None => Some((rest.parse().ok()?, None)),
            }
        };
        match name {
            "no_live_registration" => Some(Self::NoLiveRegistration),
            "plugin_generation_mismatch" => Some(Self::PluginGenerationMismatch(counts(rest)?.0)),
            "endpoint_unregistered_after_refusals" => {
                Some(Self::EndpointUnregistered(counts(rest)?.0))
            }
            "definitively_refused_by_all" => Some(Self::DefinitivelyRefusedByAll(counts(rest)?.0)),
            "definitively_unserved_by_all" => {
                Some(Self::DefinitivelyUnservedByAll(counts(rest)?.0))
            }
            "delivery_failed_to_all" => Some(Self::DeliveryFailedToAll(counts(rest)?.0)),
            "awaiting_receipt" => Some(Self::AwaitingReceipt(counts(rest)?.0)),
            "requested" => match counts(rest)? {
                (notified, Some(found)) => Some(Self::PartiallyRequested { notified, found }),
                (notified, None) => Some(Self::Requested(notified)),
            },
            _ => None,
        }
    }
}

impl ReplicaSignalOutcome {
    /// What to do with the non-converging replica this signal was sent for.
    pub fn nonconverging_disposition(&self) -> NonconvergingReplicaDisposition {
        match self.classify() {
            ReplicaSignalClass::DefinitivelyRefusedByAll(_)
            | ReplicaSignalClass::DefinitivelyUnservedByAll(_) => {
                NonconvergingReplicaDisposition::DropFromDeliveryCut
            }
            ReplicaSignalClass::PartiallyRequested { .. }
            | ReplicaSignalClass::Requested(_)
            | ReplicaSignalClass::AwaitingReceipt(_) => {
                NonconvergingReplicaDisposition::AwaitRebuild
            }
            ReplicaSignalClass::NoLiveRegistration
            | ReplicaSignalClass::PluginGenerationMismatch(_)
            | ReplicaSignalClass::EndpointUnregistered(_)
            | ReplicaSignalClass::DeliveryFailedToAll(_) => NonconvergingReplicaDisposition::Retry,
        }
    }
}

/// Signal a replica event, reporting both how many registrations were found and
/// how many were reached. See [`ReplicaSignalOutcome`].
pub fn signal_crdt_replica_event_with_counts(
    file: &Path,
    reason: CrdtReplicaEventReason,
    targets: usize,
) -> Result<ReplicaSignalOutcome> {
    signal_crdt_replica_event_counting_inner(file, reason, targets)
}

pub fn signal_crdt_replica_event_counting(
    file: &Path,
    reason: CrdtReplicaEventReason,
    targets: usize,
) -> Result<usize> {
    signal_crdt_replica_event_counting_inner(file, reason, targets).map(|outcome| outcome.notified)
}

/// [`signal_crdt_replica_event_counting`] without discarding WHY zero routes were
/// notified.
///
/// The counting form collapses "the endpoint answered and refused" into the same
/// `0` as "nothing answered", which is the information loss the attached-replica
/// strand depended on: the caller could only retry, and retrying a refusal never
/// converges. Callers that must decide whether an endpoint still serves a document
/// need the outcome, not the count.
pub fn signal_crdt_replica_event_reporting(
    file: &Path,
    reason: CrdtReplicaEventReason,
    targets: usize,
) -> Result<ReplicaSignalOutcome> {
    signal_crdt_replica_event_counting_inner(file, reason, targets)
}

/// `#jetbrainsreplicaloops`: ask every live editor replica of `file` to roll
/// its visible buffer forward in place onto the exact canonical `expected`
/// names (see [`CrdtReplicaEventReason::EditorVisibleRollForward`]).
pub fn signal_editor_visible_roll_forward(
    file: &Path,
    expected: ReplicaEventExpectedContent<'_>,
) -> Result<ReplicaSignalOutcome> {
    signal_crdt_replica_event_counting_inner_with(
        file,
        CrdtReplicaEventReason::EditorVisibleRollForward,
        0,
        Some(expected),
    )
}

/// The `deliver_crdt_remote` payload for one editor route. `expected` adds the
/// hash fence a roll-forward event carries; every other event omits it, so
/// their wire shape is unchanged.
fn replica_event_payload(
    canonical: &Path,
    reason: CrdtReplicaEventReason,
    targets: usize,
    editor_id: &str,
    editor_pid: u64,
    expected: Option<ReplicaEventExpectedContent<'_>>,
) -> serde_json::Value {
    let mut payload = serde_json::json!({
        "type": agent_doc_ipc_protocol::EditorIntent::DeliverCrdtRemote.as_str(),
        "file": canonical.to_string_lossy(),
        "reason": reason.token(),
        "targets": targets,
        "editor_id": editor_id,
        "editor_pid": editor_pid,
    });
    if let Some(expected) = expected
        && let Some(object) = payload.as_object_mut()
    {
        object.insert(
            "content_hash".to_string(),
            serde_json::Value::String(expected.content_hash.to_string()),
        );
        object.insert(
            "content_len".to_string(),
            serde_json::Value::from(expected.content_len),
        );
    }
    payload
}

fn signal_crdt_replica_event_counting_inner(
    file: &Path,
    reason: CrdtReplicaEventReason,
    targets: usize,
) -> Result<ReplicaSignalOutcome> {
    signal_crdt_replica_event_counting_inner_with(file, reason, targets, None)
}

fn signal_crdt_replica_event_counting_inner_with(
    file: &Path,
    reason: CrdtReplicaEventReason,
    targets: usize,
    expected: Option<ReplicaEventExpectedContent<'_>>,
) -> Result<ReplicaSignalOutcome> {
    let canonical = file.canonicalize().unwrap_or_else(|_| file.to_path_buf());
    let _ = reliable_sync_editor_live_for_file(&canonical);
    // Long-lived supervisors do not receive controller liveness pushes. Advance
    // their process-local projection from the shared durable journal before
    // every signal attempt so a backend restart replaces its old PID route.
    refresh_durable_liveness(&canonical)?;
    let document_hash = agent_doc_hash::document_id_for_path(&canonical);
    let registrations = agent_doc_reliable_sync_io::global_liveness_plane()
        .lock()
        .projection()
        .live_registrations(&document_hash);

    // The CRDT member itself owns the ACK frontier. Its recorded editor
    // identity therefore remains a valid notification route even if the
    // separately-journaled reliable-sync registration was missed or pruned.
    // Union both planes and deduplicate by the process-scoped editor endpoint.
    let liveness_routes = registrations
        .into_iter()
        .map(|registration| ReplicaSignalRoute {
            editor_id: registration.editor_id,
            editor_pid: registration.pid,
        });
    let routes = authoritative_replica_signal_routes(
        liveness_routes,
        live_replica_signal_routes(&document_hash),
    );

    let found = routes.len();
    let project_root = agent_doc_project_root_io::resolve_ipc_project_root(&canonical);
    let mut notified = 0usize;
    let mut definitive_refusals = 0usize;
    let mut dead_endpoints = Vec::new();
    let mut build_mismatches = Vec::new();
    let mut build_mismatch_refusals = Vec::new();
    for route in routes {
        let payload = replica_event_payload(
            &canonical,
            reason,
            targets,
            &route.editor_id,
            route.editor_pid,
            expected,
        );
        match agent_doc_ipc_io::send_message_to_pid_recovering_build_mismatch(
            &project_root,
            route.editor_pid,
            &route.editor_id,
            &payload,
            env!("CARGO_PKG_VERSION"),
        ) {
            Ok(agent_doc_ipc_io::BuildMismatchSendOutcome::Delivered) => {
                notified += 1;
            }
            Ok(agent_doc_ipc_io::BuildMismatchSendOutcome::ReloadRequested) => {
                // A same-version rebuild changes the IPC build identity even
                // though the editor can hot-reload the installed native
                // generation. The original event remains queued in the CRDT
                // frontier and is pulled after editor re-registration.
                notified += 1;
                agent_doc_ops_log_io::log_op(
                    &canonical,
                    &format!(
                        "crdt_replica_build_mismatch_recovery_requested reason={} editor_pid={} action=reload_editor_native",
                        reason.token(),
                        route.editor_pid,
                    ),
                );
            }
            Err(error) => {
                let build_mismatch_recovery_failed =
                    agent_doc_ipc_io::is_ipc_build_mismatch_error(&error);
                if build_mismatch_recovery_failed {
                    build_mismatches.push(route.clone());
                    agent_doc_ops_log_io::log_op(
                        &canonical,
                        &format!(
                            "crdt_replica_build_mismatch_recovery_failed reason={} editor_pid={} error={error:#}",
                            reason.token(),
                            route.editor_pid,
                        ),
                    );
                }
                let refusal = agent_doc_ipc_io::build_mismatch_recovery_refusal(&error);
                if let Some(refusal) = refusal {
                    build_mismatch_refusals.push(ReplicaSignalBuildMismatchRefusal {
                        route: route.clone(),
                        refusal,
                    });
                }
                // A live listener that answers and rejects is a terminal answer,
                // not a deferral. Counting it lets the authority resolver tell
                // "the editor will not serve this document" apart from "nothing
                // answered yet" — the distinction the strand depended on losing.
                // `sender_executable_replaced` is the opposite: the sender is
                // the stale side, so disconnecting the listener's replica is
                // what produces `live_editors=0` while `editor_open=true`.
                let definitive = recovering_send_error_is_definitive(
                    agent_doc_ipc_io::is_ipc_receipt_rejected_error(&error),
                    build_mismatch_recovery_failed,
                    refusal.is_some_and(
                        agent_doc_ipc_io::BuildMismatchRecoveryRefusal::keeps_live_editor_replica,
                    ),
                );
                if definitive {
                    definitive_refusals += 1;
                }
                let dead_endpoint = ipc_socket_absent_for_dead_process(&error, route.editor_pid);
                // Count each route once in the terminal union. A wrapped error
                // can carry both refusal and transport causes.
                if dead_endpoint && !definitive {
                    dead_endpoints.push(route.clone());
                }
                agent_doc_ops_log_io::log_op(
                    &canonical,
                    &format!(
                        "crdt_replica_notify_deferred reason={} editor_pid={} definitive_refusal={definitive} dead_endpoint={dead_endpoint} error={error:#}",
                        reason.token(),
                        route.editor_pid,
                    ),
                );
            }
        }
    }
    let outcome = ReplicaSignalOutcome {
        found,
        notified,
        build_mismatches,
        build_mismatch_refusals,
        generation_mismatches: 0,
        definitive_refusals,
        dead_endpoints,
        endpoint_unregistered: false,
    };
    record_replica_signal_transport_health(
        &canonical,
        Some(reason.token()),
        "crdt_replica_notify",
        &outcome,
    )?;
    Ok(outcome)
}

/// Controller-owned disk-change transition. The watcher already routes through
/// the single project controller, so editor-attached changes are reconciled into
/// Lazily current state in that same serialized transition. No filesystem signal
/// or supervisor poll participates in the hot path.
pub fn route_disk_change_signal(file: &Path, delivery: &WatchDelivery) -> Result<WatchAction> {
    route_disk_change_signal_with(file, delivery, editor_edit_in_flight_for_file)
}

/// The live operator-edit-in-flight fact [`decide_watch_action`] decides on: is
/// any live, open editor holding unsynced edits (`edit_epoch > synced_epoch`)
/// for this document? This is the reliable-sync plane's own signal
/// (`plane_document_in_flight_for_path`), i.e. the exact predicate the policy's
/// doc names.
///
/// `#qtypeclobber`: the policy's only production call site used to pass a
/// hardcoded `false`, so [`WatchAction::DeferForEditSettle`] was unreachable and
/// nothing published the fact the policy decides on. Every disk change
/// reconciled straight through — including the
/// [`DiskChangeOutcome::RebuiltFromDisk`] branch, which re-bootstraps every live
/// editor buffer from disk and therefore reverts operator keystrokes that the
/// editor has not saved yet.
fn editor_edit_in_flight_for_file(file: &str) -> bool {
    agent_doc_reliable_sync_io::plane_document_in_flight_for_path(file).unwrap_or(false)
}

/// [`route_disk_change_signal`] with the operator-edit-in-flight fact injected,
/// so the routing decision is testable without a live reliable-sync plane.
pub fn route_disk_change_signal_with(
    file: &Path,
    delivery: &WatchDelivery,
    editor_edit_in_flight: impl Fn(&str) -> bool,
) -> Result<WatchAction> {
    let file_string = file.display().to_string();
    let authority = authority_for_file(&file_string);
    // Lazily owns edit settlement; the controller serializes this transition.
    let action = decide_watch_action(delivery, authority, editor_edit_in_flight(&file_string));
    match action {
        WatchAction::ReconcileIntoCanonical => {
            let on_disk = std::fs::read_to_string(file).with_context(|| {
                format!("failed to read disk text for reconcile {}", file.display())
            })?;
            let _ = apply_disk_change_for_file(file, &on_disk)?;
        }
        // `#qtypeclobber`: honor the deferral instead of reconciling anyway.
        // Applying here is what reverts operator text: `apply_disk_change`
        // rebuilds canonical from disk for any change the additive delta cannot
        // express and flags every live replica for a replace-capable
        // re-bootstrap, overwriting the very buffer that is still settling. The
        // deferred bytes are not dropped — the watch daemon retains the external
        // disk change as a Lazily user-decision candidate before routing, and a
        // later settled delivery re-decides into `ReconcileIntoCanonical`.
        WatchAction::DeferForEditSettle => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "crdt_disk_change_reconcile_deferred file={} authority=multi_replica                      reason=editor_edit_in_flight (#qtypeclobber)",
                    file.display(),
                ),
            );
        }
        // Detached: disk is already the authority and the baseline-wins load
        // path owns it. Nothing to reconcile against.
        WatchAction::ApplyAsDiskAuthority | WatchAction::None => {}
    }
    Ok(action)
}

#[cfg(test)]
mod tests {
    #[test]
    fn queue_region_observation_accepts_run_and_legacy_queue_markers() {
        let file = std::path::Path::new("session.md");
        let run = "<!-- agent:run interval=1h -->\n- poll\n<!-- /agent:run -->\n";
        let queue = "<!-- agent:queue interval=1h -->\n- poll\n<!-- /agent:queue -->\n";

        assert!(
            super::queue_region_observation(file, run)
                .unwrap()
                .schedule_hint
        );
        assert!(
            super::queue_region_observation(file, queue)
                .unwrap()
                .schedule_hint
        );
    }

    fn rejected_quarantine_test_lock() -> &'static std::sync::Mutex<()> {
        static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
        LOCK.get_or_init(|| std::sync::Mutex::new(()))
    }

    fn seed_rejected_endpoint_fixture(
        file: &Path,
        editor_id: &str,
        pid: u32,
        timestamp_ms: u64,
    ) -> agent_doc_reliable_sync_io::liveness::EditorRegistration {
        use agent_doc_reliable_sync_io::liveness::{EditorRegistration, LivenessOp};

        let document_hash = agent_doc_hash::document_id_for_path(file);
        let pid = u64::from(pid);
        let registration = EditorRegistration {
            document_hash: document_hash.clone(),
            pid,
            path: file.display().to_string(),
            editor_id: editor_id.to_string(),
            editor_kind: "jetbrains".to_string(),
            editor_version: "test".to_string(),
            capabilities: Vec::new(),
            timestamp_ms,
            activation_receipt: None,
        };
        let mut plane = agent_doc_reliable_sync_io::global_liveness_plane().lock();
        plane.apply_local(&LivenessOp::Open {
            document_hash,
            pid,
            tag: format!("quarantine-{timestamp_ms}"),
        });
        plane.apply_local(&LivenessOp::Register(registration.clone()));
        registration
    }

    #[test]
    fn rejected_endpoint_quarantine_disconnects_only_the_exact_current_route() {
        let _guard = rejected_quarantine_test_lock()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (_dir, doc) = temp_doc("rejected-endpoint-quarantine.md");
        let rejected_pid = 2_100_000_001;
        let other_pid = 2_100_000_002;
        let editor_id = format!("jetbrains-{rejected_pid}-quarantine");
        let registration = seed_rejected_endpoint_fixture(&doc, &editor_id, rejected_pid, 1);
        let rejected_identity = format!("{editor_id}:{}:refresh-1", doc.display());
        register_replica_for_file_with_liveness(&doc, &rejected_identity, |pid| {
            pid == rejected_pid
        })
        .unwrap()
        .expect("current editor replica should register");
        let other_identity = format!("jetbrains-{other_pid}-collaborator:{}", doc.display());
        register_replica_for_file_with_liveness(&doc, &other_identity, |pid| {
            pid == rejected_pid || pid == other_pid
        })
        .unwrap()
        .expect("independent replica should register");
        assert_eq!(live_replica_count_for_file(&doc), 2);

        assert_eq!(
            quarantine_rejected_editor_endpoint(&doc, &registration).unwrap(),
            RejectedEndpointQuarantine::Quarantined { replicas: 1 }
        );
        assert_eq!(
            live_replica_count_for_file(&doc),
            1,
            "the rejecting route leaves the delivery cut without removing an independent collaborator"
        );
        assert!(rejected_editor_endpoint_is_quarantined(&registration));
        assert_eq!(
            quarantine_rejected_editor_endpoint(&doc, &registration).unwrap(),
            RejectedEndpointQuarantine::AlreadyQuarantined,
            "the effect is idempotent for a retained retry"
        );
    }

    #[test]
    fn stale_rejection_cannot_quarantine_a_newer_registration_generation() {
        let _guard = rejected_quarantine_test_lock()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (_dir, doc) = temp_doc("stale-rejected-endpoint-quarantine.md");
        let editor_pid = 2_100_000_003;
        let editor_id = format!("jetbrains-{editor_pid}-stale-quarantine");
        let rejected_registration =
            seed_rejected_endpoint_fixture(&doc, &editor_id, editor_pid, 10);
        let identity = format!("{editor_id}:{}:refresh-2", doc.display());
        register_replica_for_file_with_liveness(&doc, &identity, |pid| pid == editor_pid)
            .unwrap()
            .expect("editor replica should register");
        let replacement_registration =
            seed_rejected_endpoint_fixture(&doc, &editor_id, editor_pid, 11);
        assert_ne!(rejected_registration, replacement_registration);

        assert_eq!(
            quarantine_rejected_editor_endpoint(&doc, &rejected_registration).unwrap(),
            RejectedEndpointQuarantine::Superseded,
        );
        assert_eq!(
            live_replica_count_for_file(&doc),
            1,
            "a late receipt from the prior registration must not disconnect its replacement"
        );
        assert!(!rejected_editor_endpoint_is_quarantined(
            &rejected_registration
        ));
        assert!(!rejected_editor_endpoint_is_quarantined(
            &replacement_registration
        ));
    }

    #[test]
    fn newer_liveness_generation_retires_the_rejected_generation_fence() {
        let _guard = rejected_quarantine_test_lock()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (_dir, doc) = temp_doc("rejected-generation-fence-lifecycle.md");
        let editor_pid = 2_100_000_005;
        let editor_id = format!("jetbrains-{editor_pid}-fence-lifecycle");
        let rejected = seed_rejected_endpoint_fixture(&doc, &editor_id, editor_pid, 30);

        assert_eq!(
            quarantine_rejected_editor_endpoint(&doc, &rejected).unwrap(),
            RejectedEndpointQuarantine::Quarantined { replicas: 0 }
        );
        assert!(rejected_editor_endpoint_is_quarantined(&rejected));

        let replacement = seed_rejected_endpoint_fixture(&doc, &editor_id, editor_pid, 31);
        assert_eq!(
            reliable_sync_editor_registrations_for_file(&doc),
            vec![replacement.clone()]
        );
        assert!(
            !rejected_editor_endpoint_is_quarantined(&rejected),
            "observing a newer live generation must retire stale rejection state"
        );
        assert!(!rejected_editor_endpoint_is_quarantined(&replacement));
    }

    #[test]
    fn rejected_endpoint_quarantine_keeps_editor_authority_fail_closed() {
        let _guard = rejected_quarantine_test_lock()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (_dir, doc) = temp_doc("rejected-endpoint-keeps-authority.md");
        let editor_pid = 2_100_000_004;
        let editor_id = format!("jetbrains-{editor_pid}-authority-quarantine");
        let registration = seed_rejected_endpoint_fixture(&doc, &editor_id, editor_pid, 20);
        let identity = format!("{editor_id}:{}:refresh-3", doc.display());
        register_replica_for_file_with_liveness(&doc, &identity, |pid| pid == editor_pid)
            .unwrap()
            .expect("current editor replica should register");
        let disk = std::fs::read_to_string(&doc).unwrap();
        let retained = format!("{disk}\nretained response not yet projected to disk\n");
        let publication =
            apply_cp_write_for_file(&doc, &disk, &retained, "test_rejected_endpoint_quarantine")
                .unwrap()
                .expect("retained canonical response should publish");
        assert!(publication.applied);
        assert!(!publication.delivery_converged);

        assert_eq!(
            quarantine_rejected_editor_endpoint(&doc, &registration).unwrap(),
            RejectedEndpointQuarantine::Quarantined { replicas: 1 }
        );
        assert_eq!(live_replica_count_for_file(&doc), 0);
        assert!(
            reliable_sync_editor_live_for_file(&doc),
            "quarantine must not demote editor authority or authorize disk fallback"
        );
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), disk);
        match current_text_for_file(&doc).unwrap() {
            CurrentText::Current {
                text,
                live_editors,
                delivery_converged,
                ..
            } => {
                assert_eq!(text, retained, "canonical retains the captured response");
                assert_eq!(live_editors, 0);
                assert!(
                    delivery_converged,
                    "the impossible rejected endpoint no longer holds the delivery cut"
                );
            }
            other => panic!("expected retained canonical authority, got {other:?}"),
        }
        assert!(rejected_editor_endpoint_is_quarantined(&registration));
        let replacement = seed_rejected_endpoint_fixture(&doc, &editor_id, editor_pid, 21);
        assert!(
            !rejected_editor_endpoint_is_quarantined(&replacement),
            "a newer registration generation must be immediately eligible for recovery"
        );
    }

    /// `#refusedsaveopaque`: the three not-yet-served outcomes are not equally
    /// weak. "Was reached, answered, and REFUSED" is the strongest evidence that
    /// no automatic attempt can converge — stronger than "could not be reached"
    /// and stronger than "nothing is registered", both of which may be transient
    /// or a race. The shipped predicate surfaced an operator action for the two
    /// weaker ones and reported `operator_action=none` for the strongest,
    /// because it matched diagnosis STRINGS and its list happened to name those
    /// two tokens. Observed 2026-09-28 on `src/haiven-dev/tasks/sdk.md`: an
    /// `IPC receipt rejected` against `definitively_refused_by_all:1` every ~90s
    /// while session-check told the operator the controller owned the next
    /// attempt. Formal dual: `formal/tla/RefusedSaveOperatorAction.tla`.
    #[test]
    fn an_answered_refusal_is_never_weaker_evidence_than_an_unreachable_endpoint() {
        use super::ReplicaSignalClass;
        assert!(
            ReplicaSignalClass::DefinitivelyRefusedByAll(1).needs_operator_inspection(),
            "an endpoint that answered and refused must ask the operator to look"
        );
        // The two that already did, kept — the fix orders the evidence, it does
        // not trade one signal for another.
        assert!(ReplicaSignalClass::NoLiveRegistration.needs_operator_inspection());
        assert!(ReplicaSignalClass::DeliveryFailedToAll(2).needs_operator_inspection());

        // And ordinary delivered outcomes stay quiet, or
        // the signal carries no information when it matters: an operator told to
        // inspect the endpoint on every ordinary retry learns nothing from being
        // told it during a real refusal.
        assert!(!ReplicaSignalClass::Requested(1).needs_operator_inspection());
        assert!(
            !ReplicaSignalClass::PartiallyRequested {
                notified: 1,
                found: 2
            }
            .needs_operator_inspection()
        );
        assert!(
            ReplicaSignalClass::PluginGenerationMismatch(1).needs_operator_inspection(),
            "an exact plugin/binary generation fence cannot clear while both installed generations stay unchanged"
        );
        assert!(
            ReplicaSignalClass::EndpointUnregistered(1).needs_operator_inspection(),
            "a refusal-run admission fence requires endpoint recovery or the bounded probe"
        );
    }

    /// The consumer holds only the logged diagnosis string, so the token must
    /// round-trip back to the class that produced it — otherwise the typed
    /// question silently degrades to the string matching it replaced.
    #[test]
    fn every_diagnosis_token_round_trips_to_the_class_that_wrote_it() {
        use super::{ReplicaSignalClass, ReplicaSignalOutcome};
        for (found, notified, refusals, mismatches, expected) in [
            (
                0usize,
                0usize,
                0usize,
                0usize,
                ReplicaSignalClass::NoLiveRegistration,
            ),
            (1, 0, 1, 0, ReplicaSignalClass::DefinitivelyRefusedByAll(1)),
            (2, 0, 0, 0, ReplicaSignalClass::DeliveryFailedToAll(2)),
            (1, 0, 0, 1, ReplicaSignalClass::PluginGenerationMismatch(1)),
            (
                2,
                1,
                0,
                0,
                ReplicaSignalClass::PartiallyRequested {
                    notified: 1,
                    found: 2,
                },
            ),
            (1, 1, 0, 0, ReplicaSignalClass::Requested(1)),
        ] {
            let outcome = ReplicaSignalOutcome {
                found,
                notified,
                definitive_refusals: refusals,
                dead_endpoints: Vec::new(),
                generation_mismatches: mismatches,
                build_mismatches: Vec::new(),
                build_mismatch_refusals: Vec::new(),
                endpoint_unregistered: false,
            };
            assert_eq!(outcome.classify(), expected, "classify {found}/{notified}");
            let token = outcome.diagnosis();
            assert_eq!(
                ReplicaSignalClass::from_diagnosis_token(&token),
                Some(expected),
                "token `{token}` must parse back to the class that wrote it"
            );
            assert_eq!(
                ReplicaSignalClass::from_diagnosis_token(&token)
                    .is_some_and(ReplicaSignalClass::needs_operator_inspection),
                expected.needs_operator_inspection(),
                "the consumer's composed question must match the class's own answer for `{token}`"
            );
        }
        // An unrecognized token answers `None` rather than guessing a class —
        // and `None` must not read as "nothing to do" by accident, which is why
        // the consumer composes it with `is_some_and`.
        assert_eq!(
            ReplicaSignalClass::from_diagnosis_token("something_new"),
            None
        );

        let suppressed = ReplicaSignalOutcome {
            found: 1,
            notified: 0,
            definitive_refusals: 0,
            dead_endpoints: Vec::new(),
            generation_mismatches: 0,
            build_mismatches: Vec::new(),
            build_mismatch_refusals: Vec::new(),
            endpoint_unregistered: true,
        };
        assert_eq!(
            suppressed.classify(),
            ReplicaSignalClass::EndpointUnregistered(1)
        );
        assert_eq!(
            ReplicaSignalClass::from_diagnosis_token(&suppressed.diagnosis()),
            Some(ReplicaSignalClass::EndpointUnregistered(1))
        );
    }

    #[test]
    fn native_save_suppresses_a_refusing_endpoint_until_the_probe_window() {
        let suppressed = suppressed_native_save_outcome(true, 1, 0)
            .expect("the durable unregister verdict suppresses delivery");
        assert_eq!(
            suppressed.classify(),
            ReplicaSignalClass::EndpointUnregistered(1)
        );
        assert_eq!(suppressed.notified, 0);
        assert_eq!(suppressed.definitive_refusals, 0);
        assert!(
            suppressed_native_save_outcome(false, 1, 0).is_none(),
            "an expired window admits exactly the ordinary native-save path"
        );
    }

    #[test]
    fn projection_changed_native_save_receipt_survives_the_relay_as_typed_drift() {
        let drift = anyhow::anyhow!(
            "IPC receipt deferred: {}",
            agent_doc_ipc_protocol::PROJECTION_CHANGED_RECEIPT_LINE
        );
        assert!(native_save_projection_unconverged(&drift));

        let timeout = anyhow::anyhow!("timed out waiting for IPC receipt");
        assert!(!native_save_projection_unconverged(&timeout));
        let rejected = anyhow::anyhow!("IPC receipt rejected: nope");
        assert!(!native_save_projection_unconverged(&rejected));
    }

    /// `#missingreplicanoise`: the defect was that a benign probe miss and a
    /// genuinely exhausted recovery printed the SAME bytes, so the needle could
    /// not be grepped out of ~988 benign lines a day. The property under test is
    /// that the two are distinguishable at all — asserting either literal alone
    /// would restate the implementation without pinning that.
    #[test]
    fn missing_replica_dispositions_are_distinguishable() {
        let transient = super::missing_replica_disposition(false);
        let exhausted = super::missing_replica_disposition(true);
        assert_ne!(
            transient, exhausted,
            "a benign probe miss and an exhausted recovery must not log identically"
        );
        assert_eq!(
            exhausted, "recovery_exhausted",
            "the needle token is documented for operators to grep; renaming it silently breaks them"
        );
        assert!(
            !transient.is_empty(),
            "the benign case still needs a disposition so the field is always present to filter on"
        );
    }

    use super::*;
    use parking_lot::Mutex;
    use std::io::Write;

    #[test]
    fn current_text_releases_document_relay_before_turn_attribution_log() {
        let (_dir, doc) = temp_doc("current-text-log-lock-order.md");
        with_hub_seeded_from_file(&doc, |_| ()).unwrap();
        let document_hash = agent_doc_fs::document_state_hash(&doc).unwrap();
        let reached_log_boundary = std::cell::Cell::new(false);

        let current = current_text_for_file_with_authority_inner_before_log(
            &doc,
            CrdtAuthority::MultiReplica,
            false,
            false,
            true,
            || {
                let handle = hub_handle(&document_hash).expect("seeded relay hub");
                assert!(
                    handle.try_lock().is_some(),
                    "turn-attribution logging must not retain the document relay mutex"
                );
                reached_log_boundary.set(true);
            },
        )
        .unwrap();

        assert!(reached_log_boundary.get());
        assert!(matches!(current, CurrentText::Current { .. }));
    }

    /// A tracked document backed by a live hub whose canonical is advanced by a
    /// registered editor member, the way operator typing reaches the relay.
    fn shared_text_fixture(name: &str, lines: usize) -> (tempfile::TempDir, PathBuf, String) {
        let (dir, doc) = temp_doc(name);
        let text: String = (0..lines)
            .map(|line| format!("- [ ] queue item {line:05}: share one materialized revision\n"))
            .collect();
        std::fs::write(&doc, &text).unwrap();
        with_hub_seeded_from_file(&doc, |hub| hub.register(7).unwrap()).unwrap();
        (dir, doc, text)
    }

    fn editor_edit(doc: &Path, offset: u32, delete_len: u32, insert: &str) {
        with_hub(doc, |hub| {
            hub.apply_local(7, offset, delete_len, insert).unwrap()
        })
        .unwrap();
    }

    fn concurrent_snapshot_reads(doc: &Path, readers: usize) -> Vec<TextSnapshot> {
        let start = std::sync::Barrier::new(readers);
        std::thread::scope(|scope| {
            let handles: Vec<_> = (0..readers)
                .map(|_| {
                    scope.spawn(|| {
                        start.wait();
                        match current_text_snapshot_for_file_with_authority(
                            doc,
                            CrdtAuthority::MultiReplica,
                            CurrentTextRead::FlushBarrier,
                        )
                        .unwrap()
                        {
                            CurrentTextSnapshot::Current { text, .. } => {
                                // Every reader asks for the hash, as the controller's
                                // log line and response both do.
                                let _ = text.content_hash();
                                text
                            }
                            other => panic!("expected current text, got {other:?}"),
                        }
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        })
    }

    fn canonical_materializations(doc: &Path) -> u64 {
        with_hub(doc, |hub| hub.canonical_text_materializations()).unwrap()
    }

    /// Step 4: N concurrent readers of one revision cost
    /// exactly one materialization between them and share its buffer and hash.
    #[test]
    fn concurrent_readers_of_one_revision_share_one_materialization() {
        let (_dir, doc, text) = shared_text_fixture("shared-text-concurrent.md", 6_000);
        let before = canonical_materializations(&doc);
        editor_edit(&doc, 0, 0, "# edited\n");
        let snapshots = concurrent_snapshot_reads(&doc, 16);
        assert_eq!(
            canonical_materializations(&doc) - before,
            1,
            "one edit plus 16 concurrent readers must build the text exactly once"
        );
        let expected = format!("# edited\n{text}");
        let first = &snapshots[0];
        assert_eq!(first.as_str(), expected);
        assert_eq!(
            first.content_hash(),
            agent_doc_hash::content_hash(&expected)
        );
        for snapshot in &snapshots {
            assert_eq!(snapshot.revision(), first.revision());
            assert!(snapshot.shares_materialization_with(first));
            assert_eq!(snapshot.content_hash(), first.content_hash());
        }

        // A later reader of the unchanged revision hits the same buffer, and the
        // owned `CurrentText` entry point copies it without rebuilding.
        let built = canonical_materializations(&doc);
        let later = concurrent_snapshot_reads(&doc, 4);
        assert!(later[0].shares_materialization_with(first));
        match current_text_for_file_with_authority(&doc, CrdtAuthority::MultiReplica).unwrap() {
            CurrentText::Current { text, .. } => assert_eq!(text, expected),
            other => panic!("expected current text, got {other:?}"),
        }
        assert_eq!(canonical_materializations(&doc), built);
    }

    /// A delete-only edit must invalidate the shared text and move the compact
    /// revision every revision-keyed cache compares.
    #[test]
    fn delete_only_edit_invalidates_shared_text_and_revision() {
        let (_dir, doc, text) = shared_text_fixture("shared-text-delete.md", 64);
        let revision = |doc: &Path| {
            current_revision_for_file_with_authority(doc, CrdtAuthority::MultiReplica).unwrap()
        };
        let cached = concurrent_snapshot_reads(&doc, 2).remove(0);
        let before = revision(&doc);
        let first_line = text.find('\n').unwrap() + 1;
        editor_edit(&doc, 0, first_line as u32, "");
        let after = revision(&doc);
        assert_ne!(after, before, "a delete-only edit must move the revision");
        let (
            CurrentRevision::Current {
                text_revision: before_text,
                ..
            },
            CurrentRevision::Current {
                text_revision: after_text,
                ..
            },
        ) = (&before, &after)
        else {
            panic!("expected current revisions, got {before:?} / {after:?}");
        };
        assert_ne!(before_text, after_text);
        let fresh = concurrent_snapshot_reads(&doc, 2).remove(0);
        assert_eq!(fresh.as_str(), &text[first_line..]);
        assert_eq!(fresh.revision(), *after_text);
        assert_eq!(
            cached.as_str(),
            text,
            "an earlier reader keeps its own revision"
        );
    }

    /// Readers never see stale text: after every edit — inserts and deletes —
    /// the next read is exactly the edited document.
    #[test]
    fn shared_text_readers_never_observe_stale_text_after_an_edit() {
        let (_dir, doc, text) = shared_text_fixture("shared-text-fresh.md", 200);
        let mut model = text;
        let mut held = Vec::new();
        for step in 0..24u32 {
            if step % 3 == 2 {
                let line_end = model.find('\n').unwrap() + 1;
                editor_edit(&doc, 0, line_end as u32, "");
                model.replace_range(..line_end, "");
            } else {
                let insert = format!("step {step}\n");
                editor_edit(&doc, 0, 0, &insert);
                model.insert_str(0, &insert);
            }
            let read = concurrent_snapshot_reads(&doc, 3);
            for snapshot in &read {
                assert_eq!(snapshot.as_str(), model, "step {step} read stale text");
                assert_eq!(
                    snapshot.content_hash(),
                    agent_doc_hash::content_hash(&model)
                );
            }
            held.push((read[0].clone(), model.clone()));
        }
        for (snapshot, expected) in held {
            assert_eq!(
                snapshot.as_str(),
                expected,
                "a held snapshot must not change"
            );
        }
    }

    #[test]
    fn visible_roll_forward_event_carries_its_canonical_hash_fence() {
        // `#jetbrainsreplicaloops`: the roll-forward is licensed only for the
        // exact canonical the controller proved exhausted, so its payload must
        // name that canonical; every other event keeps its old wire shape.
        let file = Path::new("/work/sdk.md");
        let fenced = replica_event_payload(
            file,
            CrdtReplicaEventReason::EditorVisibleRollForward,
            0,
            "jetbrains-1-a",
            7,
            Some(ReplicaEventExpectedContent {
                content_hash: "72a301c0",
                content_len: 40485,
            }),
        );
        assert_eq!(fenced["reason"], "editor_visible_roll_forward");
        assert_eq!(fenced["content_hash"], "72a301c0");
        assert_eq!(fenced["content_len"], 40485);
        assert_eq!(fenced["type"], "deliver_crdt_remote");
        assert_eq!(fenced["editor_pid"], 7);

        let plain = replica_event_payload(
            file,
            CrdtReplicaEventReason::EditorReplicaReregister,
            0,
            "jetbrains-1-a",
            7,
            None,
        );
        assert!(plain.get("content_hash").is_none(), "{plain}");
        assert!(plain.get("content_len").is_none(), "{plain}");
        assert_eq!(plain["reason"], "editor_replica_reregister");
        assert_ne!(
            CrdtReplicaEventReason::EditorVisibleRollForward.token(),
            CrdtReplicaEventReason::EditorReplicaReregister.token()
        );
    }

    #[test]
    fn editor_replica_reregister_reason_has_a_distinct_wire_token() {
        assert_eq!(
            CrdtReplicaEventReason::EditorReplicaReregister.token(),
            "editor_replica_reregister"
        );
        assert_ne!(
            CrdtReplicaEventReason::EditorReplicaReregister.token(),
            CrdtReplicaEventReason::CanonicalProjection.token()
        );
    }

    #[test]
    fn convergence_await_wakes_on_one_cell_transition() {
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("convergence-subscription.md");
        std::fs::write(&file, "# subscription\n").unwrap();
        with_hub_seeded_from_file(&file, |_| ()).unwrap();
        let pending = with_existing_hub(&file, |hub| {
            hub.register(42).unwrap();
            hub.apply_canonical_replace("# subscription\n", "# changed\n")
                .unwrap();
            hub.pending_updates(42).unwrap().remove(0)
        })
        .unwrap()
        .unwrap();
        let before = delivery_convergence_witness_for_file(&file)
            .unwrap()
            .expect("seeded hub");
        assert!(!before.converged);
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let waiter_file = file.clone();
        let waiter = std::thread::spawn(move || {
            ready_tx.send(()).unwrap();
            await_delivery_convergence_for_file(
                &waiter_file,
                Some(before.version),
                std::time::Duration::from_secs(5),
            )
            .unwrap()
            .expect("hub remains observed")
        });

        ready_rx.recv().unwrap();
        with_existing_hub(&file, |hub| {
            hub.ack_delivery(42, &pending.patch_id, pending.generation)
                .unwrap()
        })
        .unwrap();
        let after = waiter.join().unwrap();

        assert_ne!(after.version, before.version);
        assert!(
            after.converged,
            "the registration transition converges the empty queue"
        );
    }

    #[test]
    fn bounded_barrier_release_is_not_a_visible_projection_receipt() {
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("bounded-delivery.md");
        std::fs::write(&file, "# baseline\n").unwrap();
        with_hub_seeded_from_file(&file, |hub| {
            hub.register(42).unwrap();
            hub.apply_canonical_replace("# baseline\n", "# retained\n")
                .unwrap();
            for _ in 0..=agent_doc_document_realtime::crdt_relay::MAX_REDELIVERIES_WITHOUT_ACK {
                assert_eq!(hub.pending_updates(42).unwrap().len(), 1);
            }
            assert!(
                hub.delivery_converged(),
                "the bounded admission barrier should be released"
            );
            assert!(
                !hub.visible_delivery_projected(),
                "queued content still lacks a visible editor receipt"
            );
        })
        .unwrap();

        assert_eq!(
            visible_delivery_projected_for_file(&file).unwrap(),
            Some(false),
            "the process-local persistence witness must preserve the distinction"
        );
    }

    #[test]
    fn converged_revision_cursor_waits_for_later_visible_receipt() {
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("converged-revision-cursor.md");
        std::fs::write(&file, "# baseline\n").unwrap();
        let pending = with_hub_seeded_from_file(&file, |hub| {
            hub.register(52).unwrap();
            hub.apply_canonical_replace("# baseline\n", "# retained\n")
                .unwrap();
            for _ in 0..=agent_doc_document_realtime::crdt_relay::MAX_REDELIVERIES_WITHOUT_ACK {
                assert_eq!(hub.pending_updates(52).unwrap().len(), 1);
            }
            hub.pending_updates(52).unwrap().remove(0)
        })
        .unwrap();
        let before = delivery_convergence_witness_for_file(&file)
            .unwrap()
            .expect("seeded hub");
        assert!(before.converged);
        assert_eq!(
            visible_delivery_projected_for_file(&file).unwrap(),
            Some(false)
        );

        let waiter_file = file.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let observed = await_delivery_revision_change_for_file(
                &waiter_file,
                before.version,
                std::time::Duration::from_secs(2),
            )
            .unwrap()
            .expect("hub remains observed");
            done_tx.send(observed).unwrap();
        });
        assert!(
            done_rx
                .recv_timeout(std::time::Duration::from_millis(25))
                .is_err()
        );

        with_existing_hub(&file, |hub| {
            hub.ack_delivery(52, &pending.patch_id, pending.generation)
                .unwrap()
        })
        .unwrap();
        let after = done_rx
            .recv_timeout(std::time::Duration::from_secs(1))
            .unwrap();
        waiter.join().unwrap();
        assert_ne!(after.version, before.version);
        assert_eq!(
            visible_delivery_projected_for_file(&file).unwrap(),
            Some(true)
        );
    }

    #[test]
    fn convergence_await_is_bounded_when_the_cell_does_not_change() {
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("convergence-deadline.md");
        std::fs::write(&file, "# deadline\n").unwrap();
        with_hub_seeded_from_file(&file, |_| ()).unwrap();
        with_existing_hub(&file, |hub| {
            hub.register(43).unwrap();
            hub.apply_canonical_replace("# deadline\n", "# still pending\n")
                .unwrap();
        })
        .unwrap();
        let before = delivery_convergence_witness_for_file(&file)
            .unwrap()
            .expect("seeded hub");
        assert!(!before.converged);
        let started = std::time::Instant::now();

        let after = await_delivery_convergence_for_file(
            &file,
            Some(before.version),
            std::time::Duration::from_millis(40),
        )
        .unwrap()
        .expect("hub remains observed");

        assert_eq!(after, before);
        assert!(started.elapsed() >= std::time::Duration::from_millis(35));
    }

    #[test]
    fn silent_replica_release_claims_reregister_without_a_pull() {
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("silent-replica-recovery.md");
        std::fs::write(&file, "# baseline\n").unwrap();
        with_hub_seeded_from_file(&file, |hub| {
            hub.register(44).unwrap();
            hub.apply_canonical_replace("# baseline\n", "# retained\n")
                .unwrap();
        })
        .unwrap();
        let before = delivery_convergence_witness_for_file(&file)
            .unwrap()
            .expect("seeded hub");

        let mut after = before;
        for _ in 0..=agent_doc_document_realtime::crdt_relay::MAX_BARRIER_WAITS_WITHOUT_PROGRESS {
            after = await_delivery_convergence_for_file(
                &file,
                Some(after.version),
                std::time::Duration::from_millis(1),
            )
            .unwrap()
            .expect("hub remains observed");
        }

        assert!(
            after.converged,
            "the silent member must release the barrier"
        );
        with_existing_hub(&file, |hub| {
            assert_eq!(hub.nonconverging_replicas(), vec![44]);
            assert!(
                !hub.claim_nonconverging_recovery(44).unwrap(),
                "the wait-side recovery must claim the one-shot latch before any pull"
            );
            assert_eq!(hub.pending_updates(44).unwrap().len(), 1);
            assert!(
                !hub.claim_nonconverging_recovery(44).unwrap(),
                "the first later pull must not duplicate the rebuild request"
            );
            // `#netadv3` F10: nothing was registered to receive that request
            // (`Retry`), so it was re-armed behind a backoff rather than
            // latched forever: once the backoff is spent a pull re-sends it.
            let mut resent = false;
            for _ in 0..agent_doc_document_realtime::crdt_relay::INITIAL_RECOVERY_RETRY_SKIP {
                resent |= hub.claim_nonconverging_recovery(44).unwrap();
            }
            assert!(resent, "a lost recovery request is eventually re-sent");
        })
        .unwrap();
    }
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;

    /// `#mrnh`: "no registration exists" and "registrations exist but nothing
    /// could be delivered" are opposite faults that both produced
    /// `notified == 0`. The diagnosis must tell them apart, or the ops log
    /// blames a stale attachment for what is really a delivery failure —
    /// which is what sent this investigation after payload size and
    /// generation fencing while the plane reported `live_editors=1`.
    /// `#refusedreceiptveto`: an exhausted build mismatch is a DEFINITIVE
    /// answer, not a deferral.
    ///
    /// `send_message_to_pid_recovering_build_mismatch` surfaces a typed
    /// `BuildMismatch` only after its reload-only compatibility request has
    /// already failed, so both halves of the proof are in hand: the listener
    /// answered with a version rejection, and the one recovery for that
    /// rejection did not deliver. Retrying re-runs the same handshake between
    /// the same two builds.
    ///
    /// Observed 2026-09-28T02:43Z on `tasks/agent-doc/agent-doc-bugs.md` after
    /// the controller advanced past the editor's loaded cdylib:
    /// `listener=0.35.418+1790563363, client=0.35.418+1790545416`, logged as
    /// `crdt_replica_build_mismatch_recovery_failed` and then
    /// `definitive_refusal=false` on every one of 36 attempts. The authority
    /// resolver therefore kept its attachment latch, `decide_authority_recovery`
    /// stayed in `FailClosed`, and the replica could never be rebuilt.
    #[test]
    fn an_exhausted_build_mismatch_is_a_definitive_answer() {
        let handshake =
            anyhow::Error::new(agent_doc_ipc_protocol::IpcHandshakeError::BuildMismatch {
                listener: "0.35.418+1790563363".to_string(),
                client: "0.35.418+1790545416".to_string(),
            });
        let exhausted = handshake.context(
            "IPC build mismatch recovery failed to deliver reload_library: \
             failed to connect to IPC socket: No such file or directory (os error 2)",
        );
        assert!(
            agent_doc_ipc_io::is_ipc_build_mismatch_error(&exhausted),
            "the typed BuildMismatch must survive the recovery-failure context"
        );
        assert!(
            !agent_doc_ipc_io::is_ipc_receipt_rejected_error(&exhausted),
            "precondition: this is NOT a receipt rejection — that is the whole \
             reason it used to be classified as retryable"
        );
        assert!(
            recovering_send_error_is_definitive(
                agent_doc_ipc_io::is_ipc_receipt_rejected_error(&exhausted),
                agent_doc_ipc_io::is_ipc_build_mismatch_error(&exhausted),
                false,
            ),
            "an answered version rejection whose reload recovery failed is terminal"
        );
    }

    /// A stale sender must not drop the editor replica. A listener whose reload
    /// already failed to clear the build mismatch is a terminal refusal.
    #[test]
    fn a_stale_sender_does_not_drop_a_live_editor_replica() {
        assert!(
            !recovering_send_error_is_definitive(false, true, true),
            "sender_executable_replaced must stay in the delivery cut"
        );
        assert!(
            recovering_send_error_is_definitive(false, true, false),
            "reload_already_requested is a definitive refusal"
        );
        assert!(
            recovering_send_error_is_definitive(true, false, false),
            "an explicit receipt rejection is still a definitive refusal"
        );
        assert!(
            agent_doc_ipc_io::BuildMismatchRecoveryRefusal::SenderExecutableReplaced
                .keeps_live_editor_replica()
        );
        assert!(
            !agent_doc_ipc_io::BuildMismatchRecoveryRefusal::ReloadAlreadyRequested
                .keeps_live_editor_replica()
        );
        let withheld = ReplicaSignalOutcome {
            found: 1,
            notified: 0,
            build_mismatches: vec![ReplicaSignalRoute {
                editor_id: "intellij".to_string(),
                editor_pid: 2860357,
            }],
            build_mismatch_refusals: Vec::new(),
            generation_mismatches: 0,
            definitive_refusals: 0,
            dead_endpoints: Vec::new(),
            endpoint_unregistered: false,
        };
        assert_eq!(
            withheld.nonconverging_disposition(),
            NonconvergingReplicaDisposition::Retry,
            "a stale sender must keep the newer editor's replica"
        );
        let refused = ReplicaSignalOutcome {
            definitive_refusals: 1,
            ..withheld
        };
        assert_eq!(
            refused.nonconverging_disposition(),
            NonconvergingReplicaDisposition::DropFromDeliveryCut,
            "a listener that will not re-register leaves the delivery cut"
        );
    }

    #[test]
    fn an_exhausted_build_mismatch_resets_transport_health_refusals() {
        let mismatch_route = ReplicaSignalRoute {
            editor_id: "intellij:upgrade-handoff".to_string(),
            editor_pid: 4242,
        };
        let mismatch = ReplicaSignalOutcome {
            found: 1,
            notified: 0,
            build_mismatches: vec![mismatch_route],
            build_mismatch_refusals: Vec::new(),
            generation_mismatches: 0,
            definitive_refusals: 1,
            dead_endpoints: Vec::new(),
            endpoint_unregistered: false,
        };
        assert_eq!(
            replica_signal_transport_health_failure(&mismatch),
            Some(agent_doc_ipc_protocol::SocketDeliveryFailure::Unsupported),
            "a version handoff is terminal for authority but is not a document refusal"
        );

        let refusal = ReplicaSignalOutcome {
            build_mismatches: Vec::new(),
            ..mismatch
        };
        assert_eq!(
            replica_signal_transport_health_failure(&refusal),
            Some(agent_doc_ipc_protocol::SocketDeliveryFailure::Rejected),
        );
    }

    /// The force-disk guard: silence is never promoted to proof. A transport
    /// failure with no typed handshake answer stays retryable.
    #[test]
    fn a_transport_failure_is_never_a_definitive_answer() {
        let transport = anyhow::anyhow!(
            "failed to connect to IPC socket: No such file or directory (os error 2)"
        );
        assert!(!agent_doc_ipc_io::is_ipc_build_mismatch_error(&transport));
        assert!(!agent_doc_ipc_io::is_ipc_receipt_rejected_error(&transport));
        assert!(
            !recovering_send_error_is_definitive(
                agent_doc_ipc_io::is_ipc_receipt_rejected_error(&transport),
                agent_doc_ipc_io::is_ipc_build_mismatch_error(&transport),
                false,
            ),
            "an endpoint that never answered must stay retryable — promoting \
             silence to proof is a silent --force-disk"
        );
    }

    /// `#netadv5` R2: an editor whose replica attach (750ms) or document-lane
    /// save (5s) outlived its bounded wait answers `deferred`. That is a slow
    /// endpoint, not a refusal, so it must never count toward
    /// `DefinitivelyRefusedByAll` / `DropFromDeliveryCut`.
    #[test]
    fn a_deferred_receipt_from_a_slow_editor_is_never_a_definitive_answer() {
        let deferred = anyhow::anyhow!(
            "IPC receipt deferred: {}",
            agent_doc_ipc_protocol::DEFERRED_RECEIPT_LINE
        );
        assert!(agent_doc_ipc_io::is_ipc_receipt_deferred_error(&deferred));
        assert!(!agent_doc_ipc_io::is_ipc_receipt_rejected_error(&deferred));
        assert!(!recovering_send_error_is_definitive(
            agent_doc_ipc_io::is_ipc_receipt_rejected_error(&deferred),
            agent_doc_ipc_io::is_ipc_build_mismatch_error(&deferred),
            false,
        ));
    }

    /// `#refusedreceiptveto`: the disposition must follow the classification.
    ///
    /// `definitively_refused_by_all` already documented that the caller must
    /// stop treating the endpoint as serving this document, but nothing derived
    /// an action from it — the token was logged and discarded, so a refused
    /// replica kept vetoing the visible-delivery receipt forever. Deriving both
    /// from `classify()` is what stops them drifting apart again; this test
    /// pins the mapping in both directions.
    #[test]
    fn only_a_definitive_refusal_drops_a_replica_from_the_delivery_cut() {
        let outcome =
            |found, notified, generation_mismatches, definitive_refusals| ReplicaSignalOutcome {
                found,
                notified,
                build_mismatches: Vec::new(),
                build_mismatch_refusals: Vec::new(),
                generation_mismatches,
                definitive_refusals,
                dead_endpoints: Vec::new(),
                endpoint_unregistered: false,
            };

        assert_eq!(
            outcome(1, 0, 0, 1).nonconverging_disposition(),
            NonconvergingReplicaDisposition::DropFromDeliveryCut,
            "every live route ANSWERED and refused: retrying cannot succeed"
        );
        assert_eq!(
            outcome(2, 0, 0, 2).nonconverging_disposition(),
            NonconvergingReplicaDisposition::DropFromDeliveryCut,
        );

        // The force-disk guard. None of these is proof the endpoint stopped
        // serving, so none of them may drop a replica out of the cut.
        assert_eq!(
            outcome(0, 0, 0, 0).nonconverging_disposition(),
            NonconvergingReplicaDisposition::Retry,
            "an absent registration is retryable, not a refusal"
        );
        assert_eq!(
            outcome(1, 0, 0, 0).nonconverging_disposition(),
            NonconvergingReplicaDisposition::Retry,
            "a delivery fault is retryable, not a refusal"
        );
        assert_eq!(
            outcome(1, 0, 1, 0).nonconverging_disposition(),
            NonconvergingReplicaDisposition::Retry,
            "a generation-fenced route is retryable, not a refusal"
        );
        assert_eq!(
            outcome(2, 0, 0, 1).nonconverging_disposition(),
            NonconvergingReplicaDisposition::Retry,
            "one refusal among two routes is not proof about the other"
        );

        assert_eq!(
            outcome(2, 1, 0, 1).nonconverging_disposition(),
            NonconvergingReplicaDisposition::AwaitRebuild,
            "a route that accepted owns the rebuild; leave the replica in place"
        );
        assert_eq!(
            outcome(1, 1, 0, 0).nonconverging_disposition(),
            NonconvergingReplicaDisposition::AwaitRebuild,
        );
    }

    #[test]
    fn pending_delivery_rewake_keeps_waking_until_the_receipt() {
        // `#netadv3` F9, replaying `VisibleDeliveryReceiptNetWakeOneShotWedge`:
        // the first wake was dropped, no ACK arrived and nobody waits on the
        // barrier. The loop must keep re-sending, with a capped backoff.
        let delays: Vec<_> = (0..10)
            .map(|attempt| pending_delivery_rewake_step(attempt, Some(false), 1))
            .collect();
        assert_eq!(
            delays[0],
            PendingDeliveryRewake::Rewake(PENDING_DELIVERY_REWAKE_INITIAL)
        );
        assert_eq!(
            delays[1],
            PendingDeliveryRewake::Rewake(PENDING_DELIVERY_REWAKE_INITIAL * 2)
        );
        assert_eq!(
            delays[9],
            PendingDeliveryRewake::Rewake(PENDING_DELIVERY_REWAKE_MAX),
            "the backoff is capped, never abandoned"
        );
        assert_eq!(
            pending_delivery_rewake_step(u32::MAX, Some(false), 1),
            PendingDeliveryRewake::Rewake(PENDING_DELIVERY_REWAKE_MAX)
        );
        // The receipt, a hub that left this process, or nobody left to wake
        // ends the loop.
        assert_eq!(
            pending_delivery_rewake_step(3, Some(true), 1),
            PendingDeliveryRewake::Stop
        );
        assert_eq!(
            pending_delivery_rewake_step(3, None, 1),
            PendingDeliveryRewake::Stop
        );
        assert_eq!(
            pending_delivery_rewake_step(3, Some(false), 0),
            PendingDeliveryRewake::Stop
        );
    }

    /// The token and the action are derived from one classification, so a
    /// change to either must move both. This pins the pairing itself.
    #[test]
    fn replica_signal_diagnosis_and_disposition_agree() {
        for found in 0..3usize {
            for notified in 0..=found {
                for generation_mismatches in 0..=found {
                    for definitive_refusals in 0..=found {
                        let outcome = ReplicaSignalOutcome {
                            found,
                            notified,
                            build_mismatches: Vec::new(),
                            build_mismatch_refusals: Vec::new(),
                            generation_mismatches,
                            definitive_refusals,
                            dead_endpoints: Vec::new(),
                            endpoint_unregistered: false,
                        };
                        let drops = outcome.nonconverging_disposition()
                            == NonconvergingReplicaDisposition::DropFromDeliveryCut;
                        assert_eq!(
                            drops,
                            outcome
                                .diagnosis()
                                .starts_with("definitively_refused_by_all:"),
                            "disposition must drop exactly when the token says \
                             every live route refused (found={found} \
                             notified={notified} mismatches={generation_mismatches} \
                             refusals={definitive_refusals})"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn replica_signal_diagnosis_separates_missing_registration_from_failed_delivery() {
        assert_eq!(
            ReplicaSignalOutcome {
                found: 0,
                notified: 0,
                build_mismatches: Vec::new(),
                build_mismatch_refusals: Vec::new(),
                generation_mismatches: 0,
                definitive_refusals: 0,
                dead_endpoints: Vec::new(),
                endpoint_unregistered: false,
            }
            .diagnosis(),
            "no_live_registration",
            "no registration is a stale-attachment wedge inside agent-doc"
        );
        assert_eq!(
            ReplicaSignalOutcome {
                found: 1,
                notified: 0,
                build_mismatches: Vec::new(),
                build_mismatch_refusals: Vec::new(),
                generation_mismatches: 0,
                definitive_refusals: 0,
                dead_endpoints: Vec::new(),
                endpoint_unregistered: false,
            }
            .diagnosis(),
            "delivery_failed_to_all:1",
            "a registration that exists but cannot be reached is a DELIVERY fault"
        );
        assert_eq!(
            ReplicaSignalOutcome {
                found: 3,
                notified: 1,
                build_mismatches: Vec::new(),
                build_mismatch_refusals: Vec::new(),
                generation_mismatches: 0,
                definitive_refusals: 0,
                dead_endpoints: Vec::new(),
                endpoint_unregistered: false,
            }
            .diagnosis(),
            "requested:1/3",
            "partial delivery must surface both counts"
        );
        assert_eq!(
            ReplicaSignalOutcome {
                found: 2,
                notified: 2,
                build_mismatches: Vec::new(),
                build_mismatch_refusals: Vec::new(),
                generation_mismatches: 0,
                definitive_refusals: 0,
                dead_endpoints: Vec::new(),
                endpoint_unregistered: false,
            }
            .diagnosis(),
            "requested:2"
        );
        assert_eq!(
            ReplicaSignalOutcome {
                found: 1,
                notified: 0,
                build_mismatches: Vec::new(),
                build_mismatch_refusals: Vec::new(),
                generation_mismatches: 1,
                definitive_refusals: 0,
                dead_endpoints: Vec::new(),
                endpoint_unregistered: false,
            }
            .diagnosis(),
            "plugin_generation_mismatch:1"
        );
    }

    #[test]
    fn native_save_routes_require_a_protocol_compatible_plugin_generation() {
        let expected_jetbrains =
            agent_doc_reliable_sync_io::liveness::expected_editor_plugin_version("jetbrains")
                .expect("JetBrains package generation baked by workspace build");
        let expected_vscode =
            agent_doc_reliable_sync_io::liveness::expected_editor_plugin_version("vscode")
                .expect("VS Code package generation baked by workspace build");
        let registration = |pid, id: &str, kind: &str, version: &str| {
            agent_doc_reliable_sync_io::liveness::EditorRegistration {
                document_hash: "doc".into(),
                pid,
                path: "/tmp/session.md".into(),
                editor_id: id.into(),
                editor_kind: kind.into(),
                editor_version: version.into(),
                capabilities: Vec::new(),
                timestamp_ms: pid,
                activation_receipt: None,
            }
        };
        let (routes, mismatches) = generation_fenced_native_save_routes(vec![
            registration(11, "jb-current", "jetbrains", expected_jetbrains),
            registration(12, "jb-stale", "jetbrains", "0.0.0"),
            registration(13, "code-current", "vscode", expected_vscode),
            registration(14, "zed-staged", "zed", "0.0.0"),
            registration(15, "unknown", "third-party", "1.0.0"),
        ]);

        assert_eq!(
            routes
                .iter()
                .map(|route| route.editor_id.as_str())
                .collect::<Vec<_>>(),
            vec!["jb-current", "code-current"]
        );
        assert_eq!(mismatches.len(), 1);
        assert_eq!(mismatches[0].route.editor_id, "jb-stale");
        assert_eq!(mismatches[0].protocol_floor, "0.2.497");
        assert_eq!(mismatches[0].reason, "below_native_save_protocol_floor");
    }

    /// GH #236: an older protocol-compatible 263 install plus each release-paired
    /// package line receive the native save. Only a
    /// plugin below the protocol floor is fenced, and the outcome it produces
    /// still classifies as a retryable, non-failing generation mismatch.
    #[test]
    fn gh236_native_save_fence_admits_every_protocol_compatible_ide_line() {
        let classic =
            agent_doc_reliable_sync_io::liveness::expected_editor_plugin_version("jetbrains")
                .expect("classic JetBrains package generation baked by workspace build");
        let modular = agent_doc_reliable_sync_io::liveness::release_paired_editor_plugin_versions(
            "jetbrains",
        )
        .into_iter()
        .find(|version| *version != classic)
        .expect("262 JetBrains package generation baked by workspace build");
        let registration = |pid, id: &str, version: &str| {
            agent_doc_reliable_sync_io::liveness::EditorRegistration {
                document_hash: "doc".into(),
                pid,
                path: "/tmp/session.md".into(),
                editor_id: id.into(),
                editor_kind: "jetbrains".into(),
                editor_version: version.into(),
                capabilities: Vec::new(),
                timestamp_ms: pid,
                activation_receipt: None,
            }
        };
        let (routes, mismatches) = generation_fenced_native_save_routes(vec![
            registration(21, "ide-263-on-0.2.508", "0.2.508"),
            registration(22, "ide-262-on-modular", modular),
            registration(23, "ide-251-on-classic", classic),
            registration(24, "ide-251-pre-deferred-receipt", "0.2.496"),
        ]);
        assert_eq!(
            routes
                .iter()
                .map(|route| route.editor_id.as_str())
                .collect::<Vec<_>>(),
            vec![
                "ide-263-on-0.2.508",
                "ide-262-on-modular",
                "ide-251-on-classic"
            ]
        );
        assert_eq!(mismatches.len(), 1);
        assert_eq!(
            mismatches[0].route.editor_id,
            "ide-251-pre-deferred-receipt"
        );
        assert_eq!(mismatches[0].running, "0.2.496");
        assert_eq!(mismatches[0].protocol_floor, "0.2.497");

        // The 263 IDE alone (the issue's rig) is never classified as a mismatch.
        let (routes, mismatches) =
            generation_fenced_native_save_routes(vec![registration(31, "ide-263", "0.2.508")]);
        assert_eq!(routes.len(), 1);
        assert!(mismatches.is_empty());
    }

    /// GH 90 — `tasks/laptop/laptop.md`: the native-save fence deferred
    /// against `editor_pid=420330 running=0.2.455`, an editor two backend
    /// restarts dead, while the only live registration (pid 836968) ran the
    /// expected plugin. A dead pid must never reach the generation fence.
    #[test]
    fn gh90_dead_editor_registration_never_reaches_the_generation_fence() {
        let expected_jetbrains =
            agent_doc_reliable_sync_io::liveness::expected_editor_plugin_version("jetbrains")
                .expect("JetBrains package generation baked by workspace build");
        let registration = |pid, id: &str, version: &str| {
            agent_doc_reliable_sync_io::liveness::EditorRegistration {
                document_hash: "doc".into(),
                pid,
                path: "/tmp/laptop.md".into(),
                editor_id: id.into(),
                editor_kind: "jetbrains".into(),
                editor_version: version.into(),
                capabilities: Vec::new(),
                timestamp_ms: pid,
                activation_receipt: None,
            }
        };
        let (live, dead) = partition_live_editor_registrations(
            vec![
                registration(420330, "jetbrains-420330-dead", "0.0.1-dead"),
                registration(836968, "jetbrains-836968-live", expected_jetbrains),
            ],
            |pid| pid == 836968,
        );
        assert_eq!(dead.len(), 1);
        assert_eq!(dead[0].pid, 420330);
        let (routes, mismatches) = generation_fenced_native_save_routes(live);
        assert!(
            mismatches.is_empty(),
            "a dead editor's plugin version must not be reported as the blocker: {mismatches:?}"
        );
        assert_eq!(
            routes
                .iter()
                .map(|route| route.editor_id.as_str())
                .collect::<Vec<_>>(),
            vec!["jetbrains-836968-live"]
        );

        // Every registration dead: nothing is live, so the outcome is
        // `no_live_registration`, never a generation mismatch.
        let (live, _) = partition_live_editor_registrations(
            vec![registration(420330, "jetbrains-420330-dead", "0.0.1-dead")],
            |_| false,
        );
        let (routes, mismatches) = generation_fenced_native_save_routes(live);
        let outcome = ReplicaSignalOutcome {
            found: routes.len() + mismatches.len(),
            notified: 0,
            build_mismatches: Vec::new(),
            build_mismatch_refusals: Vec::new(),
            generation_mismatches: mismatches.len(),
            definitive_refusals: 0,
            dead_endpoints: Vec::new(),
            endpoint_unregistered: false,
        };
        assert_eq!(outcome.diagnosis(), "no_live_registration");

        // The production effect must apply the liveness filter before the
        // fence, on every attempt (the plane is re-read per call).
        let source = include_str!("lib.rs");
        let start = source
            .find(&["pub fn request_native_save_for_", "current_projection("].concat())
            .expect("native save effect exists");
        let body = &source[start..];
        let body = &body[..body.find("\n}\n").expect("bounded body")];
        let filter = body
            .find(&["partition_live_editor_", "registrations("].concat())
            .expect("native save must filter registrations on pid liveness");
        let fence = body
            .find(&["generation_fenced_native_", "save_routes(registrations)"].concat())
            .expect("native save keeps its generation fence");
        assert!(
            filter < fence,
            "liveness filter must precede the generation fence"
        );
        assert!(
            body.contains("process_pid_is_live"),
            "the production filter must use real pid liveness"
        );
    }

    #[test]
    fn replica_identity_preserves_a_routable_editor_endpoint_without_liveness_registration() {
        let route = editor_route_from_replica_identity(
            "vscode-4242-9e654d90:/tmp/project/tasks/session.md:refresh-2",
        )
        .expect("native replica identities carry their process-scoped editor route");

        assert_eq!(route.editor_pid, 4242);
        assert_eq!(route.editor_id, "vscode-4242-9e654d90");
        assert!(
            editor_route_from_replica_identity("anonymous-replica").is_none(),
            "untyped identities must not invent a notification endpoint"
        );
    }

    #[test]
    fn current_liveness_endpoint_retires_a_stale_same_pid_replica_route() {
        let route = |editor_id: &str, editor_pid| ReplicaSignalRoute {
            editor_id: editor_id.to_string(),
            editor_pid,
        };
        let routes = authoritative_replica_signal_routes(
            [route("jetbrains-42-current", 42)],
            [
                route("jetbrains-42-retired-classloader", 42),
                route("vscode-84-replica-only", 84),
            ],
        );

        assert!(routes.contains(&route("jetbrains-42-current", 42)));
        assert!(!routes.contains(&route("jetbrains-42-retired-classloader", 42)));
        assert!(
            routes.contains(&route("vscode-84-replica-only", 84)),
            "a CRDT member must remain routable when the liveness journal missed its registration"
        );
    }

    #[test]
    fn warm_supervisor_refreshes_routes_from_appended_durable_liveness() {
        use agent_doc_reliable_sync_io::liveness::{EditorRegistration, LivenessOp};

        let (dir, doc) = temp_doc("warm-liveness-refresh.md");
        let document_hash = agent_doc_hash::document_id_for_path(&doc);
        let database_path = agent_doc_sqlite::state_store::state_db_path(dir.path());
        let old_pid = 4_000_001u64;
        let new_pid = u64::from(std::process::id());
        let old_tag = "old-backend-open".to_string();
        let registration = |pid, editor_id: &str, timestamp_ms| EditorRegistration {
            document_hash: document_hash.clone(),
            pid,
            path: doc.display().to_string(),
            editor_id: editor_id.to_string(),
            editor_kind: "jetbrains".to_string(),
            editor_version: "test".to_string(),
            capabilities: Vec::new(),
            timestamp_ms,
            activation_receipt: None,
        };
        let initial = vec![
            LivenessOp::Open {
                document_hash: document_hash.clone(),
                pid: old_pid,
                tag: old_tag.clone(),
            },
            LivenessOp::Register(registration(old_pid, "jetbrains-old", 1)),
        ];
        agent_doc_sqlite::reliable_sync_inbox::record_local_liveness(
            &database_path,
            "editor-old",
            1,
            &serde_json::to_string(&initial).unwrap(),
        )
        .unwrap();

        assert!(reliable_sync_editor_live_for_file(&doc));
        assert_eq!(
            reliable_sync_editor_registrations_for_file(&doc)[0].editor_id,
            "jetbrains-old"
        );

        let replacement = vec![
            LivenessOp::Close {
                document_hash: document_hash.clone(),
                pid: old_pid,
                observed_tags: vec![old_tag],
            },
            LivenessOp::Open {
                document_hash: document_hash.clone(),
                pid: new_pid,
                tag: "new-backend-open".to_string(),
            },
            LivenessOp::Register(registration(new_pid, "jetbrains-new", 2)),
        ];
        agent_doc_sqlite::reliable_sync_inbox::record_local_liveness(
            &database_path,
            "editor-new",
            1,
            &serde_json::to_string(&replacement).unwrap(),
        )
        .unwrap();

        let outcome = signal_crdt_replica_event_reporting(
            &doc,
            CrdtReplicaEventReason::EditorReplicaReregister,
            0,
        )
        .unwrap();
        let registrations = reliable_sync_editor_registrations_for_file(&doc);
        assert_eq!(registrations.len(), 1);
        assert_eq!(registrations[0].editor_id, "jetbrains-new");
        assert_eq!(registrations[0].pid, new_pid);
        assert_eq!(outcome.found, 1);
        assert!(outcome.dead_endpoints.is_empty());
    }

    #[test]
    fn repeated_unknown_document_probe_does_not_replay_hydrated_liveness_history() {
        let (dir, doc) = temp_doc("bounded-liveness-hydration.md");
        let database_path = agent_doc_sqlite::state_store::state_db_path(dir.path());
        let document_hash = agent_doc_hash::document_id_for_path(&doc);
        agent_doc_sqlite::reliable_sync_inbox::record_local_liveness(
            &database_path,
            "bounded-hydration-history",
            1,
            "[]",
        )
        .unwrap();

        restore_durable_liveness(&doc, &document_hash).unwrap();

        let connection = rusqlite::Connection::open(&database_path).unwrap();
        connection
            .execute(
                "UPDATE reliable_sync_liveness_journal SET ops_json = 'not-json' \
                 WHERE source_key = 'bounded-hydration-history'",
                [],
            )
            .unwrap();

        restore_durable_liveness(&doc, &document_hash)
            .expect("a warm unknown-document probe must query only rows after its durable cursor");
    }

    #[test]
    fn absent_socket_is_definitive_only_when_its_process_is_dead() {
        let missing_socket = anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::NotFound));
        let dead_pid = 2_000_000_000u64;
        assert!(!agent_doc_reliable_sync_io::process_pid_is_live(
            dead_pid as u32
        ));
        assert!(ipc_socket_absent_for_dead_process(
            &missing_socket,
            dead_pid
        ));
        assert!(!ipc_socket_absent_for_dead_process(
            &missing_socket,
            u64::from(std::process::id())
        ));

        let route = ReplicaSignalRoute {
            editor_id: "dead-editor".to_string(),
            editor_pid: dead_pid,
        };
        let outcome = ReplicaSignalOutcome {
            found: 1,
            notified: 0,
            build_mismatches: Vec::new(),
            build_mismatch_refusals: Vec::new(),
            generation_mismatches: 0,
            definitive_refusals: 0,
            dead_endpoints: vec![route],
            endpoint_unregistered: false,
        };
        assert_eq!(
            outcome.classify(),
            ReplicaSignalClass::DefinitivelyUnservedByAll(1)
        );
        assert_eq!(
            outcome.nonconverging_disposition(),
            NonconvergingReplicaDisposition::DropFromDeliveryCut
        );
        assert!(outcome.classify().needs_operator_inspection());
        assert_eq!(
            ReplicaSignalClass::from_diagnosis_token(&outcome.diagnosis()),
            Some(ReplicaSignalClass::DefinitivelyUnservedByAll(1))
        );
    }

    /// A live editor process whose pid no other test shares (`#relayhubtestisolation`).
    ///
    /// The relay hub registry, identity registry and retained projections are
    /// process-global by design: one controller serves every document, and the
    /// editor-pid operations deliberately cross documents —
    /// [`reap_exited_editor_replicas`] retires every membership of an exited pid,
    /// and registration retires the same pid's older editor ids on other
    /// documents (`#staleeditorregprune`). Tests that all claimed
    /// `std::process::id()` as their editor pid therefore pruned and reaped each
    /// other's memberships under parallel `cargo test`, while passing under
    /// `--test-threads=1` and nextest. A per-test child process gives each test
    /// a distinct pid that is genuinely live for `process_pid_is_live`, without
    /// changing the production semantics or serializing the suite. The child is
    /// killed and reaped on drop.
    struct TestEditorProcess(std::process::Child);

    impl TestEditorProcess {
        fn spawn() -> Self {
            let child = std::process::Command::new("sleep")
                .arg("3600")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("spawn a per-test editor process");
            Self(child)
        }

        fn pid(&self) -> u32 {
            self.0.id()
        }
    }

    impl Drop for TestEditorProcess {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// A throwaway tracked document under a temp project root so `doc_hash` and the
    /// per-document keying resolve against a real path.
    fn temp_doc(name: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        // `.agent-doc/` marks the project root for `find_project_root`.
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let path = dir.path().join(name);
        let mut f = std::fs::File::create(&path).unwrap();
        writeln!(f, "# {name}\n\nbody").unwrap();
        (dir, path)
    }

    fn persist_queue_claim_ledger(
        project_root: &std::path::Path,
        doc: &std::path::Path,
        ledger: &agent_doc_queue::queue_claim::QueueClaimLedger,
    ) {
        let conn = agent_doc_sqlite::state_store::open_state_db(project_root).unwrap();
        let document_hash = agent_doc_hash::path_hash(doc).unwrap();
        agent_doc_sqlite::state_store::upsert_queue_document_state_in_db(
            &conn,
            &agent_doc_sqlite::state_store::QueueDocumentStateRecord {
                document_hash,
                state_kind: agent_doc_queue::queue_claim::QUEUE_CLAIMS_STATE_KIND.to_string(),
                canonical_path: doc.canonicalize().unwrap().display().to_string(),
                payload_json: serde_json::to_string(ledger).unwrap(),
                updated_at_secs: 1,
            },
        )
        .unwrap();
    }

    fn persist_queue_receipt_ledger(
        project_root: &std::path::Path,
        doc: &std::path::Path,
        ledger: &agent_doc_queue::claim_release_receipt::ClaimReleaseReceiptLedger,
    ) {
        let conn = agent_doc_sqlite::state_store::open_state_db(project_root).unwrap();
        let document_hash = agent_doc_hash::path_hash(doc).unwrap();
        agent_doc_sqlite::state_store::upsert_queue_document_state_in_db(
            &conn,
            &agent_doc_sqlite::state_store::QueueDocumentStateRecord {
                document_hash,
                state_kind:
                    agent_doc_queue::claim_release_receipt::CLAIM_RELEASE_RECEIPTS_STATE_KIND
                        .to_string(),
                canonical_path: doc.canonicalize().unwrap().display().to_string(),
                payload_json: serde_json::to_string(ledger).unwrap(),
                updated_at_secs: 1,
            },
        )
        .unwrap();
    }

    /// `#claimidsurvives` `#controllerhandoff`: a controller recycle reseeds
    /// the canonical from an older cut (here one that painted the running rows
    /// `⚠️`, duplicated the claimed tree, and gave its row a generated id).
    /// The durable attempt is the authority: while its owner session is live
    /// and its heartbeat fresh, every copy of its row hydrates back to `🚧`
    /// with the same owner and generation, and the ledger attempt stays
    /// `Running` and bound to its worker. With the owner process gone the row
    /// is `⚠️` (the worker is not running), never re-offered, and the ledger
    /// attempt still holds its worker, so the hand-back can be reported.
    #[test]
    fn controller_recycle_keeps_a_running_claim_running_across_reseed() {
        let parent = "https://github.com/haiven-dev/haiven-sdk/pull/377";
        let leaf = format!("{parent}: #rebase");
        let stale = format!(
            concat!(
                "<!-- agent:queue -->\n",
                "- ### {parent}\n",
                "  - ⚠️ [#subagent:rebase377#1] #rebase [#q-5a5a5a5a5a5a]\n",
                "- ### {parent}\n",
                "  - ⚠️ [#subagent:rebase377#1] #rebase [#q-5a5a5a5a5a5a]\n",
                "- unrelated operator row\n",
                "<!-- /agent:queue -->\n",
            ),
            parent = parent,
        );
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        for (pid, expected) in [
            (std::process::id(), "🚧 [#subagent:rebase377#1] #rebase"),
            (u32::MAX - 7, "⚠️ [#subagent:rebase377#1] #rebase"),
        ] {
            let (dir, doc) = temp_doc("recycle-running-claim.md");
            std::fs::write(&doc, &stale).unwrap();
            let mut ledger = agent_doc_queue::queue_claim::QueueClaimLedger::default();
            ledger.claim_in_session(
                &leaf,
                "subagent:rebase377",
                now,
                3600,
                Some(agent_doc_queue::queue_claim::ClaimOwnerSession {
                    harness: None,
                    session_id: Some("coordinator".to_string()),
                    pane: None,
                    pid: Some(pid),
                }),
            );
            ledger
                .start(
                    &leaf,
                    "subagent:rebase377",
                    "worker:rebase377",
                    now,
                    3600,
                    Some(1),
                )
                .unwrap();
            persist_queue_claim_ledger(dir.path(), &doc, &ledger);

            let projected = durable_queue_attempt_projection(&doc, &stale).unwrap();
            assert_eq!(
                projected.matches(expected).count(),
                2,
                "pid {pid}: every duplicated copy carries the durable attempt:\n{projected}"
            );
            assert!(
                projected.contains(" unrelated operator row\n"),
                "{projected}"
            );
            assert_eq!(
                durable_queue_attempt_projection(&doc, &projected).unwrap(),
                projected,
                "hydration is idempotent"
            );
            let held = agent_doc_queue::queue_claim::QueueClaimLedger::from_state_payload(
                &serde_json::to_string(&ledger).unwrap(),
            )
            .unwrap();
            assert_eq!(held.claims.len(), 1);
            assert_eq!(
                held.claims[0].state,
                agent_doc_queue::queue_claim::QueueClaimState::Running
            );
            assert_eq!(
                held.claims[0]
                    .worker
                    .as_ref()
                    .map(|worker| worker.worker_id.as_str()),
                Some("worker:rebase377")
            );
        }
    }

    #[test]
    fn controller_hydration_derives_exact_queue_attempt_markers_idempotently() {
        let (dir, doc) = temp_doc("queue-attempt-hydration.md");
        let stale = concat!(
            "## Status <!-- agent:status -->\nOperator status.\n<!-- /agent:status -->\n",
            "## Active <!-- agent:active priority -->\n",
            "- **Running** (1)\n  - stale item\n    - **Status:** running\n",
            "<!-- /agent:active -->\n",
            "<!-- agent:queue -->\n",
            "- 🚧 claimed item\n",
            "- running item\n",
            "- 🟡 reported item\n",
            "- ⏳ unrelated operator hold\n",
            "<!-- /agent:queue -->\n",
        );
        std::fs::write(&doc, stale).unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let mut ledger = agent_doc_queue::queue_claim::QueueClaimLedger::default();
        ledger.claim("claimed item", "subagent:claimed", now, 3600);
        ledger.claim("running item", "subagent:running", now, 3600);
        ledger
            .start(
                "running item",
                "subagent:running",
                "worker-running",
                now,
                3600,
                Some(1),
            )
            .unwrap();
        ledger.claim("reported item", "subagent:reported", now, 3600);
        ledger
            .start(
                "reported item",
                "subagent:reported",
                "worker-reported",
                now,
                3600,
                Some(1),
            )
            .unwrap();
        ledger
            .claims
            .iter_mut()
            .find(|claim| claim.item_text == "reported item")
            .unwrap()
            .state = agent_doc_queue::queue_claim::QueueClaimState::Reported;
        persist_queue_claim_ledger(dir.path(), &doc, &ledger);

        let projected = durable_queue_attempt_projection(&doc, stale).unwrap();
        assert!(
            projected.contains("- 🟡 [#subagent:claimed#1] claimed item\n"),
            "{projected}"
        );
        assert!(
            projected.contains("- 🚧 [#subagent:running#1] running item\n"),
            "{projected}"
        );
        assert!(
            projected.contains("- ☑️ [#subagent:reported#1] reported item\n"),
            "{projected}"
        );
        assert!(
            projected.contains("- ⏳ unrelated operator hold\n"),
            "an unrelated row must remain byte-identical:\n{projected}"
        );
        assert!(
            projected.contains("📤 Queue handoff: 1 reported item")
                && projected.contains("- **Needs integration** (1)")
                && projected.contains("- **Status:** reported")
                && projected.contains("Operator status."),
            "{projected}"
        );
        assert_eq!(
            durable_queue_attempt_projection(&doc, &projected).unwrap(),
            projected,
            "hydrating the same durable attempts twice must be idempotent"
        );
    }

    /// `#stageagentharness`: the relay cannot observe whether a stage harness
    /// is installed (the CLI's `PATH`), so it keeps a painted
    /// `⛔ ⟦agent=<name> unavailable⟧` byte-identical instead of repainting
    /// it `📥` and re-offering a row every claim refuses.
    #[test]
    fn controller_hydration_keeps_a_parked_stage_harness_hold() {
        let (_dir, doc) = temp_doc("parked-stage-hydration.md");
        let content = "<!-- agent:queue subagents go -->\n\
- ✅ #address |>\n\
\x20\x20- ⛔ ⟦agent=codex unavailable⟧ #adversarial agent=codex\n\
- 📥 write the release notes\n\
<!-- /agent:queue -->\n";
        std::fs::write(&doc, content).unwrap();
        let projected = durable_queue_attempt_projection(&doc, content).unwrap();
        assert!(
            projected.contains("  - ⛔ ⟦agent=codex unavailable⟧ #adversarial agent=codex\n"),
            "{projected}"
        );
        assert!(
            projected.contains("- 📥 write the release notes\n"),
            "{projected}"
        );
    }

    /// `#waitingheadingpending`, agent-doc-bugs.md 2026-11-14T22:36Z: the
    /// controller handoff after a `make install` painted `📥` on the
    /// Waiting-on-you heading of `agent:run id=main` (`targets=1`, text_len
    /// +5 bytes = `📥 `), so session-check and the Stop hook refused closeout
    /// over a container. The heading sits above a claimed row and its only
    /// item holds nothing but packet metadata, so the group-parent derivation
    /// finds no leaf under it. Hydration paints the claimed row, leaves the
    /// heading unmarked, and clears a `📥` an older pass already left there.
    #[test]
    fn controller_hydration_never_marks_the_waiting_on_you_heading() {
        let (dir, doc) = temp_doc("waiting-heading-hydration.md");
        let heading = "Waiting on you — answer by adding a child line under an item <!-- agent-doc:waiting-on-you -->";
        let body = |heading_prefix: &str, claimed: &str| {
            format!(
                "## Run <!-- agent:run id=\"main\" subagents priority go -->\n\
- ### {heading_prefix}{heading}\n\
\x20\x20- ⟦you: 1 · agent: 0 · done: 0⟧ [#vscodecodersmoke] Run the smoke on a real workspace. <!-- agent-doc:waiting-item -->\n\
\x20\x20\x20\x20- **Next:** you — reply under this item with the decision or result it asks for (evidence: no answer or attempt in its packet yet) ▫️\n\
\x20\x20\x20\x20- **Response:** Run the smoke on a real workspace. ▫️\n\
\x20\x20\x20\x20\x20\x20- **Timestamp:** 2026-11-13T21:01-05:00 ▫️\n\
\x20\x20\x20\x20\x20\x20- **Question:** What decision or completion result should be recorded? ▫️\n\
\x20\x20\x20\x20\x20\x20- **Next actions:** ▫️\n\
\x20\x20\x20\x20\x20\x20\x20\x20- **Action:** Run the smoke on a real workspace. ▫️\n\
- ### ~~do [#heldloopstophook] ⟦published⟧~~\n\
- {claimed}do [#waitingheadingpending]\n\
<!-- /agent:run -->\n"
            )
        };
        let stale = body("", "");
        std::fs::write(&doc, &stale).unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let mut ledger = agent_doc_queue::queue_claim::QueueClaimLedger::default();
        ledger.claim(
            "do [#waitingheadingpending]",
            "subagent:waithead",
            now,
            3600,
        );
        ledger
            .start(
                "do [#waitingheadingpending]",
                "subagent:waithead",
                "worker-waithead",
                now,
                3600,
                Some(1),
            )
            .unwrap();
        persist_queue_claim_ledger(dir.path(), &doc, &ledger);

        let expected = body("", "🚧 [#subagent:waithead#1] ");
        let projected = durable_queue_attempt_projection(&doc, &stale).unwrap();
        assert_eq!(projected, expected, "only the claimed row is painted");
        assert_eq!(
            durable_queue_attempt_projection(&doc, &projected).unwrap(),
            projected,
            "hydration is idempotent"
        );
        let painted = body("📥 ", "🚧 [#subagent:waithead#1] ");
        assert_eq!(
            durable_queue_attempt_projection(&doc, &painted).unwrap(),
            expected,
            "a stale 📥 on the heading is cleared, not kept"
        );
        assert_eq!(
            agent_doc_queue::transient_closeout::assess_transient_closeout(
                &painted,
                &agent_doc_queue::transient_closeout::CloseoutEvidence::default(),
            )
            .unwrap()
            .debts
            .iter()
            .filter(|debt| debt.row.contains("Waiting on you"))
            .count(),
            0,
            "the heading's marker owes no closeout transition"
        );
    }

    /// `#terminalitemstability`: controller hydration never reopens a struck
    /// row, regardless of the durable attempt state.
    #[test]
    fn controller_hydration_keeps_every_struck_attempt_state_struck() {
        let (dir, doc) = temp_doc("struck-reported-hydration.md");
        let struck = "<!-- agent:queue -->\n\
- ~~reported item~~\n\
- ~~running item~~\n\
<!-- /agent:queue -->\n";
        std::fs::write(&doc, struck).unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let mut ledger = agent_doc_queue::queue_claim::QueueClaimLedger::default();
        for (item, owner) in [
            ("reported item", "subagent:reported"),
            ("running item", "subagent:running"),
        ] {
            ledger.claim(item, owner, now, 3600);
            ledger
                .start(item, owner, &format!("worker-{owner}"), now, 3600, Some(1))
                .unwrap();
        }
        ledger
            .claims
            .iter_mut()
            .find(|claim| claim.item_text == "reported item")
            .unwrap()
            .state = agent_doc_queue::queue_claim::QueueClaimState::Reported;
        persist_queue_claim_ledger(dir.path(), &doc, &ledger);

        let projected = durable_queue_attempt_projection(&doc, struck).unwrap();
        assert!(projected.contains("- ~~reported item~~\n"), "{projected}");
        assert!(
            projected.contains("- ~~running item~~\n"),
            "a running attempt cannot contradict terminal document authority: {projected}"
        );
    }

    #[test]
    fn controller_restart_never_replays_a_cancelled_generation_onto_readded_text() {
        let (dir, doc) = temp_doc("cancelled-queue-attempt-hydration.md");
        let item = "finish sdk demo";
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let mut claims = agent_doc_queue::queue_claim::QueueClaimLedger::default();
        claims.claim(item, "subagent:sdk", now, 3600);
        let running = claims
            .start(item, "subagent:sdk", "worker:sdk", now, 3600, Some(1))
            .unwrap();
        let key = agent_doc_queue::queue_claim::completion_attestation_key(
            &running.identity,
            &running.owner,
            running.generation,
            running.claimed_at_secs,
            &running.worker.as_ref().unwrap().worker_id,
        )
        .unwrap();
        let mut receipts =
            agent_doc_queue::claim_release_receipt::ClaimReleaseReceiptLedger::default();
        receipts
            .record_response_capture(
                &running,
                key.clone(),
                "The SDK demo was completed.",
                now + 1,
                3600,
            )
            .unwrap();
        let reported = claims.report(item, Some(1)).unwrap();
        receipts
            .record(&reported, key.clone(), now + 1, 3600)
            .unwrap();
        claims
            .cancel_attempt(item, Some(reported.generation), now + 2)
            .unwrap();
        persist_queue_claim_ledger(dir.path(), &doc, &claims);
        persist_queue_receipt_ledger(dir.path(), &doc, &receipts);

        let completion = agent_doc_document::subagent_completion::cell(&reported.owner, item, &key);
        let stale = format!(
            "<!-- agent:exchange -->\n{completion}\n<!-- /agent:exchange -->\n\n\
             <!-- agent:queue -->\n- 📤 [#subagent:sdk#1] {item}\n<!-- /agent:queue -->\n"
        );
        let projected = durable_queue_attempt_projection(&doc, &stale).unwrap();
        assert!(
            projected.contains(&format!("- 📤 [#subagent:sdk#1] {item}\n")),
            "reported presentation remains terminal until the operator reopens it: {projected}"
        );

        claims.claim(item, "subagent:sdk-retry", now + 3, 3600);
        assert_eq!(claims.claims[0].generation, 2);
        persist_queue_claim_ledger(dir.path(), &doc, &claims);
        // `#managedlistnodrift`: the visible reported marker is output. A new
        // durable attempt repaints the row from that attempt; the cancelled
        // generation's report is never replayed onto it, whether or not the
        // operator first removed the stale marker.
        let replacement = durable_queue_attempt_projection(&doc, &projected).unwrap();
        assert!(
            replacement.contains("- 🟡 [#subagent:sdk-retry#2] finish sdk demo\n"),
            "{replacement}"
        );

        let operator_reopened = projected.replace(
            &format!("- 📤 [#subagent:sdk#1] {item}\n"),
            &format!("- {item}\n"),
        );
        let replacement = durable_queue_attempt_projection(&doc, &operator_reopened).unwrap();
        assert!(
            replacement.contains("- 🟡 [#subagent:sdk-retry#2] finish sdk demo\n"),
            "{replacement}"
        );
        assert!(!replacement.contains("☑️"), "{replacement}");
        assert!(!replacement.contains("📫"), "{replacement}");
        assert!(!replacement.contains("📤"), "{replacement}");
        assert!(!replacement.contains("🔄"), "{replacement}");
    }

    #[test]
    fn cold_disk_seed_is_overlaid_by_the_durable_running_attempt() {
        let (dir, doc) = temp_doc("cold-disk-running-claim.md");
        let item = "#gh-issue https://github.com/btakita/agent-doc/issues/299";
        let stale = format!(
            "<!-- agent:queue -->\n- {item}\n- unrelated pending work\n<!-- /agent:queue -->\n"
        );
        std::fs::write(&doc, &stale).unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let mut ledger = agent_doc_queue::queue_claim::QueueClaimLedger::default();
        ledger.claim(item, "subagent:gh299", now, 3600);
        ledger
            .start(item, "subagent:gh299", "/root/gh299", now, 3600, Some(1))
            .unwrap();
        persist_queue_claim_ledger(dir.path(), &doc, &ledger);

        with_hub_seeded_from_file(&doc, |hub| {
            let canonical = hub.canonical_text();
            assert!(
                canonical.contains(&format!("- 🚧 [#subagent:gh299#1] {item}\n")),
                "{canonical}"
            );
            assert!(
                canonical.contains("- 📥 unrelated pending work\n"),
                "{canonical}"
            );
        })
        .unwrap();
        // Disk remains a stale recovery cut. The fix repairs canonical authority,
        // not by bypass-writing behind an attached editor.
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), stale);
    }

    #[test]
    fn cold_controller_restart_reprojects_a_durable_claim_onto_stale_disk() {
        let (dir, doc) = temp_doc("boss-room-claim-restart.md");
        let item = "verify the Boss Room queue claim survives restart";
        let stale =
            format!("<!-- agent:queue subagents go -->\n- 📥 {item}\n<!-- /agent:queue -->\n");
        std::fs::write(&doc, &stale).unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let mut ledger = agent_doc_queue::queue_claim::QueueClaimLedger::default();
        ledger.claim(item, "subagent:sdk-demo", now, 3600);
        persist_queue_claim_ledger(dir.path(), &doc, &ledger);

        let assert_claimed = || {
            with_hub_seeded_from_file(&doc, |hub| {
                let canonical = hub.canonical_text();
                assert!(
                    canonical.contains(&format!("- 🟡 [#subagent:sdk-demo#1] {item}\n")),
                    "{canonical}"
                );
            })
            .unwrap();
        };

        // Load Boss Room: the durable ledger overlays the stale disk cut.
        assert_claimed();
        // Stop Boss Room: discard every process-local controller projection,
        // while state.db and the intentionally stale disk file remain.
        drop_controller_state_for_test(&doc);
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), stale);
        // Start Boss Room: cold hydration must re-project the same claim.
        assert_claimed();
    }

    /// `#relayhubperdoclock`: one busy document must not block another.
    ///
    /// This is the saturation fix's whole point, and it is a *structural* claim,
    /// so the test is structural too — no sleeps, no timing margins. A worker
    /// takes document A's hub and holds it open until told to let go. While it
    /// is held, document B's `with_hub` must complete. Under the old
    /// by-value registry both documents shared one process-global mutex, so B
    /// would block until A released and this deadlocks; `recv_timeout` turns
    /// that into a failure instead of a hung suite.
    ///
    /// The real-world shape (2026-07-26): a second session looping 3.3 MB
    /// replica bootstraps on one document made every unrelated document's 5s
    /// authority resolve time out — nine consecutive closeout attempts — while
    /// `admin inspect`, which never takes this lock, stayed instant.
    #[test]
    fn a_busy_document_hub_does_not_block_another_document() {
        let (_dir_a, doc_a) = temp_doc("busy.md");
        let (_dir_b, doc_b) = temp_doc("bystander.md");
        // Allocate both hubs up front so the test measures hub contention, not
        // first-contact allocation.
        with_hub(&doc_a, |_| ()).unwrap();
        with_hub(&doc_b, |_| ()).unwrap();

        let (holding_tx, holding_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let (bystander_tx, bystander_rx) = std::sync::mpsc::channel::<()>();

        let busy = {
            let doc_a = doc_a.clone();
            thread::spawn(move || {
                with_hub(&doc_a, |_| {
                    holding_tx.send(()).unwrap();
                    // Hold A's hub until the bystander has proven it got through.
                    release_rx.recv().unwrap();
                })
                .unwrap();
            })
        };

        holding_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("worker should acquire document A's hub");

        let bystander = {
            let doc_b = doc_b.clone();
            thread::spawn(move || {
                with_hub(&doc_b, |_| ()).unwrap();
                bystander_tx.send(()).unwrap();
            })
        };

        let served = bystander_rx.recv_timeout(Duration::from_secs(10));
        // Release A regardless, so a failure reports cleanly instead of hanging.
        release_tx.send(()).unwrap();
        busy.join().unwrap();
        bystander.join().unwrap();

        served.expect(
            "document B must be served while document A's hub is held; \
             a process-global registry lock makes one busy document starve every other",
        );
    }

    #[test]
    fn an_existing_hub_never_decodes_its_retained_recovery_projection() {
        let (_dir, doc) = temp_doc("existing-hub-skips-retained-decode.md");
        with_hub(&doc, |hub| {
            hub.apply_canonical_replace("", "live canonical\n").unwrap();
        })
        .unwrap();
        let hash = agent_doc_fs::document_state_hash(&doc).unwrap();
        let mut poisoned = retained_canonical_projections()
            .observe(&hash)
            .expect("the live hub publishes a retained recovery projection");
        poisoned.state = vec![0xff];
        retained_canonical_projections().retain(&hash, poisoned);

        let text = with_hub(&doc, |hub| hub.canonical_text())
            .expect("an existing live hub must bypass retained decoding");

        assert_eq!(text, "live canonical\n");
    }

    /// The registry lock itself must never be held across hub work, which is what
    /// makes the isolation above hold for *allocation* too — a first-contact
    /// `with_hub` on a new document cannot be blocked by a busy existing one.
    #[test]
    fn allocating_a_new_document_hub_does_not_block_on_a_busy_one() {
        let (_dir_a, doc_a) = temp_doc("busy-alloc.md");
        let (_dir_b, doc_b) = temp_doc("fresh-alloc.md");
        with_hub(&doc_a, |_| ()).unwrap();

        let (holding_tx, holding_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let (fresh_tx, fresh_rx) = std::sync::mpsc::channel::<()>();

        let busy = {
            let doc_a = doc_a.clone();
            thread::spawn(move || {
                with_hub(&doc_a, |_| {
                    holding_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                })
                .unwrap();
            })
        };
        holding_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("worker should acquire document A's hub");

        let fresh = {
            let doc_b = doc_b.clone();
            thread::spawn(move || {
                // First contact for B: allocates a hub while A's is held.
                with_hub(&doc_b, |_| ()).unwrap();
                fresh_tx.send(()).unwrap();
            })
        };
        let served = fresh_rx.recv_timeout(Duration::from_secs(10));
        release_tx.send(()).unwrap();
        busy.join().unwrap();
        fresh.join().unwrap();

        served.expect("allocating a hub for a new document must not wait on a busy document");
    }

    #[test]
    fn durable_recovery_projection_keeps_lineage_with_exact_bytes() {
        let (_dir, doc) = temp_doc("lineage-projection.md");
        let projection =
            RelayHub::from_text(CANONICAL_CLIENT_ID, "projection one\n").projection_bytes();
        agent_doc_snapshot_io::checkpoint_crdt_recovery_projection(
            &doc,
            &projection,
            "lineage-one",
        )
        .unwrap();
        let loaded = agent_doc_snapshot_io::load_crdt_recovery_projection(&doc)
            .unwrap()
            .unwrap();
        assert_eq!(loaded.projection, projection);
        assert_eq!(loaded.lineage, "lineage-one");

        let replacement =
            RelayHub::from_text(CANONICAL_CLIENT_ID, "projection two\n").projection_bytes();
        agent_doc_snapshot_io::checkpoint_crdt_recovery_projection(
            &doc,
            &replacement,
            "lineage-two",
        )
        .unwrap();
        let loaded = agent_doc_snapshot_io::load_crdt_recovery_projection(&doc)
            .unwrap()
            .unwrap();
        assert_eq!(loaded.projection, replacement);
        assert_eq!(loaded.lineage, "lineage-two");
    }

    fn seed_live_reliable_sync_open(file: &str) {
        seed_live_reliable_sync_open_for_pid(file, std::process::id());
    }

    /// Seed the reliable-sync `Open` fact for `pid`, so a test whose editor is a
    /// [`TestEditorProcess`] keeps its liveness fact and its replica identity on
    /// the same pid, as a real editor does.
    fn seed_live_reliable_sync_open_for_pid(file: &str, pid: u32) {
        let document_hash = agent_doc_hash::document_id_for_path(Path::new(file));
        agent_doc_reliable_sync_io::global_liveness_plane()
            .lock()
            .restore_liveness(&[agent_doc_reliable_sync_io::liveness::LivenessOp::Open {
                document_hash,
                pid: pid.into(),
                tag: format!("test-editor-{pid}:{file}"),
            }]);
    }

    const WELD_CLEAN: &str = concat!(
        "<!-- agent:exchange -->\n",
        "### Re: prior — gpt-5\n\n",
        "Done.\n\n",
        "Add the rule then push\n",
        "<!-- agent:boundary:abc123 -->\n",
        "<!-- /agent:exchange -->\n\n",
        "<!-- agent:backlog -->\n",
        "- [ ] 🚧 [#plcite] push\n",
        "- [ ] [#rotate-secrets] Rotate terminal secrets\n",
        "<!-- /agent:backlog -->\n",
    );

    fn weld_outcome(content: String) -> agent_doc_merge::response_cell::ResponseCellAddOutcome {
        agent_doc_merge::response_cell::ResponseCellAddOutcome {
            content,
            cell_id: "cell-weld".to_string(),
            applied: true,
        }
    }

    fn welded_target() -> String {
        WELD_CLEAN.replace(
            "- [ ] 🚧 [#plcite] push\n",
            "- [ ] 🚧 [#plcite] push### Re: push — fable-5\n> **Queue prompt:** push\n\nPushed `main`.\n",
        )
    }

    /// `#responsecellweldguard` (GH #86 follow-up): a response-cell target that
    /// welds the response into a tracked backlog row is repaired before it is
    /// applied, instead of being accepted and refused later by commit.
    #[test]
    fn response_cell_target_weld_is_repaired_before_apply() {
        let (_dir, doc) = temp_doc("weld-guard.md");
        let guarded = guard_response_cell_target_against_tracked_weld(
            &doc,
            WELD_CLEAN,
            weld_outcome(welded_target()),
        )
        .expect("a provable weld is repaired, not refused");
        agent_doc_template::guard_no_conversation_content_inside_tracked_components(
            &guarded.content,
        )
        .expect("the applied target carries no tracked-component weld");
        assert!(guarded.content.contains("- [ ] 🚧 [#plcite] push\n"));
        assert_eq!(guarded.content.matches("### Re: push").count(), 1);

        // A weld the repair cannot place is refused; canonical stays unchanged.
        let unprovable = welded_target().replace(
            "<!-- /agent:backlog -->",
            "### Re: other — fable-5\nmore\n<!-- /agent:backlog -->",
        );
        assert!(
            guard_response_cell_target_against_tracked_weld(
                &doc,
                WELD_CLEAN,
                weld_outcome(unprovable)
            )
            .is_err()
        );

        // A clean target passes through untouched.
        let clean = guard_response_cell_target_against_tracked_weld(
            &doc,
            WELD_CLEAN,
            weld_outcome(WELD_CLEAN.to_string()),
        )
        .unwrap();
        assert_eq!(clean.content, WELD_CLEAN);
    }

    /// `#droppedreplicapull`: a replica dropped from the delivery cut that keeps
    /// pulling must be told to re-register, and re-registering must deliver the
    /// response it missed. Before the fix the pull answered `updates=0` forever.
    #[test]
    fn pull_from_dropped_replica_is_refused_until_reregister_delivers_missed_response() {
        let (_dir, doc) = temp_doc("dropped-replica-pull.md");
        std::fs::write(
            &doc,
            "---\nagent_doc_format: template\n---\n\n<!-- agent:exchange patch=append -->\n❯ operator prompt\n<!-- agent:boundary:abc -->\n<!-- /agent:exchange -->\n",
        )
        .unwrap();
        seed_live_reliable_sync_open(&doc.display().to_string());
        let identity = "intellij:dropped-replica-pull";
        let (client_id, _) = register_replica_for_file(&doc, identity)
            .unwrap()
            .expect("live editor should register with the relay");

        // The controller drops the member (endpoint refused), then commits a
        // response the dropped member never receives.
        assert!(
            with_existing_hub(&doc, |hub| hub.disconnect(client_id))
                .unwrap()
                .unwrap()
        );
        let response = "### Re: operator prompt — gpt-5\n\nDelivered after re-register.";
        add_response_cell_for_file(&doc, None, response, None, "test")
            .unwrap()
            .expect("editor-attached response add should use the relay");

        assert!(
            pull_replica_updates_for_file(&doc, identity)
                .unwrap()
                .is_none(),
            "a pull from a disconnected member must be refused so the editor re-registers"
        );

        let (reregistered_id, bootstrap) = register_replica_for_file(&doc, identity)
            .unwrap()
            .expect("the same editor re-registers");
        assert_eq!(reregistered_id, client_id);
        let replica = agent_doc_merge::crdt_sync::ReplicaState::new(reregistered_id);
        replica.apply_update(&bootstrap).unwrap();
        assert!(
            replica.text().contains("Delivered after re-register."),
            "the re-register bootstrap must carry the missed response"
        );
        let pull = pull_replica_updates_for_file(&doc, identity)
            .unwrap()
            .expect("a re-registered member pulls normally");
        assert!(pull.delivery.live);
    }

    /// `#q-a1916b38ef89`: a bridge gave up on a rewrite, registered again and
    /// published it from the visible buffer. The abandoned request then runs.
    /// It names a registration the relay no longer holds, so it is refused: the
    /// row is not inserted a second time.
    #[test]
    fn a_late_update_of_a_replaced_bridge_registration_is_refused() {
        let (_dir, doc) = temp_doc("late-bridge-update.md");
        std::fs::write(&doc, "- row\n- tail\n").unwrap();
        seed_live_reliable_sync_open(&doc.display().to_string());
        let register = |identity: &str| {
            let (client_id, bootstrap) = register_replica_for_file(&doc, identity)
                .unwrap()
                .expect("live editor should register with the relay");
            agent_doc_merge::crdt_sync::ReplicaState::from_encoded(client_id, &bootstrap).unwrap()
        };
        let rewrite = |editor: &agent_doc_merge::crdt_sync::ReplicaState| {
            let frontier = editor.state_vector();
            editor.apply_local_edit(0, 6, "- typed\n");
            editor.diff(&frontier).unwrap()
        };
        let canonical = || {
            with_existing_hub(&doc, |hub| hub.canonical_text())
                .unwrap()
                .unwrap()
        };
        let first = "nvim-lsp:1:late:refresh-1";
        let second = "nvim-lsp:1:late:refresh-2";
        let abandoned = rewrite(&register(first));
        with_existing_hub(&doc, |hub| {
            hub.compact_authoritative_epoch("- row\n- tail\n")
        })
        .unwrap()
        .unwrap()
        .unwrap();
        let published = rewrite(&register(second));
        assert!(
            relay_replica_update_for_file(&doc, second, &published)
                .unwrap()
                .is_some()
        );
        assert_eq!(canonical(), "- typed\n- tail\n");
        assert!(
            relay_replica_update_for_file(&doc, first, &abandoned)
                .unwrap()
                .is_none()
        );
        assert_eq!(canonical(), "- typed\n- tail\n");
        assert_eq!(live_replica_count_for_file(&doc), 1);
    }

    /// A registration its client gave up on runs after the one that replaced
    /// it, and retires it. The retired member's pull is answered as a missing
    /// member, so the client registers again. An error told it nothing, and the
    /// editor stayed connected without another update.
    #[test]
    fn a_pull_of_a_member_an_abandoned_registration_retired_is_a_missing_member() {
        let (_dir, doc) = temp_doc("abandoned-register.md");
        std::fs::write(&doc, "- row\n").unwrap();
        seed_live_reliable_sync_open(&doc.display().to_string());
        let abandoned = "vim-lsp:1:abandoned:refresh-1";
        let current = "vim-lsp:1:abandoned:refresh-2";
        for identity in [current, abandoned] {
            register_replica_for_file(&doc, identity)
                .unwrap()
                .expect("live editor should register with the relay");
        }
        assert!(
            pull_replica_updates_for_file(&doc, current)
                .unwrap()
                .is_none()
        );
        register_replica_for_file(&doc, current)
            .unwrap()
            .expect("the retired member should register again");
        assert!(
            pull_replica_updates_for_file(&doc, current)
                .unwrap()
                .is_some()
        );
        assert_eq!(live_replica_count_for_file(&doc), 1);
    }

    /// `#q-a1916b38ef89`: a bridge update the relay must not merge is refused,
    /// never answered as accepted and dropped. The bridge took that answer for
    /// an acknowledgement, and the next projection rolled the buffer back.
    #[test]
    fn a_fenced_bridge_update_is_refused_not_quarantined() {
        let (_dir, doc) = temp_doc("fenced-bridge-update.md");
        std::fs::write(&doc, "- row\n").unwrap();
        seed_live_reliable_sync_open(&doc.display().to_string());
        let identity = "vim-lsp:1:fenced:refresh-1";
        let (client_id, bootstrap) = register_replica_for_file(&doc, identity)
            .unwrap()
            .expect("live editor should register with the relay");
        let editor =
            agent_doc_merge::crdt_sync::ReplicaState::from_encoded(client_id, &bootstrap).unwrap();
        with_existing_hub(&doc, |hub| hub.require_canonical_projection(client_id)).unwrap();
        let frontier = editor.state_vector();
        editor.apply_local_edit(6, 0, "- typed\n");
        assert!(
            relay_replica_update_for_file(&doc, identity, &editor.diff(&frontier).unwrap())
                .unwrap()
                .is_none()
        );
    }

    /// `#q-2ee6b28990cc`: the first edit after a text rebuild replaces its
    /// row, and one that overlaps the rebuilt text is refused like a lost
    /// membership, with no replace delivery left to roll the buffer back.
    #[test]
    fn an_update_from_a_retired_history_is_restated_or_refused_for_reregister() {
        let (dir, doc) = temp_doc("retired-lineage-update.md");
        std::fs::write(&doc, "- row\n- tail\n").unwrap();
        seed_live_reliable_sync_open(&doc.display().to_string());
        let identity = "nvim-lsp:1:retired-lineage-update";
        let (client_id, bootstrap) = register_replica_for_file(&doc, identity)
            .unwrap()
            .expect("live editor should register with the relay");
        let editor =
            agent_doc_merge::crdt_sync::ReplicaState::from_encoded(client_id, &bootstrap).unwrap();
        let rewrite = |old: &str, new: &str| {
            let at = editor.text().find(old).unwrap();
            let frontier = editor.state_vector();
            editor.apply_local_edit(
                u32::try_from(at).unwrap(),
                u32::try_from(old.len()).unwrap(),
                new,
            );
            relay_replica_update_for_file(&doc, identity, &editor.diff(&frontier).unwrap()).unwrap()
        };
        let canonical = || {
            with_existing_hub(&doc, |hub| hub.canonical_text())
                .unwrap()
                .unwrap()
        };
        with_existing_hub(&doc, |hub| {
            hub.compact_authoritative_epoch("- row\n- tail\n")
        })
        .unwrap()
        .unwrap()
        .unwrap();
        assert!(rewrite("- row\n", "- one\n").is_some());
        assert!(rewrite("- one\n", "- two\n").is_some());
        assert_eq!(canonical(), "- two\n- tail\n");

        with_existing_hub(&doc, |hub| {
            hub.adopt_authoritative_text("- rebuilt\n- tail\n")
        })
        .unwrap()
        .unwrap()
        .unwrap();
        assert!(rewrite("- two\n", "- typed\n").is_none());
        assert_eq!(canonical(), "- rebuilt\n- tail\n");
        assert!(pull_rebootstrap_for_file(&doc, identity).unwrap().is_none());
        assert!(
            pull_replica_updates_for_file(&doc, identity)
                .unwrap()
                .is_none(),
            "the next pull asks the editor to register again"
        );
        let log = std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(log.contains("crdt_replica_update_from_retired_history"));
        assert!(log.contains("outcome=restated"));
        assert!(log.contains("outcome=refused recovery=reregister_from_visible_buffer"));
    }

    /// `#replicapositiondrift` (2026-11-05 00:52-00:53Z, agent-doc-bugs.md):
    /// the controller compacted the canonical into a fresh epoch, the old
    /// JetBrains replica consumed the replace delivery but could not reattach,
    /// and kept pulling as the same member. The next controller write was then
    /// handed to it encoded in the fresh history, which reuses the retired
    /// history's op ids, and landed 674 code points past its row. A retired
    /// member must be refused until it re-registers, and that registration must
    /// be a full bootstrap even when its retained frontier looks covered.
    #[test]
    fn a_member_retired_by_an_epoch_rebuild_is_refused_deltas_until_a_full_reregister() {
        let (dir, doc) = temp_doc("retired-lineage-pull.md");
        let ops_log = dir.path().join(".agent-doc/logs/ops.log");
        std::fs::write(
            &doc,
            "---\nagent_doc_format: template\n---\n\n<!-- agent:exchange patch=append -->\n❯ operator prompt\n<!-- agent:boundary:abc -->\n<!-- /agent:exchange -->\n",
        )
        .unwrap();
        seed_live_reliable_sync_open(&doc.display().to_string());
        let identity = "intellij:retired-lineage-pull";
        let (client_id, bootstrap) = register_replica_for_file(&doc, identity)
            .unwrap()
            .expect("live editor should register with the relay");
        let retired_native =
            agent_doc_merge::crdt_sync::ReplicaState::from_encoded(client_id, &bootstrap).unwrap();
        let retired_frontier = retired_native.state_vector();

        with_existing_hub(&doc, |hub| {
            let text = hub.canonical_text();
            hub.compact_authoritative_epoch(&text)
        })
        .unwrap()
        .unwrap()
        .unwrap();
        assert!(
            pull_rebootstrap_for_file(&doc, identity).unwrap().is_some(),
            "the replace delivery is still served first"
        );

        let response = "### Re: operator prompt — gpt-5\n\nWritten in the fresh epoch.";
        let write = add_response_cell_for_file(&doc, None, response, None, "test")
            .unwrap()
            .expect("editor-attached response add should use the relay");
        assert!(write.applied);
        assert!(
            pull_replica_updates_for_file(&doc, identity)
                .unwrap()
                .is_none(),
            "a member still holding the retired history must never be handed a fresh-epoch delta"
        );
        let log = std::fs::read_to_string(&ops_log).unwrap();
        assert!(
            log.contains("reason=lineage_retired recovery=reregister"),
            "the refusal names its cause"
        );

        // The editor shows the canonical (its projection settles the queued
        // write), so only the retired history can make the registration unsafe.
        let canonical = with_existing_hub(&doc, |hub| hub.canonical_text())
            .unwrap()
            .unwrap();
        observe_replica_projection_for_file(
            &doc,
            identity,
            &agent_doc_hash::content_hash(&canonical),
        )
        .unwrap();
        let registration =
            register_replica_for_file_incremental(&doc, identity, Some(&retired_frontier))
                .unwrap()
                .expect("the same editor re-registers");
        assert_eq!(registration.client_id, client_id);
        assert!(
            !registration.incremental,
            "a retired frontier is never answered with a delta onto the retired history"
        );
        let renewed = agent_doc_merge::crdt_sync::ReplicaState::from_encoded(
            registration.client_id,
            &registration.bootstrap,
        )
        .unwrap();
        assert_eq!(renewed.text(), canonical);
        assert!(renewed.text().contains("Written in the fresh epoch."));
        let pull = pull_replica_updates_for_file(&doc, identity)
            .unwrap()
            .expect("a renewed member pulls normally");
        assert!(pull.delivery.live);
        let log = std::fs::read_to_string(&ops_log).unwrap();
        assert!(log.contains("crdt_replica_register_lineage_renewed"));
    }

    /// `#deliverylineagestamp`: every delivery names the CRDT history its op ids
    /// belong to, matching the history the registration bootstrapped, and a
    /// registration that names another history for its retained frontier is
    /// never answered with an incremental delta against that frontier.
    #[test]
    fn deliveries_carry_the_registered_history_and_a_foreign_retained_history_bootstraps_in_full() {
        let (dir, doc) = temp_doc("delivery-lineage-stamp.md");
        let ops_log = dir.path().join(".agent-doc/logs/ops.log");
        std::fs::write(
            &doc,
            "---\nagent_doc_format: template\n---\n\n<!-- agent:exchange patch=append -->\n❯ operator prompt\n<!-- agent:boundary:abc -->\n<!-- /agent:exchange -->\n",
        )
        .unwrap();
        seed_live_reliable_sync_open(&doc.display().to_string());
        let identity = "intellij:delivery-lineage-stamp";
        let registration = register_replica_for_file_incremental(&doc, identity, None)
            .unwrap()
            .expect("live editor should register with the relay");
        let hub_history = with_existing_hub(&doc, |hub| hub.history_lineage().to_string())
            .unwrap()
            .unwrap();
        assert_eq!(registration.history_lineage, hub_history);

        let response = "### Re: operator prompt — gpt-5\n\nStamped.";
        add_response_cell_for_file(&doc, None, response, None, "test")
            .unwrap()
            .expect("editor-attached response add should use the relay");
        let pull = pull_replica_updates_for_file(&doc, identity)
            .unwrap()
            .expect("the registered member pulls");
        assert!(
            !pull.updates.is_empty(),
            "the write was queued for the editor"
        );
        assert_eq!(pull.history_lineage, registration.history_lineage);
        assert!(
            pull.updates
                .iter()
                .all(|update| update.history_lineage == registration.history_lineage),
            "each queued update is stamped with the history it was encoded in"
        );

        let native = agent_doc_merge::crdt_sync::ReplicaState::from_encoded(
            registration.client_id,
            &registration.bootstrap,
        )
        .unwrap();
        for update in &pull.updates {
            native.apply_update_verified(&update.update).unwrap();
        }
        let canonical = with_existing_hub(&doc, |hub| hub.canonical_text())
            .unwrap()
            .unwrap();
        assert_eq!(native.text(), canonical);
        observe_replica_projection_for_file(
            &doc,
            identity,
            &agent_doc_hash::content_hash(&canonical),
        )
        .unwrap();
        let frontier = native.state_vector();

        let same_history = register_replica_for_file_with_retained_history(
            &doc,
            identity,
            Some(&frontier),
            Some(&registration.history_lineage),
            None,
            false,
            None,
            false,
        )
        .unwrap()
        .expect("the same editor re-registers");
        assert!(
            same_history.incremental,
            "a retained frontier in the hub's own history keeps the incremental bootstrap"
        );
        assert_eq!(same_history.canonical_covers_retained_frontier, Some(true));

        let foreign = register_replica_for_file_with_retained_history(
            &doc,
            identity,
            Some(&frontier),
            Some("another-history"),
            None,
            false,
            None,
            false,
        )
        .unwrap()
        .expect("the editor re-registers");
        assert!(
            !foreign.incremental,
            "a frontier counted in another history is never answered with a delta"
        );
        assert_eq!(
            foreign.canonical_covers_retained_frontier, None,
            "coverage of a foreign frontier proves nothing"
        );
        assert!(foreign.canonical_projection_retained);
        assert_eq!(foreign.history_lineage, hub_history);
        let full = agent_doc_merge::crdt_sync::ReplicaState::from_encoded(
            foreign.client_id,
            &foreign.bootstrap,
        )
        .unwrap();
        assert_eq!(full.text(), canonical);
        let log = std::fs::read_to_string(&ops_log).unwrap();
        assert!(log.contains("crdt_replica_register_history_lineage_mismatch"));
        assert!(log.contains("retained_history_lineage=another-history"));
    }

    #[test]
    fn durable_response_cell_barrier_does_not_wait_for_outbound_projection_receipt() {
        let (_dir, doc) = temp_doc("durable-response-cell.md");
        std::fs::write(
            &doc,
            "---\nagent_doc_format: template\n---\n\n<!-- agent:exchange patch=append -->\n❯ operator prompt\n<!-- agent:boundary:abc -->\n<!-- /agent:exchange -->\n",
        )
        .unwrap();
        let file_str = doc.display().to_string();
        seed_live_reliable_sync_open(&file_str);
        let identity = "intellij:durable-response-cell";
        register_replica_for_file(&doc, identity)
            .unwrap()
            .expect("live editor should register with the relay");

        let response = "### Re: operator prompt — gpt-5\n\nDone.";
        let first = add_response_cell_for_file(&doc, None, response, None, "test")
            .unwrap()
            .expect("editor-attached response add should use the relay");
        assert!(first.applied);
        assert_eq!(first.live_editors, 1);
        assert_eq!(first.targets, 1);
        assert!(!first.delivery_converged);
        assert!(first.content.contains(response));

        assert!(
            commit_barrier_for_file_with_authority(&doc, CrdtAuthority::MultiReplica),
            "the barrier owns only the inbound editor-to-canonical cut"
        );
        assert!(
            commit_barrier_for_durable_response_cell(&doc),
            "durable intent must not make an outbound editor receipt transition authority"
        );

        let pull = pull_replica_updates_for_file(&doc, identity)
            .unwrap()
            .expect("live editor should receive the response delivery");
        assert!(!pull.updates.is_empty());
        for update in pull.updates {
            assert_eq!(
                observe_replica_projection_for_file(&doc, identity, &update.expected_content_hash,)
                    .unwrap(),
                Some(true),
            );
        }
        assert!(
            commit_barrier_for_durable_response_cell(&doc),
            "folding the receipt remains idempotent and does not change barrier authority"
        );

        assert!(
            agent_doc_snapshot_io::load_crdt_recovery_projection(&doc)
                .unwrap()
                .is_none(),
            "response delivery must not materialize a CRDT recovery sidecar"
        );
        let document_hash = agent_doc_fs::document_state_hash(&doc).unwrap();
        assert!(evict_hub_keeping_projection_for_test(&document_hash));
        with_hub(&doc, |hub| assert!(hub.canonical_text().contains(response))).unwrap();

        let replay = add_response_cell_for_file(&doc, None, response, None, "test-replay")
            .unwrap()
            .expect("replay should still use the relay");
        assert!(!replay.applied);
        assert_eq!(replay.cell_id, first.cell_id);
        assert_eq!(replay.content, first.content);
    }

    #[test]
    fn canonical_replica_projection_clears_transport_health_episode() {
        let (dir, doc) = temp_doc("projection-recovers-health.md");
        let original = std::fs::read_to_string(&doc).unwrap();
        let file_str = doc.display().to_string();
        seed_live_reliable_sync_open(&file_str);
        let identity = "intellij:projection-recovers-health";
        register_replica_for_file(&doc, identity)
            .unwrap()
            .expect("live editor should register with the relay");

        let updated = format!("{original}\ncanonical response\n");
        apply_cp_write_for_file(&doc, &original, &updated, "test_projection_health_recovery")
            .unwrap()
            .expect("canonical write should use the live relay");
        let pull = pull_replica_updates_for_file(&doc, identity)
            .unwrap()
            .expect("registered editor should receive the canonical response");

        for attempt in 0..2 {
            agent_doc_editor_transport_health_io::record_failure(
                dir.path(),
                &doc,
                Some(&format!("upgrade-{attempt}")),
                "crdt_replica_notify",
                agent_doc_ipc_protocol::SocketDeliveryFailure::Rejected,
                |count| count >= agent_doc_ipc_protocol::EDITOR_TRANSPORT_DEGRADE_FAILURE_THRESHOLD,
            )
            .unwrap();
        }
        let conn = agent_doc_sqlite::state_store::open_state_db(dir.path()).unwrap();
        let document_hash = agent_doc_fs::document_state_hash(&doc).unwrap();
        assert!(
            agent_doc_sqlite::state_store::load_editor_transport_health_from_db(
                &conn,
                &document_hash,
            )
            .unwrap()
            .is_some(),
            "precondition: the upgrade refusals opened a health episode"
        );

        let mut projected = false;
        for update in pull.updates {
            projected |=
                observe_replica_projection_for_file(&doc, identity, &update.expected_content_hash)
                    .unwrap()
                    .unwrap_or(false);
        }
        assert!(projected, "the editor must prove the canonical projection");
        assert!(
            agent_doc_sqlite::state_store::load_editor_transport_health_from_db(
                &conn,
                &document_hash,
            )
            .unwrap()
            .is_none(),
            "canonical reprojection must recover degradation, recycle and refusal votes"
        );
    }

    #[test]
    fn response_cell_repairs_duplicate_review_close_on_live_canonical_cut() {
        let (_dir, doc) = temp_doc("duplicate-review-close.md");
        let live_cut = concat!(
            "---\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ operator prompt\n",
            "<!-- agent:boundary:current -->\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue -->\n",
            "- [#operator-added] keep the row typed during this turn\n",
            "<!-- /agent:queue -->\n\n",
            "<!-- agent:review -->\n",
            "- [x] reviewed\n",
            "<!-- /agent:review -->\n",
            "<!-- /agent:review -->\n",
        );
        std::fs::write(&doc, live_cut).unwrap();
        let mut hub = RelayHub::from_text(CANONICAL_CLIENT_ID, live_cut);
        let response = "### Re: operator prompt — gpt-5\n\nDone once.";

        let first = apply_response_cell_on_hub(
            &mut hub,
            &doc,
            CrdtAuthority::GitAuthoritative,
            None,
            response,
            None,
        )
        .expect("response transaction should repair binary scaffolding before parsing");

        assert!(first.applied);
        assert_eq!(first.content.matches("<!-- /agent:review -->").count(), 1);
        assert!(first.content.contains("[#operator-added]"));
        assert!(!first.content.contains("operator-deleted"));
        assert_eq!(first.content.matches(response).count(), 1);
        assert!(agent_doc_element::element::structural_corruption_reason(&first.content).is_none());

        let replay = apply_response_cell_on_hub(
            &mut hub,
            &doc,
            CrdtAuthority::GitAuthoritative,
            None,
            response,
            None,
        )
        .expect("exact replay should remain idempotent after repair");
        assert!(!replay.applied);
        assert_eq!(replay.content, first.content);
    }

    /// `#agentrecap`: the recap lands in the response's own canonical cut, in a
    /// document that predates the component too. An exact replay changes nothing,
    /// and a recap arriving for an already-landed response still lands.
    #[test]
    fn response_cell_relay_lands_the_recap_in_the_same_cut() {
        let (_dir, doc) = temp_doc("response-cell-recap.md");
        let live_cut = concat!(
            "---\nagent_doc_format: template\n---\n\n",
            "## Status <!-- agent:status patch=replace -->\n<!-- /agent:status -->\n\n",
            "## Exchange <!-- agent:exchange patch=append -->\n",
            "❯ operator prompt\n",
            "<!-- /agent:exchange -->\n",
        );
        std::fs::write(&doc, live_cut).unwrap();
        let mut hub = RelayHub::from_text(CANONICAL_CLIENT_ID, live_cut);
        let response = "### Re: operator prompt — gpt-5\n\nDone once.";
        let land = |hub: &mut RelayHub, recap| {
            apply_response_cell_on_hub(
                hub,
                &doc,
                CrdtAuthority::GitAuthoritative,
                None,
                response,
                recap,
            )
            .expect("recap-bearing response should land")
        };

        let first = land(&mut hub, Some("Committed, nothing to read.\n"));
        assert!(first.applied);
        assert_eq!(first.content.matches(response).count(), 1);
        assert!(first.content.contains(concat!(
            "## Recap <!-- agent:recap patch=replace -->\n",
            "Committed, nothing to read.\n",
            "<!-- /agent:recap -->\n",
        )));
        assert_eq!(hub.canonical_text(), first.content);

        let replay = land(&mut hub, Some("Committed, nothing to read.\n"));
        assert!(!replay.applied);
        assert_eq!(replay.content, first.content);

        let revised = land(&mut hub, Some("Revised recap.\n"));
        assert!(revised.applied);
        assert!(revised.content.contains("Revised recap.\n"));
        assert!(revised.content.contains("Committed, nothing to read."));
        let current = revised.content.find("Revised recap.").unwrap();
        let previous = revised.content.find("Committed, nothing to read.").unwrap();
        assert!(
            previous < current,
            "recap-current must be under recap-previous:\n{}",
            revised.content
        );
        assert_eq!(hub.canonical_text(), revised.content);

        let settled = agent_doc_element::recap::settle_recap_in_document(&revised.content).unwrap();
        assert!(settled.contains("Revised recap.\n"));
        assert!(!settled.contains("Committed, nothing to read."));
    }

    #[test]
    fn response_cell_relay_supersedes_restored_uncommitted_tail() {
        let (_dir, doc) = temp_doc("supersede-response-cell.md");
        let committed = concat!(
            "---\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ operator prompt\n\n",
            "### Re: committed — gpt-5 (HEAD)\n\nCommitted.\n",
            "<!-- agent:boundary:old -->\n",
            "<!-- /agent:exchange -->\n",
        );
        let current = committed.replace(
            "<!-- agent:boundary:old -->",
            concat!(
                "### Re: stale retry one — gpt-5\n\nStale one.\n\n",
                "❯ follow-up typed while delivery recovers\n\n",
                "### Re: stale retry two — gpt-5\n\nStale two.\n",
                "<!-- agent:boundary:new -->",
            ),
        );
        std::fs::write(&doc, &current).unwrap();
        let file_str = doc.display().to_string();
        seed_live_reliable_sync_open(&file_str);
        register_replica_for_file(&doc, "intellij:supersede-response-cell")
            .unwrap()
            .expect("live editor should register with the relay");

        let latest = "### Re: latest retry — gpt-5\n\nLatest.";
        let write =
            add_response_cell_for_file(&doc, Some(committed), latest, None, "test-supersede")
                .unwrap()
                .expect("editor-attached response add should use the relay");

        assert!(write.applied);
        assert!(write.content.contains("Committed."));
        assert!(!write.content.contains("Stale one."));
        assert!(!write.content.contains("Stale two."));
        assert!(
            write
                .content
                .contains("follow-up typed while delivery recovers")
        );
        assert!(write.content.contains("Latest."));
        assert_eq!(write.content.matches(latest).count(), 1);
        assert_eq!(write.content.matches("agent:boundary:").count(), 1);

        let replay = add_response_cell_for_file(
            &doc,
            Some(committed),
            latest,
            None,
            "test-supersede-replay",
        )
        .unwrap()
        .expect("exact replay should still use the relay");
        assert!(!replay.applied);
        assert_eq!(replay.cell_id, write.cell_id);
        assert_eq!(replay.content, write.content);
        assert_eq!(replay.content.matches(latest).count(), 1);
        assert_eq!(replay.content.matches("agent:boundary:").count(), 1);
    }

    /// `#completioncellslost`: the closeout seam that dropped the
    /// 2026-11-05 cells. `queue report-complete` projected attested completion
    /// cells into the live canonical after HEAD; the coordinator's final
    /// response then reached the relay with HEAD as `committed_content`, and
    /// the uncommitted-tail supersession deleted every cell. The cells must
    /// survive the response add while the stale checkpoint is still replaced.
    #[test]
    fn response_cell_relay_keeps_completion_cells_accepted_after_head() {
        let (_dir, doc) = temp_doc("completion-cells-survive-closeout.md");
        let committed = concat!(
            "---\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ operator prompt\n\n",
            "### Re: committed — gpt-5 (HEAD)\n\nCommitted.\n",
            "<!-- agent:boundary:old -->\n",
            "<!-- /agent:exchange -->\n",
        );
        let cells = [
            ("subagent:atomicstrike", "do [#atomicstrikeresponse]", "k1"),
            ("subagent:queueskip", "do [#queueskipsubagents]", "k2"),
            ("subagent:answerack", "do [#answerack]", "k3"),
        ]
        .map(|(owner, item, key)| {
            agent_doc_document::subagent_completion::cell_with_response(
                owner,
                item,
                key,
                &format!("{owner} finished {item}; make check green."),
            )
            .unwrap()
        });
        let current = committed.replace(
            "<!-- agent:boundary:old -->",
            &format!(
                "{}\n\n### Re: stale checkpoint — gpt-5\n\nStale.\n\n{}\n\n{}\n<!-- agent:boundary:new -->",
                cells[0], cells[1], cells[2]
            ),
        );
        std::fs::write(&doc, &current).unwrap();
        let file_str = doc.display().to_string();
        seed_live_reliable_sync_open(&file_str);
        register_replica_for_file(&doc, "intellij:completion-cells-survive")
            .unwrap()
            .expect("live editor should register with the relay");

        let latest = "### Re: wave integrated — gpt-5\n\nIntegrated.";
        let write =
            add_response_cell_for_file(&doc, Some(committed), latest, None, "test-closeout")
                .unwrap()
                .expect("editor-attached response add should use the relay");

        assert!(write.applied);
        assert!(!write.content.contains("Stale."));
        assert_eq!(write.content.matches(latest).count(), 1);
        for cell in &cells {
            assert_eq!(
                write.content.matches(cell.as_str()).count(),
                1,
                "accepted completion cell dropped by the closeout:\n{}",
                write.content
            );
        }
        assert_eq!(
            agent_doc_document::subagent_completion::completion_evidence(&write.content).len(),
            cells.len()
        );

        let replay =
            add_response_cell_for_file(&doc, Some(committed), latest, None, "test-closeout-replay")
                .unwrap()
                .expect("exact replay should still use the relay");
        assert!(!replay.applied);
        assert_eq!(replay.content, write.content);
    }

    #[test]
    fn register_replica_seeds_fresh_hub_from_current_document_text() {
        let (_dir, doc) = temp_doc("seed-register.md");
        let file_str = doc.display().to_string();
        seed_live_reliable_sync_open(&file_str);
        let on_disk = std::fs::read_to_string(&doc).unwrap();

        let (client_id, bootstrap) = register_replica_for_file(&doc, "intellij:seed")
            .unwrap()
            .expect("editor-attached register should return a bootstrap");
        let replica =
            agent_doc_merge::crdt_sync::ReplicaState::from_encoded(client_id, &bootstrap).unwrap();
        assert_eq!(
            replica.text(),
            on_disk,
            "a first live editor must not attach to an empty canonical replica"
        );
        with_hub(&doc, |hub| {
            assert_eq!(hub.canonical_text(), on_disk);
            assert_eq!(hub.member_text(client_id).unwrap(), on_disk);
        })
        .unwrap();
    }

    #[test]
    fn live_relay_identity_follows_a_filesystem_path_transition() {
        let (dir, old_doc) = temp_doc("mary-elle-zellerbach.md");
        let old_hash = agent_doc_fs::document_state_hash(&old_doc).unwrap();
        seed_live_reliable_sync_open(&old_doc.display().to_string());
        let identity = "intellij:rename-live-replica";
        register_replica_for_file(&old_doc, identity)
            .unwrap()
            .expect("live editor should register before rename");
        let expected = std::fs::read_to_string(&old_doc).unwrap();

        let new_doc = dir.path().join("mary-ellen-zellerbach.md");
        std::fs::rename(&old_doc, &new_doc).unwrap();
        let new_hash = agent_doc_fs::document_state_hash(&new_doc).unwrap();
        seed_live_reliable_sync_open(&new_doc.display().to_string());

        let report = rekey_live_document_path(&old_doc, &new_doc).unwrap();

        assert_eq!(
            report,
            LiveDocumentPathRekeyReport {
                hub_moved: true,
                replica_identities_moved: 1,
                embedded_route_moved: true,
            },
        );
        assert!(
            !hub_is_allocated(&old_hash),
            "the removed path must not retain a second canonical head",
        );
        assert!(hub_is_allocated(&new_hash));
        assert!(embedded_relay_route_is_registered_for_file(&new_doc));
        let current =
            current_text_for_file_with_authority(&new_doc, CrdtAuthority::MultiReplica).unwrap();
        match current {
            CurrentText::Current {
                text,
                live_editors,
                delivery_converged,
                ..
            } => {
                assert_eq!(text, expected);
                assert_eq!(live_editors, 1);
                assert!(delivery_converged);
            }
            other => panic!("moved relay must remain current, got {other:?}"),
        }
        assert!(
            pull_replica_updates_for_file(&new_doc, identity)
                .unwrap()
                .is_some(),
            "the existing editor identity must remain routable through the new path",
        );
    }

    #[test]
    fn live_editor_registration_bootstraps_detached_authority_without_open_fact_race() {
        let (_dir, doc) = temp_doc("editor-register-first.md");
        let editor_pid = 424_242;

        let generic = register_replica_for_file_incremental_with_liveness(
            &doc,
            "generic:must-remain-detached",
            None,
            false,
            None,
            |_| true,
        )
        .unwrap();
        assert!(
            generic.is_none(),
            "a generic replica must not allocate a hub for detached authority"
        );
        assert!(!hub_is_allocated(
            &agent_doc_fs::document_state_hash(&doc).unwrap()
        ));

        let editor = register_replica_for_file_incremental_with_liveness(
            &doc,
            "intellij-424242:/tmp/editor-register-first.md",
            None,
            false,
            Some(editor_pid),
            |pid| pid == editor_pid,
        )
        .unwrap()
        .expect("the live process-scoped editor claim should bootstrap its document model");

        assert_ne!(editor.client_id, 0);
        assert!(
            crdt_authority_for_file(&doc).editor_attached(),
            "the allocated routed hub must keep subsequent compact/write authority editor-owned"
        );
    }

    #[test]
    fn dead_editor_registration_cannot_bootstrap_detached_authority() {
        let (_dir, doc) = temp_doc("dead-editor-register.md");
        let registration = register_replica_for_file_incremental_with_liveness(
            &doc,
            "intellij-999999:/tmp/dead-editor-register.md",
            None,
            false,
            Some(999_999),
            |_| false,
        )
        .unwrap();

        assert!(registration.is_none());
        assert!(!hub_is_allocated(
            &agent_doc_fs::document_state_hash(&doc).unwrap()
        ));
    }

    /// `#registeridentitypid` — the 2026-08-11 fleet-wide refusal.
    ///
    /// An IDE running a plugin generation older than the explicit `editor_pid`
    /// field sends no PID, so its live registration was refused as
    /// `detached_authority` on every retry for every document. The PID was in the
    /// identity the whole time.
    #[test]
    fn identity_derived_pid_bootstraps_a_registration_that_carries_no_explicit_pid() {
        let (_dir, doc) = temp_doc("identity-pid-register.md");
        let editor_pid = 515_151;

        let registration = register_replica_for_file_incremental_with_liveness(
            &doc,
            &format!("jetbrains-{editor_pid}-abc:/tmp/identity-pid-register.md"),
            None,
            false,
            // Exactly what the older generation sends: nothing.
            None,
            |pid| pid == editor_pid,
        );
        // Resolution happens at the controller seam, so the relay still refuses a
        // bare `None`; the seam is what must supply the derived PID.
        assert!(registration.unwrap().is_none());

        let resolved = editor_process_id_from_identity(&format!(
            "jetbrains-{editor_pid}-abc:/tmp/identity-pid-register.md"
        ));
        assert_eq!(resolved, Some(editor_pid));

        let registration = register_replica_for_file_incremental_with_liveness(
            &doc,
            &format!("jetbrains-{editor_pid}-abc:/tmp/identity-pid-register.md"),
            None,
            false,
            resolved,
            |pid| pid == editor_pid,
        )
        .unwrap()
        .expect("a live editor named only by its identity must still bootstrap");
        assert_ne!(registration.client_id, 0);
        assert!(crdt_authority_for_file(&doc).editor_attached());
    }

    /// The negative controls that keep the fallback from being a hole: a DEAD
    /// identity-named editor still cannot bootstrap, and a headless identity
    /// resolves to no PID at all and stays fail-closed.
    #[test]
    fn identity_derived_pid_stays_fail_closed_for_dead_and_headless_replicas() {
        let (_dir, doc) = temp_doc("identity-pid-fail-closed.md");
        let identity = "jetbrains-777777-def:/tmp/identity-pid-fail-closed.md";

        let registration = register_replica_for_file_incremental_with_liveness(
            &doc,
            identity,
            None,
            false,
            editor_process_id_from_identity(identity),
            |_| false,
        )
        .unwrap();
        assert!(
            registration.is_none(),
            "a dead editor must not bootstrap just because its identity names a pid"
        );

        assert_eq!(
            editor_process_id_from_identity("generic:headless-replica"),
            None,
            "a headless identity names no editor and must resolve to no pid"
        );
    }

    #[test]
    fn replacement_registration_returns_only_the_canonical_delta_from_retained_state() {
        let (_dir, doc) = temp_doc("incremental-register.md");
        let file_str = doc.display().to_string();
        seed_live_reliable_sync_open(&file_str);
        let original = std::fs::read_to_string(&doc).unwrap();

        let (old_client_id, original_bootstrap) =
            register_replica_for_file(&doc, "intellij:incremental-old")
                .unwrap()
                .expect("initial editor should receive the full bootstrap");
        let original_replica = agent_doc_merge::crdt_sync::ReplicaState::from_encoded(
            old_client_id,
            &original_bootstrap,
        )
        .unwrap();
        let retained_state = original_replica.encode_state();
        let retained_state_vector = original_replica.state_vector();

        let updated = format!("{original}\ncanonical suffix after controller reload\n");
        apply_cp_write_for_file(&doc, &original, &updated, "test_incremental_register")
            .unwrap()
            .expect("canonical write should use the live relay");
        let pull = pull_replica_updates_for_file(&doc, "intellij:incremental-old")
            .unwrap()
            .expect("old editor should receive the canonical suffix");
        for update in pull.updates {
            assert_eq!(
                observe_replica_projection_for_file(
                    &doc,
                    "intellij:incremental-old",
                    &update.expected_content_hash,
                )
                .unwrap(),
                Some(true),
            );
        }

        let registration = register_replica_for_file_incremental(
            &doc,
            "intellij:incremental-new",
            Some(&retained_state_vector),
        )
        .unwrap()
        .expect("replacement editor should receive an incremental registration");
        assert!(
            registration.incremental,
            "a valid retained frontier must not receive another full bootstrap"
        );
        assert_eq!(registration.canonical_covers_retained_frontier, Some(true));

        let resumed = agent_doc_merge::crdt_sync::ReplicaState::from_encoded(
            registration.client_id,
            &retained_state,
        )
        .unwrap();
        resumed.apply_update(&registration.bootstrap).unwrap();
        assert_eq!(resumed.text(), updated);
        assert_eq!(
            resumed.state_vector(),
            registration.canonical_state_vector,
            "the returned delta and frontier must describe the same canonical cut"
        );
    }

    #[test]
    fn replacement_registration_preserves_unsettled_canonical_projection_receipt() {
        let (_dir, doc) = temp_doc("retained-register.md");
        let file_str = doc.display().to_string();
        seed_live_reliable_sync_open(&file_str);
        let original = std::fs::read_to_string(&doc).unwrap();
        let base_identity = "intellij:retained-register";

        let (old_client_id, original_bootstrap) = register_replica_for_file(&doc, base_identity)
            .unwrap()
            .expect("initial editor should receive the full bootstrap");
        let original_replica = agent_doc_merge::crdt_sync::ReplicaState::from_encoded(
            old_client_id,
            &original_bootstrap,
        )
        .unwrap();
        let updated = format!("{original}\ncontroller response awaiting visibility\n");
        apply_cp_write_for_file(&doc, &original, &updated, "test_retained_register")
            .unwrap()
            .expect("canonical write should use the live relay");

        let replacement_identity = "intellij:retained-register:refresh-1";
        let registration = register_replica_for_file_incremental(
            &doc,
            replacement_identity,
            Some(&original_replica.state_vector()),
        )
        .unwrap()
        .expect("replacement editor should receive a safe canonical bootstrap");
        assert!(!registration.incremental);
        assert!(registration.canonical_projection_retained);
        assert_eq!(registration.canonical_covers_retained_frontier, Some(true));
        let replacement = agent_doc_merge::crdt_sync::ReplicaState::from_encoded(
            registration.client_id,
            &registration.bootstrap,
        )
        .unwrap();
        assert_eq!(replacement.text(), updated);

        let pull = pull_replica_updates_for_file(&doc, replacement_identity)
            .unwrap()
            .expect("replacement identity should own the visible receipt");
        assert_eq!(pull.updates.len(), 1);
        let receipt = &pull.updates[0];
        assert!(receipt.patch_id.starts_with("crdt-bootstrap:"));
        assert_eq!(
            receipt.expected_content_hash,
            registration.canonical_content_hash
        );
        assert_eq!(
            observe_replica_projection_for_file(
                &doc,
                replacement_identity,
                &receipt.expected_content_hash,
            )
            .unwrap(),
            Some(true),
        );
    }

    #[test]
    fn fresh_controller_reseeds_from_a_retained_native_replica() {
        let (_dir, doc) = temp_doc("retained-reseed.md");
        let file_str = doc.display().to_string();
        seed_live_reliable_sync_open(&file_str);
        let disk = std::fs::read_to_string(&doc).unwrap();
        let retained_text = format!("{disk}\naccepted only by the retiring controller\n");
        let retained = agent_doc_merge::crdt_sync::ReplicaState::from_text(77, &retained_text);
        let identity = "intellij:retained-reseed";

        let registration =
            register_replica_for_file_incremental(&doc, identity, Some(&retained.state_vector()))
                .unwrap()
                .expect("the retained editor should attach to the fresh controller");

        assert!(
            registration.incremental,
            "a fresh controller must ask the retained native replica for its missing state"
        );
        assert!(registration.bootstrap.is_empty());
        assert!(!registration.canonical_projection_retained);
        assert!(registration.retained_replica_reseed_pending);
        assert_eq!(registration.canonical_covers_retained_frontier, Some(false));
        assert_eq!(
            current_revision_for_file_with_authority(&doc, CrdtAuthority::MultiReplica).unwrap(),
            CurrentRevision::EditorAttachedMissingReplica,
            "the transport-only empty hub must not publish a current revision"
        );
        assert_eq!(
            current_text_for_file_with_authority(&doc, CrdtAuthority::MultiReplica).unwrap(),
            CurrentText::EditorSyncPending,
            "a session start racing retained reseed must wait instead of reading empty text"
        );
        with_hub(&doc, |hub| {
            assert!(hub.retained_replica_reseed_pending());
            assert!(!hub.commit_barrier_ready().unwrap());
        })
        .unwrap();

        let full_retained_delta = retained.diff(&registration.canonical_state_vector).unwrap();
        assert!(
            !full_retained_delta.is_empty(),
            "the returned empty frontier must make the editor publish its retained operations"
        );
        relay_replica_update_for_file(&doc, identity, &full_retained_delta)
            .unwrap()
            .expect("the retained delta should enter the live controller model");
        with_hub(&doc, |hub| {
            assert_eq!(hub.canonical_text(), retained_text);
            assert!(!hub.retained_replica_reseed_pending());
            assert!(hub.commit_barrier_ready().unwrap());
        })
        .unwrap();
    }

    /// `#unsavedcanonicalcarry`: a replacement that registers with no retained
    /// frontier must not rebuild the hub from disk plus a queue re-projection
    /// while the predecessor's canonical is still ahead of that disk.
    #[test]
    fn fresh_controller_without_a_frontier_keeps_an_unsaved_canonical() {
        let (dir, doc) = temp_doc("unsaved-canonical.md");
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let file_str = doc.display().to_string();
        seed_live_reliable_sync_open(&file_str);
        register_replica_for_file(&doc, "intellij:unsaved-canonical")
            .unwrap()
            .expect("the predecessor editor attaches");
        let disk = std::fs::read_to_string(&doc).unwrap();
        let unsaved = format!("{disk}\nunsaved canonical line\n");
        with_hub(&doc, |hub| {
            hub.apply_canonical_replace(&disk, &unsaved).unwrap();
        })
        .unwrap();
        assert!(
            super::unsaved_canonical::record_exists_for_test(&doc),
            "the unsaved cut is recorded before the process is replaced"
        );
        drop_controller_state_for_test(&doc);

        let (_client_id, bootstrap) =
            register_replica_for_file(&doc, "intellij:unsaved-canonical-restart")
                .unwrap()
                .expect("the frontier-less editor attaches to the replacement");
        assert!(
            !bootstrap.is_empty(),
            "the editor bootstraps the carried canonical, not an empty reseed"
        );
        with_hub(&doc, |hub| {
            assert_eq!(hub.canonical_text(), unsaved);
        })
        .unwrap();
        assert!(
            deregister_replica_for_file(&doc, "intellij:unsaved-canonical-restart").unwrap(),
            "the replacement member leaves"
        );
        let document_hash = agent_doc_fs::document_state_hash(&doc).unwrap();
        assert!(
            hub_is_allocated_for_test(&document_hash),
            "an unsaved carried canonical must not be evicted with its last member"
        );
        with_hub(&doc, |hub| {
            assert_eq!(hub.canonical_text(), unsaved);
            assert!(!hub.is_safe_to_evict());
        })
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&doc).unwrap(),
            disk,
            "carrying the canonical does not write disk"
        );
        let ops = ops_log(dir.path());
        assert!(
            ops.contains("crdt_unsaved_canonical_carried")
                && ops.contains("action=seed_carried_canonical"),
            "{ops}"
        );
        drop_controller_state_for_test(&doc);
    }

    /// A retained editor frontier still reseeds from that replica. The carried
    /// cut is not a substitute for it.
    #[test]
    fn retained_frontier_reseed_is_not_replaced_by_the_carried_canonical() {
        let (dir, doc) = temp_doc("unsaved-canonical-frontier.md");
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        seed_live_reliable_sync_open(&doc.display().to_string());
        register_replica_for_file(&doc, "intellij:unsaved-frontier")
            .unwrap()
            .expect("the predecessor editor attaches");
        let disk = std::fs::read_to_string(&doc).unwrap();
        let unsaved = format!("{disk}\nunsaved canonical line\n");
        with_hub(&doc, |hub| {
            hub.apply_canonical_replace(&disk, &unsaved).unwrap();
        })
        .unwrap();
        assert!(super::unsaved_canonical::record_exists_for_test(&doc));
        drop_controller_state_for_test(&doc);

        let retained = agent_doc_merge::crdt_sync::ReplicaState::from_text(77, &disk);
        let registration = register_replica_for_file_incremental(
            &doc,
            "intellij:unsaved-frontier-restart",
            Some(&retained.state_vector()),
        )
        .unwrap()
        .expect("the retained editor attaches");
        assert!(registration.retained_replica_reseed_pending);
        assert!(registration.bootstrap.is_empty());
        with_hub(&doc, |hub| {
            assert!(hub.retained_replica_reseed_pending());
            assert_ne!(hub.canonical_text(), unsaved);
        })
        .unwrap();
        assert!(
            !ops_log(dir.path()).contains("crdt_unsaved_canonical_carried"),
            "a retained frontier must not seed the carried cut"
        );
        assert!(super::unsaved_canonical::record_exists_for_test(&doc));
        drop_controller_state_for_test(&doc);
    }

    /// Disk that is no longer the recorded baseline is not overwritten by the
    /// carried cut. The record stays so the bytes are not thrown away.
    #[test]
    fn moved_disk_is_not_replaced_by_the_carried_canonical() {
        let (dir, doc) = temp_doc("unsaved-canonical-moved.md");
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        seed_live_reliable_sync_open(&doc.display().to_string());
        register_replica_for_file(&doc, "intellij:unsaved-moved")
            .unwrap()
            .expect("the predecessor editor attaches");
        let disk = std::fs::read_to_string(&doc).unwrap();
        let unsaved = format!("{disk}\nunsaved canonical line\n");
        with_hub(&doc, |hub| {
            hub.apply_canonical_replace(&disk, &unsaved).unwrap();
        })
        .unwrap();
        let moved = format!("{disk}\nmoved on disk\n");
        std::fs::write(&doc, &moved).unwrap();
        drop_controller_state_for_test(&doc);

        register_replica_for_file(&doc, "intellij:unsaved-moved-restart")
            .unwrap()
            .expect("the frontier-less editor attaches");
        with_hub(&doc, |hub| {
            assert_eq!(hub.canonical_text(), moved);
        })
        .unwrap();
        assert!(super::unsaved_canonical::record_exists_for_test(&doc));
        let ops = ops_log(dir.path());
        assert!(
            ops.contains("crdt_unsaved_canonical_disk_moved") && ops.contains("action=seed_disk"),
            "{ops}"
        );
        drop_controller_state_for_test(&doc);
    }

    /// Commit `text` as `doc` on top of the repository [`git_commit_document`]
    /// created.
    fn git_commit_next_revision(dir: &Path, doc: &Path, text: &str, message: &str) {
        std::fs::write(doc, text).unwrap();
        let name = doc.file_name().unwrap().to_str().unwrap();
        for args in [
            vec!["add", name],
            vec![
                "-c",
                "user.name=agent-doc-test",
                "-c",
                "user.email=agent-doc-test@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-qm",
                message,
            ],
        ] {
            let status = std::process::Command::new("git")
                .current_dir(dir)
                .args(&args)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        }
    }

    #[test]
    fn controllerrecyclelost_reseed_history_classification() {
        let v1 = "# doc\n\nv1\n";
        let v2 = "# doc\n\nv1\n\n### Re: committed response\n";
        assert_eq!(
            classify_reseed_committed_history(v2, [Some(v2), Some(v1)]),
            ReseedCommittedHistory::Current
        );
        assert_eq!(
            classify_reseed_committed_history(v1, std::iter::empty()),
            ReseedCommittedHistory::Current,
            "no committed history: nothing to roll forward to"
        );
        assert_eq!(
            classify_reseed_committed_history(v1, [Some(v2), None, Some(v1)]),
            ReseedCommittedHistory::OlderCommittedRevision {
                committed: v2.to_string(),
                depth: 2
            }
        );
        assert_eq!(
            classify_reseed_committed_history(
                "# doc\n\nv1\noperator typing\n",
                [Some(v2), Some(v1)]
            ),
            ReseedCommittedHistory::Unproven,
            "editor-only text is never rolled over"
        );
        assert_eq!(
            classify_reseed_committed_history(v1, [None, Some(v1)]),
            ReseedCommittedHistory::Current,
            "a document absent at HEAD is not a newer committed text"
        );
    }

    /// `#controllerrecyclelost` (2026-11-04, `src/haiven-dev/tasks/sdk/sdk-dev.md`):
    /// the JetBrains replica refused every attach and stayed at the 06:47
    /// revision while the 06:52 response was committed. Every fresh controller
    /// reseeded from that replica and so hydrated a canonical without the
    /// committed response. The reseed that settles on an older committed
    /// revision must roll the canonical forward to the newest committed text,
    /// and deliver that to the editor as an ordinary canonical delta.
    #[test]
    fn controllerrecyclelost_fresh_controller_reseed_hydrates_the_newest_committed_text() {
        let (dir, doc) = temp_doc("recycle-lost.md");
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let older =
            "# recycle-lost.md\n\n<!-- agent:exchange -->\nprompt\n<!-- /agent:exchange -->\n";
        let committed = "# recycle-lost.md\n\n<!-- agent:exchange -->\nprompt\n\n### Re: committed response\n\nBody.\n<!-- /agent:exchange -->\n";
        git_commit_document(dir.path(), &doc, older);
        git_commit_next_revision(
            dir.path(),
            &doc,
            committed,
            "agent-doc(recycle-lost): response",
        );
        // The 12:19 commit came from the snapshot: disk kept the older bytes.
        std::fs::write(&doc, older).unwrap();
        forget_controller_relay_state_for_test(&doc);
        seed_live_reliable_sync_open(&doc.display().to_string());

        // The editor's retained native replica never accepted the response.
        let retained = agent_doc_merge::crdt_sync::ReplicaState::from_text(91, older);
        let identity = "intellij:recycle-lost";
        let registration =
            register_replica_for_file_incremental(&doc, identity, Some(&retained.state_vector()))
                .unwrap()
                .expect("the retained editor attaches to the fresh controller");
        assert!(registration.retained_replica_reseed_pending);
        let delta = retained.diff(&registration.canonical_state_vector).unwrap();
        relay_replica_update_for_file(&doc, identity, &delta)
            .unwrap()
            .expect("the retained delta enters the fresh controller");

        with_hub(&doc, |hub| {
            assert!(!hub.retained_replica_reseed_pending());
            assert_eq!(
                hub.canonical_text(),
                committed,
                "the canonical hydrates from the newest committed text, not the older replica"
            );
        })
        .unwrap();
        // The editor receives the roll-forward as a canonical delta.
        let pull = pull_replica_updates_for_file(&doc, identity)
            .unwrap()
            .expect("the retained editor owns the roll-forward delivery");
        for update in &pull.updates {
            retained.apply_update(&update.update).unwrap();
        }
        assert_eq!(retained.text(), committed);
        let ops = ops_log(dir.path());
        assert!(
            ops.contains("crdt_reseed_committed_history_rolled_forward") && ops.contains("depth=1"),
            "{ops}"
        );
        assert_eq!(
            std::fs::read_to_string(&doc).unwrap(),
            older,
            "hydration writes nothing to disk"
        );
    }

    /// The other half: a reseed whose text matches no committed revision may
    /// hold operator typing, so it stays the canonical byte-for-byte.
    #[test]
    fn controllerrecyclelost_reseed_with_editor_only_text_stays_authoritative() {
        let (dir, doc) = temp_doc("recycle-typed.md");
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let older = "# recycle-typed.md\n\nbody\n";
        let committed = "# recycle-typed.md\n\nbody\n\ncommitted response\n";
        git_commit_document(dir.path(), &doc, older);
        git_commit_next_revision(
            dir.path(),
            &doc,
            committed,
            "agent-doc(recycle-typed): response",
        );
        forget_controller_relay_state_for_test(&doc);
        seed_live_reliable_sync_open(&doc.display().to_string());

        let typed = format!("{older}operator typing not yet committed\n");
        let retained = agent_doc_merge::crdt_sync::ReplicaState::from_text(92, &typed);
        let identity = "intellij:recycle-typed";
        let registration =
            register_replica_for_file_incremental(&doc, identity, Some(&retained.state_vector()))
                .unwrap()
                .expect("the retained editor attaches to the fresh controller");
        let delta = retained.diff(&registration.canonical_state_vector).unwrap();
        relay_replica_update_for_file(&doc, identity, &delta)
            .unwrap()
            .expect("the retained delta enters the fresh controller");

        with_hub(&doc, |hub| assert_eq!(hub.canonical_text(), typed)).unwrap();
        let ops = ops_log(dir.path());
        assert!(
            ops.contains("crdt_reseed_committed_history_unproven"),
            "{ops}"
        );
        assert!(
            !ops.contains("crdt_reseed_committed_history_rolled_forward"),
            "{ops}"
        );
    }

    /// Test-only eviction: drop the live hub but keep its retained projection,
    /// exactly as [`evict_hub_if_safe`] retains it.
    fn evict_hub_keeping_projection_for_test(hash: &str) -> bool {
        let removed = hub_registry().lock().remove(hash);
        if let Some(handle) = &removed {
            retained_canonical_projections()
                .retain(hash, handle.lock().retained_canonical_projection());
        }
        removed.is_some()
    }

    /// Test-only controller recycle: drop this process's relay hub and its
    /// retained in-memory projection, as a replacement controller starts with
    /// neither.
    fn forget_controller_relay_state_for_test(file: &std::path::Path) {
        let hash = agent_doc_fs::document_state_hash(file).unwrap();
        hub_registry().lock().remove(&hash);
        let projections = retained_canonical_projections();
        projections.values.remove(&projections.ctx, &hash);
    }

    /// One contiguous char-span edit turning `from` into `to` on `replica`.
    fn apply_text_change(replica: &agent_doc_merge::crdt_sync::ReplicaState, from: &str, to: &str) {
        let a: Vec<char> = from.chars().collect();
        let b: Vec<char> = to.chars().collect();
        let prefix = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
        let max_suffix = a.len().min(b.len()) - prefix;
        let suffix = a
            .iter()
            .rev()
            .zip(b.iter().rev())
            .take(max_suffix)
            .take_while(|(x, y)| x == y)
            .count();
        let insert: String = b[prefix..b.len() - suffix].iter().collect();
        replica.apply_local_edit(prefix as u32, (a.len() - suffix - prefix) as u32, &insert);
        assert_eq!(replica.text(), to);
    }

    /// `#componentownclose` (2026-10-26 `agent-doc-bugs.md` incident): the
    /// operator's editor deleted from the loop's Watch row through the todo
    /// body, leaving `agent:loop` closed by `/agent:todo`. The IDE saved it to
    /// disk. An install recycle then started a fresh controller, the editor
    /// re-registered with its retained frontier, and the reseed promoted that
    /// buffer to canonical (`retained_persistence_applied ... proof=exact_disk`).
    /// A structurally invalid buffer must never become canonical on that path.
    /// The fence stays up, the operator sees a diagnostic naming the markers
    /// and the repair, operator text is not reverted, and the operator's repair
    /// promotes the reseed.
    #[test]
    fn componentownclose_recycle_reregistration_never_adopts_a_mismatched_buffer() {
        use agent_doc_element::sibling_span_fixture::{self as fx, LoopEdit, OpenerStyle};
        let (_dir, doc) = temp_doc("todocollapse.md");
        std::fs::write(
            &doc,
            fx::document(OpenerStyle::HeadingPrefixed, LoopEdit::None),
        )
        .unwrap();
        let file_str = doc.display().to_string();
        seed_live_reliable_sync_open(&file_str);

        // The old controller and the editor share the valid revision.
        let identity = "intellij:todocollapse";
        let (client_id, bootstrap) = register_replica_for_file(&doc, identity)
            .unwrap()
            .expect("editor registers with the old controller");
        let editor =
            agent_doc_merge::crdt_sync::ReplicaState::from_encoded(client_id, &bootstrap).unwrap();
        // The controller may repaint stale queue cells on attach, so derive
        // each step from the text the editor actually holds.
        let valid = editor.text();
        assert!(agent_doc_element::element::component_parse_failure(&valid).is_none());
        let watch_end = valid.find(fx::WATCH_ROW).unwrap() + fx::WATCH_ROW.len();
        let todo_close = valid.find("<!-- /agent:todo -->").unwrap();
        let todo_heading = valid.find("## Todo").unwrap();
        let broken = format!("{}{}", &valid[..watch_end], &valid[todo_close..]);
        let repaired = format!(
            "{}<!-- /agent:loop -->\n\n{}",
            &valid[..watch_end],
            &valid[todo_heading..]
        );
        assert_eq!(
            repaired
                .matches(&fx::todo_region(OpenerStyle::HeadingPrefixed))
                .count(),
            1
        );

        // One operator transaction in the editor; the IDE autosaves it.
        apply_text_change(&editor, &valid, &broken);
        std::fs::write(&doc, &broken).unwrap();

        // Install recycle: a fresh controller, then re-registration with the
        // retained frontier.
        forget_controller_relay_state_for_test(&doc);
        let reregistered = "intellij:todocollapse:refresh-1";
        let registration =
            register_replica_for_file_incremental(&doc, reregistered, Some(&editor.state_vector()))
                .unwrap()
                .expect("the retained editor attaches to the fresh controller");
        assert!(registration.retained_replica_reseed_pending);
        let reseed = editor.diff(&registration.canonical_state_vector).unwrap();
        relay_replica_update_for_file(&doc, reregistered, &reseed)
            .unwrap()
            .expect("the retained delta reaches the fresh controller");

        // Nothing adopted: no readable, committable canonical.
        with_hub(&doc, |hub| {
            assert!(
                hub.retained_replica_reseed_pending(),
                "the reseed fence must hold"
            );
            assert!(!hub.commit_barrier_ready().unwrap());
        })
        .unwrap();
        assert_eq!(
            current_text_for_file_with_authority(&doc, CrdtAuthority::MultiReplica).unwrap(),
            CurrentText::EditorSyncPending,
        );
        assert_eq!(
            current_revision_for_file_with_authority(&doc, CrdtAuthority::MultiReplica).unwrap(),
            CurrentRevision::EditorAttachedMissingReplica,
        );
        // Operator text is not reverted: the editor and disk keep the buffer.
        assert_eq!(editor.text(), broken);
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), broken);

        // The diagnostic fires: ops.log receipt and the editor status file.
        let ops = std::fs::read_to_string(_dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        let refused: Vec<&str> = ops
            .lines()
            .filter(|line| line.contains("crdt_replica_reseed_structural_refused"))
            .collect();
        assert_eq!(refused.len(), 1, "{ops}");
        assert!(
            refused[0].contains("opened_'agent:loop'_but_closed_'/agent:todo'"),
            "{}",
            refused[0]
        );
        assert!(
            refused[0].contains("canonical=not_adopted"),
            "{}",
            refused[0]
        );
        assert!(
            !ops.contains("crdt_handoff_queue_attempt_projection_degraded"),
            "the handoff must not treat the broken cut as settled:\n{ops}"
        );
        let status =
            agent_doc_controller::editor_route_error::editor_route_error_path_for_file(&doc)
                .unwrap();
        let diagnostic = std::fs::read_to_string(&status).unwrap();
        assert!(
            diagnostic.starts_with(RESEED_STRUCTURE_REFUSAL_HEADER),
            "{diagnostic}"
        );
        assert!(
            diagnostic.contains("opening marker at line"),
            "{diagnostic}"
        );
        assert!(
            diagnostic.contains("show HEAD:./todocollapse.md"),
            "{diagnostic}"
        );

        // Further typing while still broken does not repeat the receipt.
        let before = editor.state_vector();
        let typed = broken.replace("# agent-doc bugs\n", "# agent-doc bugs!\n");
        apply_text_change(&editor, &broken, &typed);
        relay_replica_update_for_file(&doc, reregistered, &editor.diff(&before).unwrap())
            .unwrap()
            .unwrap();
        let ops = std::fs::read_to_string(_dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert_eq!(
            ops.matches("crdt_replica_reseed_structural_refused")
                .count(),
            1
        );
        with_hub(&doc, |hub| assert!(hub.retained_replica_reseed_pending())).unwrap();

        // The operator repairs the markers: the next op promotes the reseed
        // and clears the diagnostic.
        let before = editor.state_vector();
        let repaired_typed = repaired.replace("# agent-doc bugs\n", "# agent-doc bugs!\n");
        apply_text_change(&editor, &typed, &repaired_typed);
        relay_replica_update_for_file(&doc, reregistered, &editor.diff(&before).unwrap())
            .unwrap()
            .unwrap();
        with_hub(&doc, |hub| {
            assert!(!hub.retained_replica_reseed_pending());
            assert_eq!(hub.canonical_text(), repaired_typed);
            assert!(hub.commit_barrier_ready().unwrap());
        })
        .unwrap();
        assert!(
            !status.exists(),
            "the refusal diagnostic is cleared on promotion"
        );
        let ops = std::fs::read_to_string(_dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            ops.contains("crdt_replica_reseed_structural_cleared"),
            "{ops}"
        );
    }

    /// `#componentownclose` gap 2 (2026-10-26, after `d8794daf9a`): an
    /// already-running controller receives one live editor update that
    /// deletes `<!-- /agent:loop -->` together with the sibling todo's opener
    /// (the incident span: loop tail rows through the todo body). The relay
    /// used to restore the last valid canonical and push it back into the
    /// editor, reverting operator text. It must keep the editor text (no
    /// delivery that changes the editor buffer, no forced reprojection),
    /// keep the last valid revision as the only committed/persistable one
    /// (no current text, no commit barrier), and show the `⚠ agent-doc:`
    /// marker diagnostic. The operator's repair edit is adopted normally and
    /// clears the diagnostic.
    #[test]
    fn componentownclose_running_controller_keeps_operator_text_when_markers_are_removed() {
        use agent_doc_element::sibling_span_fixture::{self as fx, LoopEdit};
        for style in fx::ALL_STYLES {
            let (dir, doc) = temp_doc("todocollapse-live.md");
            std::fs::write(&doc, fx::document(style, LoopEdit::None)).unwrap();
            std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
            seed_live_reliable_sync_open(&doc.display().to_string());
            let identity = "intellij:todocollapse-live";
            let (client_id, bootstrap) =
                register_replica_for_file_with_liveness(&doc, identity, |_| true)
                    .unwrap()
                    .expect("editor replica attaches to the running controller");
            let editor =
                agent_doc_merge::crdt_sync::ReplicaState::from_encoded(client_id, &bootstrap)
                    .unwrap();
            let valid = editor.text();
            assert!(agent_doc_element::element::component_parse_failure(&valid).is_none());
            with_hub(&doc, |hub| {
                assert_eq!(hub.canonical_text(), valid);
                assert!(hub.commit_barrier_ready().unwrap());
            })
            .unwrap();
            let committed_before = with_hub(&doc, |hub| {
                hub.retained_canonical_projection().last_committed_text
            })
            .unwrap();

            // One operator transaction: delete from after the Watch row up to
            // `<!-- /agent:todo -->`, taking the loop close and the todo opener.
            let watch_end = valid.find(fx::WATCH_ROW).unwrap() + fx::WATCH_ROW.len();
            let todo_close = valid.find("<!-- /agent:todo -->").unwrap();
            let todo_heading = valid.find("## Todo").unwrap();
            let broken = format!("{}{}", &valid[..watch_end], &valid[todo_close..]);
            assert!(!broken.contains("<!-- /agent:loop -->"));
            assert!(!broken.contains("<!-- agent:todo -->"));
            let frontier = editor.state_vector();
            apply_text_change(&editor, &valid, &broken);
            let fanout =
                relay_replica_update_for_file(&doc, identity, &editor.diff(&frontier).unwrap())
                    .unwrap()
                    .expect("the live update reaches the running controller");
            assert!(
                !fanout.targets.contains(&client_id),
                "nothing is fanned back to the editing replica"
            );

            // Operator text is kept: the editor buffer is unchanged, the hub
            // holds exactly that text, and nothing queued for the editor would
            // change its buffer.
            assert_eq!(editor.text(), broken);
            let probe_state = editor.encode_state();
            with_hub(&doc, |hub| {
                assert_eq!(
                    hub.canonical_text(),
                    broken,
                    "the relay never reverts operator text"
                );
                assert_eq!(hub.member_text(client_id).as_deref(), Some(broken.as_str()));
                assert!(
                    !hub.awaits_canonical_projection(client_id),
                    "the editor is not forced to reproject the last valid canonical"
                );
                let probe =
                    agent_doc_merge::crdt_sync::ReplicaState::from_encoded(client_id, &probe_state)
                        .unwrap();
                for pending in hub.pending_updates(client_id).unwrap() {
                    probe.apply_update(&pending.update).unwrap();
                }
                assert_eq!(probe.text(), broken, "no delivery pushes old text back");
                // Adoption refused: not a committable cut, not readable text.
                assert!(hub.component_structure_fenced());
                assert!(!hub.commit_barrier_ready().unwrap());
                assert!(!hub.commit_barrier().unwrap());
                let reason = hub.component_structure_refusal().unwrap();
                assert!(
                    reason.contains("opened 'agent:loop' but closed '/agent:todo'"),
                    "{reason}"
                );
                assert_eq!(
                    hub.retained_canonical_projection().last_committed_text,
                    committed_before,
                    "the last valid revision stays the committed one"
                );
            })
            .unwrap();
            assert_eq!(
                current_text_for_file_with_authority(&doc, CrdtAuthority::MultiReplica).unwrap(),
                CurrentText::EditorSyncPending,
            );

            // The diagnostic fires once, in ops.log and the editor status file.
            let ops_path = dir.path().join(".agent-doc/logs/ops.log");
            let ops = std::fs::read_to_string(&ops_path).unwrap();
            assert_eq!(ops.matches(LIVE_STRUCTURE_FENCED_EVENT).count(), 1, "{ops}");
            let surfaced: Vec<&str> = ops
                .lines()
                .filter(|line| line.contains("crdt_replica_update_component_markers_removed"))
                .collect();
            assert_eq!(surfaced.len(), 1, "{ops}");
            assert!(
                surfaced[0].contains("action=editor_text_kept"),
                "{}",
                surfaced[0]
            );
            assert!(
                !ops.contains("crdt_replica_update_corruption_rejected"),
                "{ops}"
            );
            let status =
                agent_doc_controller::editor_route_error::editor_route_error_path_for_file(&doc)
                    .unwrap();
            let diagnostic = std::fs::read_to_string(&status).unwrap();
            assert!(
                diagnostic.starts_with(RESEED_STRUCTURE_REFUSAL_HEADER),
                "{diagnostic}"
            );
            assert!(
                diagnostic.contains("show HEAD:./todocollapse-live.md"),
                "{diagnostic}"
            );

            // Typing elsewhere while still broken is kept and stays fenced
            // without repeating the receipt.
            let typed = broken.replace("# agent-doc bugs\n", "# agent-doc bugs!\n");
            let frontier = editor.state_vector();
            apply_text_change(&editor, &broken, &typed);
            relay_replica_update_for_file(&doc, identity, &editor.diff(&frontier).unwrap())
                .unwrap()
                .unwrap();
            with_hub(&doc, |hub| {
                assert_eq!(hub.canonical_text(), typed);
                assert!(!hub.commit_barrier_ready().unwrap());
            })
            .unwrap();
            let ops = std::fs::read_to_string(&ops_path).unwrap();
            assert_eq!(
                ops.matches("crdt_replica_update_component_markers_removed")
                    .count(),
                1,
                "{ops}"
            );

            // The repair edit (restore the loop close and the todo) is adopted
            // as ordinary current text and clears the diagnostic.
            let repaired = format!(
                "{}<!-- /agent:loop -->\n\n{}",
                &valid[..watch_end],
                &valid[todo_heading..]
            )
            .replace("# agent-doc bugs\n", "# agent-doc bugs!\n");
            assert!(agent_doc_element::element::component_parse_failure(&repaired).is_none());
            let frontier = editor.state_vector();
            apply_text_change(&editor, &typed, &repaired);
            relay_replica_update_for_file(&doc, identity, &editor.diff(&frontier).unwrap())
                .unwrap()
                .unwrap();
            with_hub(&doc, |hub| {
                assert_eq!(hub.canonical_text(), repaired);
                assert!(!hub.component_structure_fenced());
                assert!(hub.component_structure_refusal().is_none());
                assert!(hub.commit_barrier_ready().unwrap());
            })
            .unwrap();
            match current_text_for_file_with_authority(&doc, CrdtAuthority::MultiReplica).unwrap() {
                CurrentText::Current { text, .. } => assert_eq!(text, repaired),
                other => panic!("the repaired buffer must be current text: {other:?}"),
            }
            assert!(!status.exists(), "the repair clears the diagnostic");
            let ops = std::fs::read_to_string(&ops_path).unwrap();
            assert!(
                ops.contains("crdt_replica_update_component_markers_repaired"),
                "{ops}"
            );
        }
    }

    /// Commit `text` as `doc` in a fresh git repository rooted at `dir`.
    fn git_commit_document(dir: &Path, doc: &Path, text: &str) {
        std::fs::write(doc, text).unwrap();
        let name = doc.file_name().unwrap().to_str().unwrap();
        for args in [
            vec!["init", "-q"],
            vec!["add", name],
            vec![
                "-c",
                "user.name=agent-doc-test",
                "-c",
                "user.email=agent-doc-test@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-qm",
                "valid revision",
            ],
        ] {
            let status = std::process::Command::new("git")
                .current_dir(dir)
                .args(&args)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        }
    }

    fn ops_log(dir: &Path) -> String {
        std::fs::read_to_string(dir.join(".agent-doc/logs/ops.log")).unwrap_or_default()
    }

    /// `#componentownclose` gap 3 (2026-10-26, after `655eacb624`): a cold
    /// controller start with no editor handover (no hub, no retained
    /// projection, and an editor that re-opens the document without a
    /// retained frontier) seeds the relay from disk. Disk held the incident
    /// buffer, whose `agent:loop` is closed by `/agent:todo`. Judged against
    /// the last valid revision (the durable snapshot), it lost marker lines,
    /// so it must not become current or committable text. The editor
    /// bootstraps exactly the disk bytes (no revert), disk is never
    /// rewritten, the `⚠ agent-doc:` marker diagnostic is shown, and the
    /// operator's repair is adopted normally and clears it.
    #[test]
    fn componentownclose_cold_start_fences_broken_disk_against_the_snapshot() {
        use agent_doc_element::sibling_span_fixture::{self as fx, LoopEdit};
        for style in fx::ALL_STYLES {
            let (dir, doc) = temp_doc("todocollapse-cold.md");
            std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
            let valid = fx::document(style, LoopEdit::None);
            let broken = fx::document(style, LoopEdit::DeleteThroughTodoBody);
            assert!(agent_doc_element::element::component_parse_failure(&valid).is_none());
            agent_doc_snapshot_io::checkpoint_document_baseline(&doc, &valid, |_, _| {}).unwrap();
            // The IDE autosaved the operator's edit before the recycle.
            std::fs::write(&doc, &broken).unwrap();
            drop_controller_state_for_test(&doc);

            seed_live_reliable_sync_open(&doc.display().to_string());
            let identity = "intellij:todocollapse-cold";
            let (client_id, bootstrap) =
                register_replica_for_file_with_liveness(&doc, identity, |_| true)
                    .unwrap()
                    .expect("the re-opened editor attaches to the cold controller");
            let editor =
                agent_doc_merge::crdt_sync::ReplicaState::from_encoded(client_id, &bootstrap)
                    .unwrap();

            // Operator text is kept everywhere: the editor bootstraps the disk
            // bytes, the canonical mirrors them, and disk is untouched.
            assert_eq!(editor.text(), broken, "the editor is never reverted");
            assert_eq!(std::fs::read_to_string(&doc).unwrap(), broken);
            with_hub(&doc, |hub| {
                assert_eq!(hub.canonical_text(), broken);
                assert!(hub.component_structure_fenced());
                assert!(!hub.commit_barrier_ready().unwrap());
                assert!(!hub.commit_barrier().unwrap());
                let reason = hub.component_structure_refusal().unwrap();
                assert!(
                    reason.contains("opened 'agent:loop' but closed '/agent:todo'"),
                    "{reason}"
                );
            })
            .unwrap();
            assert_eq!(
                current_text_for_file_with_authority(&doc, CrdtAuthority::MultiReplica).unwrap(),
                CurrentText::EditorSyncPending,
                "broken disk text is never current text"
            );
            assert!(
                !commit_barrier_for_file_with_authority(&doc, CrdtAuthority::MultiReplica),
                "broken disk text is never committed"
            );
            assert_eq!(std::fs::read_to_string(&doc).unwrap(), broken);
            assert_eq!(
                agent_doc_snapshot_io::load_document_baseline(&doc)
                    .unwrap()
                    .as_deref(),
                Some(valid.as_str()),
                "the last valid revision stays the snapshot"
            );

            // The same `⚠ agent-doc:` diagnostic, once.
            let ops = ops_log(dir.path());
            let fenced: Vec<&str> = ops
                .lines()
                .filter(|line| line.contains(DISK_STRUCTURE_FENCED_EVENT))
                .collect();
            assert_eq!(fenced.len(), 1, "{ops}");
            for expected in [
                "source=cold_disk_seed",
                "baseline=snapshot",
                "action=disk_text_kept",
                "canonical=not_adopted",
                "commit=refused",
                "opened_'agent:loop'_but_closed_'/agent:todo'",
            ] {
                assert!(fenced[0].contains(expected), "{expected}: {}", fenced[0]);
            }
            let status =
                agent_doc_controller::editor_route_error::editor_route_error_path_for_file(&doc)
                    .unwrap();
            let diagnostic = std::fs::read_to_string(&status).unwrap();
            assert!(
                diagnostic.starts_with(RESEED_STRUCTURE_REFUSAL_HEADER),
                "{diagnostic}"
            );
            assert!(
                diagnostic.contains("show HEAD:./todocollapse-cold.md"),
                "{diagnostic}"
            );

            // Typing while still broken stays fenced without a second receipt.
            let typed = broken.replace("# agent-doc bugs\n", "# agent-doc bugs!\n");
            let frontier = editor.state_vector();
            apply_text_change(&editor, &broken, &typed);
            relay_replica_update_for_file(&doc, identity, &editor.diff(&frontier).unwrap())
                .unwrap()
                .unwrap();
            with_hub(&doc, |hub| {
                assert_eq!(hub.canonical_text(), typed);
                assert!(!hub.commit_barrier_ready().unwrap());
            })
            .unwrap();
            let ops = ops_log(dir.path());
            assert_eq!(ops.matches(DISK_STRUCTURE_FENCED_EVENT).count(), 1, "{ops}");
            assert!(
                !ops.contains("crdt_replica_update_component_markers_removed"),
                "the cold-seed receipt already names this refusal:\n{ops}"
            );

            // The operator's repair is adopted and clears the diagnostic.
            let repaired = fx::document(style, LoopEdit::None)
                .replace("# agent-doc bugs\n", "# agent-doc bugs!\n");
            let frontier = editor.state_vector();
            apply_text_change(&editor, &typed, &repaired);
            relay_replica_update_for_file(&doc, identity, &editor.diff(&frontier).unwrap())
                .unwrap()
                .unwrap();
            with_hub(&doc, |hub| {
                assert_eq!(hub.canonical_text(), repaired);
                assert!(!hub.component_structure_fenced());
                assert!(hub.commit_barrier_ready().unwrap());
            })
            .unwrap();
            match current_text_for_file_with_authority(&doc, CrdtAuthority::MultiReplica).unwrap() {
                CurrentText::Current { text, .. } => assert_eq!(text, repaired),
                other => panic!("the repaired buffer must be current text: {other:?}"),
            }
            assert!(!status.exists(), "the repair clears the diagnostic");
            assert!(
                ops_log(dir.path()).contains("crdt_replica_update_component_markers_repaired"),
                "{}",
                ops_log(dir.path())
            );
            drop_controller_state_for_test(&doc);
        }
    }

    /// `#componentownclose` gap 3, HEAD rung: with no durable snapshot, the
    /// cold seed judges broken disk text against `HEAD:<doc>`. An out-of-band
    /// repair (the diagnostic's `git show HEAD:` restore, written to disk with
    /// no live editor) is adopted at the next commit barrier, which releases
    /// the fence and clears the diagnostic.
    #[test]
    fn componentownclose_cold_start_fences_broken_disk_against_head() {
        use agent_doc_element::sibling_span_fixture::{self as fx, LoopEdit, OpenerStyle};
        let (dir, doc) = temp_doc("todocollapse-head.md");
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let valid = fx::document(OpenerStyle::HeadingLine, LoopEdit::None);
        let broken = fx::document(OpenerStyle::HeadingLine, LoopEdit::DeleteRowsAndLoopClose);
        git_commit_document(dir.path(), &doc, &valid);
        assert!(
            agent_doc_snapshot_io::load_document_baseline(&doc)
                .unwrap()
                .is_none()
        );
        std::fs::write(&doc, &broken).unwrap();
        drop_controller_state_for_test(&doc);

        seed_embedded_relay_for_file(&doc).unwrap();
        with_hub(&doc, |hub| {
            assert_eq!(hub.canonical_text(), broken);
            assert!(hub.component_structure_fenced());
            assert!(hub.component_structure_refusal().is_some());
            assert!(!hub.commit_barrier_ready().unwrap());
        })
        .unwrap();
        assert!(!commit_barrier_for_file_with_authority(
            &doc,
            CrdtAuthority::MultiReplica
        ));
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), broken);
        let ops = ops_log(dir.path());
        let fenced: Vec<&str> = ops
            .lines()
            .filter(|line| line.contains(DISK_STRUCTURE_FENCED_EVENT))
            .collect();
        assert_eq!(fenced.len(), 1, "{ops}");
        assert!(fenced[0].contains("baseline=head"), "{}", fenced[0]);
        let status =
            agent_doc_controller::editor_route_error::editor_route_error_path_for_file(&doc)
                .unwrap();
        assert!(status.exists());

        // The operator restores the committed revision on disk.
        std::fs::write(&doc, &valid).unwrap();
        assert!(commit_barrier_for_file_with_authority(
            &doc,
            CrdtAuthority::MultiReplica
        ));
        with_hub(&doc, |hub| {
            assert_eq!(hub.canonical_text(), valid);
            assert!(!hub.component_structure_fenced());
        })
        .unwrap();
        assert!(!status.exists(), "the disk repair clears the diagnostic");
        assert!(
            ops_log(dir.path()).contains("crdt_disk_component_markers_repaired"),
            "{}",
            ops_log(dir.path())
        );
        drop_controller_state_for_test(&doc);
    }

    /// `#componentownclose` gap 3: only a NEW marker break is fenced. Disk
    /// text that is already as broken as every revision it can be judged
    /// against, or that keeps every marker line (an unclosed code fence typed
    /// mid-way), is adopted as before, so the cold seed never wedges a
    /// document the operator did not break.
    #[test]
    fn componentownclose_cold_start_adopts_disk_that_did_not_lose_a_marker() {
        use agent_doc_element::sibling_span_fixture::{self as fx, LoopEdit, OpenerStyle};
        let valid = fx::document(OpenerStyle::HeadingPrefixed, LoopEdit::None);
        let broken = fx::document(
            OpenerStyle::HeadingPrefixed,
            LoopEdit::DeleteThroughTodoBody,
        );

        // Already broken in HEAD, no snapshot: nothing valid to judge against.
        let (dir, doc) = temp_doc("todocollapse-committed-broken.md");
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        git_commit_document(dir.path(), &doc, &broken);
        drop_controller_state_for_test(&doc);
        seed_embedded_relay_for_file(&doc).unwrap();
        with_hub(&doc, |hub| {
            assert_eq!(hub.canonical_text(), broken);
            assert!(!hub.component_structure_fenced());
        })
        .unwrap();
        let ops = ops_log(dir.path());
        assert!(!ops.contains(DISK_STRUCTURE_FENCED_EVENT), "{ops}");
        assert!(
            ops.contains("crdt_disk_seed_component_structure_unfenced")
                && ops.contains("baseline=none"),
            "{ops}"
        );
        drop_controller_state_for_test(&doc);

        // An unclosed code fence typed before a close marker keeps every
        // marker line, so it is in-progress text, not a lost marker.
        let (dir, doc) = temp_doc("todocollapse-typing.md");
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(&doc, &valid, |_, _| {}).unwrap();
        let typing = valid.replacen("<!-- /agent:todo -->", "```\n<!-- /agent:todo -->", 1);
        assert!(
            agent_doc_element::element::component_parse_failure(&typing).is_some(),
            "the fixture must fail to parse for this case to mean anything"
        );
        std::fs::write(&doc, &typing).unwrap();
        drop_controller_state_for_test(&doc);
        seed_embedded_relay_for_file(&doc).unwrap();
        with_hub(&doc, |hub| {
            assert_eq!(hub.canonical_text(), typing);
            assert!(!hub.component_structure_fenced());
        })
        .unwrap();
        let ops = ops_log(dir.path());
        assert!(!ops.contains(DISK_STRUCTURE_FENCED_EVENT), "{ops}");
        assert!(ops.contains("baseline=snapshot"), "{ops}");
        drop_controller_state_for_test(&doc);
    }

    /// `#componentownclose` gap 3, out-of-band rebuild: a running hub with no
    /// live editor rebuilds its canonical from disk at the commit barrier
    /// (`#staleinmem`). Disk text that lost component markers is kept (disk
    /// is not rewritten) but fenced, so the barrier refuses to commit it.
    #[test]
    fn componentownclose_commit_barrier_fences_an_out_of_band_marker_break() {
        use agent_doc_element::sibling_span_fixture::{self as fx, LoopEdit, OpenerStyle};
        let (dir, doc) = temp_doc("todocollapse-oob.md");
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let valid = fx::document(OpenerStyle::HeadingPrefixed, LoopEdit::None);
        let broken = fx::document(
            OpenerStyle::HeadingPrefixed,
            LoopEdit::DeleteThroughTodoBody,
        );
        std::fs::write(&doc, &valid).unwrap();
        drop_controller_state_for_test(&doc);
        seed_embedded_relay_for_file(&doc).unwrap();
        assert!(commit_barrier_for_file_with_authority(
            &doc,
            CrdtAuthority::MultiReplica
        ));

        std::fs::write(&doc, &broken).unwrap();
        assert!(!commit_barrier_for_file_with_authority(
            &doc,
            CrdtAuthority::MultiReplica
        ));
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), broken);
        with_hub(&doc, |hub| {
            assert_eq!(hub.canonical_text(), broken);
            assert!(hub.component_structure_fenced());
        })
        .unwrap();
        let ops = ops_log(dir.path());
        let fenced: Vec<&str> = ops
            .lines()
            .filter(|line| line.contains(DISK_STRUCTURE_FENCED_EVENT))
            .collect();
        assert_eq!(fenced.len(), 1, "{ops}");
        assert!(
            fenced[0].contains("source=commit_barrier_disk_reconcile")
                && fenced[0].contains("baseline=pre_rebuild_canonical"),
            "{}",
            fenced[0]
        );
        drop_controller_state_for_test(&doc);
    }

    #[test]
    fn retained_replica_handoff_cannot_regress_a_running_queue_attempt_to_bare() {
        let (dir, doc) = temp_doc("retained-reseed-running-claim.md");
        let stale = "<!-- agent:queue -->\n\
- #gh-issue https://github.com/btakita/agent-doc/issues/299\n\
- unrelated pending work\n\
<!-- /agent:queue -->\n";
        std::fs::write(&doc, stale).unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let item = "#gh-issue https://github.com/btakita/agent-doc/issues/299";
        let mut ledger = agent_doc_queue::queue_claim::QueueClaimLedger::default();
        ledger.claim(item, "subagent:gh299", now, 3600);
        ledger
            .start(item, "subagent:gh299", "/root/gh299", now, 3600, Some(1))
            .unwrap();
        persist_queue_claim_ledger(dir.path(), &doc, &ledger);

        let file_str = doc.display().to_string();
        seed_live_reliable_sync_open(&file_str);
        // The retained editor is deliberately stale too: neither disk nor the
        // editor buffer carries the running marker, while state.db does.
        let retained = agent_doc_merge::crdt_sync::ReplicaState::from_text(991, stale);
        let identity = "intellij:retained-reseed-running-claim";
        let registration =
            register_replica_for_file_incremental(&doc, identity, Some(&retained.state_vector()))
                .unwrap()
                .expect("retained editor registration");
        assert!(registration.retained_replica_reseed_pending);
        let reseed = retained.diff(&registration.canonical_state_vector).unwrap();
        relay_replica_update_for_file(&doc, identity, &reseed)
            .unwrap()
            .expect("retained editor reseed");

        let canonical = with_hub(&doc, |hub| {
            let canonical = hub.canonical_text();
            assert!(
                canonical.contains(&format!("- 🚧 [#subagent:gh299#1] {item}\n")),
                "the durable Running attempt must dominate the stale retained cut:\n{canonical}"
            );
            assert!(
                canonical.contains("- 📥 unrelated pending work\n"),
                "{canonical}"
            );
            assert_eq!(canonical.matches('🚧').count(), 1, "{canonical}");
            canonical
        })
        .unwrap();
        let pull = pull_replica_updates_for_file(&doc, identity)
            .unwrap()
            .expect("the handoff repair must be delivered to the retained editor");
        assert!(!pull.updates.is_empty());
        assert!(pull.updates.iter().all(|update| {
            update.expected_content_hash == agent_doc_hash::content_hash(&canonical)
        }));

        // Re-applying the handoff projection cannot accumulate markers or touch
        // unrelated rows.
        with_hub(&doc, |hub| {
            assert_eq!(
                reconcile_durable_queue_attempts_on_hub(&doc, hub).unwrap(),
                (false, 0)
            );
        })
        .unwrap();
    }

    #[test]
    fn replacement_registration_rejects_a_retained_frontier_ahead_of_canonical() {
        let (_dir, doc) = temp_doc("ahead-register.md");
        let file_str = doc.display().to_string();
        seed_live_reliable_sync_open(&file_str);
        let canonical = std::fs::read_to_string(&doc).unwrap();

        let (old_client_id, original_bootstrap) =
            register_replica_for_file(&doc, "intellij:ahead-old")
                .unwrap()
                .expect("initial editor should receive the full bootstrap");
        let retained = agent_doc_merge::crdt_sync::ReplicaState::from_encoded(
            old_client_id,
            &original_bootstrap,
        )
        .unwrap();
        retained.apply_local_edit(
            canonical.chars().count() as u32,
            0,
            "\nstale retained suffix\n",
        );

        let registration = register_replica_for_file_incremental(
            &doc,
            "intellij:ahead-new",
            Some(&retained.state_vector()),
        )
        .unwrap()
        .expect("replacement editor should receive a safe bootstrap");

        assert!(
            !registration.incremental,
            "a retained frontier ahead of canonical must receive a full bootstrap"
        );
        assert_eq!(registration.canonical_covers_retained_frontier, Some(false));
        let replacement = agent_doc_merge::crdt_sync::ReplicaState::from_encoded(
            registration.client_id,
            &registration.bootstrap,
        )
        .unwrap();
        assert_eq!(
            replacement.text(),
            canonical,
            "the replacement must not union-replay stale retained operations"
        );
        assert_eq!(
            replacement.state_vector(),
            registration.canonical_state_vector,
            "the full bootstrap and advertised canonical frontier must match"
        );
    }

    #[test]
    fn editor_process_id_recognizes_supported_editor_identities_only() {
        assert_eq!(
            editor_process_id("jetbrains-1234-a1b2:/tmp/doc.md:refresh-2"),
            Some(1234)
        );
        assert_eq!(
            editor_process_id("vscode-5678-c3d4:/tmp/doc.md"),
            Some(5678)
        );
        assert_eq!(editor_process_id("zed-9012-e5f6:/tmp/doc.md"), Some(9012));
        assert_eq!(editor_process_id("intellij:legacy"), None);
        assert_eq!(editor_process_id("jetbrains-not-a-pid-id"), None);
        assert_eq!(editor_process_id("zed-not-a-pid-id"), None);
    }

    #[test]
    fn logical_replica_identity_collapses_only_numeric_refresh_generations() {
        let base = "jetbrains-1234-a1b2:/tmp/doc.md";
        assert_eq!(logical_replica_identity(base), base);
        assert_eq!(
            logical_replica_identity("jetbrains-1234-a1b2:/tmp/doc.md:refresh-89"),
            base,
        );
        assert_eq!(
            logical_replica_identity("jetbrains-1234-a1b2:/tmp/doc.md:refresh-next"),
            "jetbrains-1234-a1b2:/tmp/doc.md:refresh-next",
        );
    }

    #[test]
    fn one_await_releases_a_totally_silent_replica_but_grants_no_editor_receipt() {
        // `#silentbarrierneverreleases`. A replica that registers and then says
        // nothing — no pull, no ACK, no projection — can never advance
        // `redeliveries_without_ack` (that only moves inside `pending_updates`),
        // so `#silentreplicabarrier`'s expired-wait budget is its only release.
        // Charging once per await call made that budget need TWELVE separate
        // calls; preflight makes one and defers, so the release had never fired
        // once across 11.9 MB of ops history and closeout waited for a human to
        // restart the IDE.
        //
        // Both halves are asserted together on purpose. Releasing the barrier
        // restores AVAILABILITY, and it must NOT be readable as a receipt: the
        // write path claims "editor acknowledged the canonical target" off an
        // editor receipt, and a silent editor acknowledged nothing.
        let (_dir, doc) = temp_doc("silent-barrier.md");
        let file_str = doc.display().to_string();
        seed_live_reliable_sync_open(&file_str);
        let identity = "intellij:silent-barrier";
        register_replica_for_file(&doc, identity)
            .unwrap()
            .expect("editor replica should attach");

        let baseline = match current_text_for_file(&doc).unwrap() {
            CurrentText::Current { text, .. } => text,
            other => panic!("expected relay current text, got {other:?}"),
        };
        let next =
            format!("{baseline}\n### Re: silent\n\nQueued for an editor that never answers.\n");
        apply_cp_write_for_file(&doc, &baseline, &next, "test_silent_barrier")
            .unwrap()
            .expect("canonical write should queue delivery");
        with_hub(&doc, |hub| {
            assert!(
                !hub.delivery_converged(),
                "the silent member holds the barrier before the await"
            );
        })
        .unwrap();

        let witness =
            await_delivery_convergence_for_file(&doc, None, std::time::Duration::from_millis(900))
                .unwrap()
                .expect("the hub exists, so the await observes it");

        assert!(
            witness.converged,
            "a single bounded await must exhaust the silent-replica allowance and \
             release the barrier, not hand the stall back to the caller"
        );
        with_hub(&doc, |hub| {
            assert!(
                hub.delivery_converged(),
                "the released member no longer blocks the consistent cut"
            );
            assert!(
                !hub.visible_delivery_projected(),
                "availability release is NOT a receipt — a silent editor projected nothing"
            );
            assert_eq!(
                hub.nonconverging_replicas().len(),
                1,
                "the released member is still recorded as non-converging"
            );
        })
        .unwrap();
        assert_eq!(
            visible_delivery_projected_for_file(&doc).unwrap(),
            Some(false),
            "the strict receipt the write path gates on must stay false"
        );
    }

    #[test]
    fn editor_exit_reaps_the_ghost_member_without_waiting_for_a_replacement() {
        // `#ghostrelaymember`. The incident shape (2026-09-20,
        // `src/sample-app/tasks/sample-session.md`): the IDE is gone — no
        // JetBrains or `java` process anywhere — yet the controller still
        // resolved `live_editors=1 authority=multi_replica` on every read,
        // because a hub member is only retired on a graceful deregister or on
        // the NEXT registration. Closeout then waits on a delivery ack that can
        // never arrive, and `authority=editor_buffer` keeps answering from the
        // ghost's canonical instead of the operator's newer disk text.
        let (_dir, doc) = temp_doc("ghost-relay-member.md");
        let file_str = doc.display().to_string();
        seed_live_reliable_sync_open(&file_str);
        let editor_pid = 4242u32;
        let identity = format!("jetbrains-{editor_pid}-ghost:{file_str}");
        let client_id = register_replica_for_file_with_liveness(&doc, &identity, |_| true)
            .unwrap()
            .expect("editor should attach while its process is live")
            .0;
        with_hub(&doc, |hub| {
            assert!(hub.is_registered(client_id));
            assert_eq!(hub.live_count(), 1, "the editor is attached");
        })
        .unwrap();
        assert_eq!(
            live_replica_count_for_file(&doc),
            1,
            "inspection observes the existing hub without changing it"
        );

        // The OS proves the editor process is gone. No replacement ever
        // registers — that is the whole point.
        let reaped = reap_exited_editor_replicas(editor_pid);

        assert_eq!(reaped.len(), 1, "exactly the ghost membership: {reaped:?}");
        assert_eq!(reaped[0].client_id, client_id);
        assert_eq!(reaped[0].identity, identity);
        assert!(
            reaped[0].removed,
            "the hub still held the ghost: {reaped:?}"
        );
        assert_eq!(
            reaped[0].live_editors_after, 0,
            "the ghost was the last member, so disk authority is unblocked: {reaped:?}"
        );
        assert_eq!(live_replica_count_for_file(&doc), 0);
        assert!(
            !replica_identity_registry_has_editor_pid(
                &agent_doc_fs::document_state_hash(&doc).unwrap(),
                editor_pid,
            ),
            "the identity registry must not keep naming a dead editor process"
        );
        // The hub may be evicted once empty; if it survives it must report zero.
        if let Some(live) = with_existing_hub(&doc, |hub| {
            assert!(!hub.is_registered(client_id));
            hub.live_count()
        })
        .unwrap()
        {
            assert_eq!(live, 0, "no live editor remains after the reap");
        }
    }

    #[test]
    fn editor_exit_reap_leaves_another_editor_process_attached() {
        // Two IDEs on one document: reaping the one that died must not demote
        // the one still running, and must not touch a headless/generic replica
        // whose identity names no editor process at all.
        let (_dir, doc) = temp_doc("ghost-relay-member-sibling.md");
        let file_str = doc.display().to_string();
        let live_editor = TestEditorProcess::spawn();
        seed_live_reliable_sync_open_for_pid(&file_str, live_editor.pid());
        let dead_pid = 5151u32;
        let live_pid = live_editor.pid();
        let dead_identity = format!("jetbrains-{dead_pid}-dead:{file_str}");
        let live_identity = format!("jetbrains-{live_pid}-live:{file_str}");
        let dead_id = register_replica_for_file_with_liveness(&doc, &dead_identity, |_| true)
            .unwrap()
            .expect("first editor attaches")
            .0;
        let live_id = register_replica_for_file_with_liveness(&doc, &live_identity, |_| true)
            .unwrap()
            .expect("second editor attaches")
            .0;
        with_hub(&doc, |hub| assert_eq!(hub.live_count(), 2)).unwrap();

        let reaped = reap_exited_editor_replicas(dead_pid);

        assert_eq!(
            reaped.len(),
            1,
            "only the dead pid's membership: {reaped:?}"
        );
        assert_eq!(reaped[0].client_id, dead_id);
        assert_eq!(
            reaped[0].live_editors_after, 1,
            "the surviving editor keeps multi-replica authority: {reaped:?}"
        );
        with_hub(&doc, |hub| {
            assert!(!hub.is_registered(dead_id), "the dead editor is gone");
            assert!(hub.is_registered(live_id), "the live editor is untouched");
            assert_eq!(hub.live_count(), 1);
        })
        .unwrap();

        // A pid with no memberships is a no-op, not a panic or a stray reap.
        assert!(reap_exited_editor_replicas(999_999).is_empty());
        with_hub(&doc, |hub| assert_eq!(hub.live_count(), 1)).unwrap();
    }

    #[test]
    fn replacement_registration_prunes_dead_member_and_preserves_delivery_barrier() {
        let (_dir, doc) = temp_doc("dead-editor-member.md");
        let file_str = doc.display().to_string();

        let editor = TestEditorProcess::spawn();
        seed_live_reliable_sync_open_for_pid(&file_str, editor.pid());
        let stale_identity = "jetbrains-1111-stale:/tmp/dead-editor-member.md";
        let stale_id = register_replica_for_file_with_liveness(&doc, stale_identity, |_| true)
            .unwrap()
            .expect("stale editor should initially attach")
            .0;

        let current = match current_text_for_file(&doc).unwrap() {
            CurrentText::Current { text, .. } => text,
            other => panic!("expected relay current text, got {other:?}"),
        };
        let next = format!("{current}\n### Re: retained\n\nComplete response.\n");
        apply_cp_write_for_file(&doc, &current, &next, "test_dead_editor_prune")
            .unwrap()
            .expect("canonical response write should queue delivery");
        with_hub(&doc, |hub| {
            assert!(!hub.delivery_converged());
            assert!(!hub.pending_updates(stale_id).unwrap().is_empty());
        })
        .unwrap();
        let replacement_identity = format!(
            "jetbrains-{}-replacement:/tmp/dead-editor-member.md",
            editor.pid()
        );
        let replacement_id =
            register_replica_for_file_with_liveness(&doc, &replacement_identity, |pid| pid != 1111)
                .unwrap()
                .expect("replacement editor should attach")
                .0;

        with_hub(&doc, |hub| {
            assert!(!hub.is_registered(stale_id));
            assert!(hub.is_registered(replacement_id));
            assert_eq!(hub.live_count(), 1);
            assert!(!hub.delivery_converged());
            let pending = hub.pending_updates(replacement_id).unwrap();
            assert_eq!(pending.len(), 1);
            assert!(pending[0].patch_id.starts_with("crdt-bootstrap:"));
        })
        .unwrap();

        let pull = pull_replica_updates_for_file(&doc, &replacement_identity)
            .unwrap()
            .expect("replacement should receive the retained visible receipt");
        for update in pull.updates {
            assert_eq!(
                observe_replica_projection_for_file(
                    &doc,
                    &replacement_identity,
                    &update.expected_content_hash,
                )
                .unwrap(),
                Some(true),
            );
        }
        with_hub(&doc, |hub| assert!(hub.delivery_converged())).unwrap();
    }

    #[test]
    fn refresh_replaces_one_logical_replica_and_fences_both_late_frame_paths() {
        let (_dir, doc) = temp_doc("logical-refresh-fence.md");
        let file_str = doc.display().to_string();
        let editor = TestEditorProcess::spawn();
        seed_live_reliable_sync_open_for_pid(&file_str, editor.pid());
        let base_identity = format!(
            "jetbrains-{}-logical-refresh:/tmp/logical-refresh-fence.md",
            editor.pid(),
        );
        let (old_id, old_bootstrap) =
            register_replica_for_file_with_liveness(&doc, &base_identity, |_| true)
                .unwrap()
                .expect("initial logical replica should attach");
        let old_lineage = current_lineage_for_file(&doc)
            .unwrap()
            .expect("initial lineage");
        let old_replica =
            agent_doc_merge::crdt_sync::ReplicaState::from_encoded(old_id, &old_bootstrap).unwrap();
        let old_frontier = old_replica.state_vector();
        let old_len = old_replica.text().chars().count() as u32;
        old_replica.apply_local_edit(old_len, 0, "late retired generation\n");
        let late_delta = old_replica.diff(&old_frontier).unwrap();

        let refresh_identity = format!("{base_identity}:refresh-1");
        let (refresh_id, refresh_bootstrap) =
            register_replica_for_file_with_liveness(&doc, &refresh_identity, |_| true)
                .unwrap()
                .expect("replacement logical replica should attach");
        let refresh_lineage = current_lineage_for_file(&doc)
            .unwrap()
            .expect("replacement lineage");
        assert_ne!(old_lineage, refresh_lineage);
        with_hub(&doc, |hub| {
            assert!(!hub.is_registered(old_id));
            assert!(hub.is_registered(refresh_id));
            assert_eq!(hub.live_count(), 1);
        })
        .unwrap();

        let clean = current_text_for_file(&doc).unwrap();
        let clean = match clean {
            CurrentText::Current { text, .. } => text,
            other => panic!("expected relay current text, got {other:?}"),
        };
        let clean_boundary_count = clean.matches("agent:boundary:").count();
        let ignored = relay_replica_update_for_file(&doc, &base_identity, &late_delta)
            .unwrap()
            .expect("stale generation is terminally acknowledged");
        assert!(ignored.update.is_empty());
        assert!(ignored.targets.is_empty());
        assert_eq!(
            apply_document_op_delta_for_file_in_lineage(&doc, Some(&old_lineage), &late_delta,)
                .unwrap(),
            Some(DocumentOpDeltaOutcome::StaleLineage),
        );
        with_hub(&doc, |hub| assert_eq!(hub.canonical_text(), clean)).unwrap();

        let refresh_replica =
            agent_doc_merge::crdt_sync::ReplicaState::from_encoded(refresh_id, &refresh_bootstrap)
                .unwrap();
        let refresh_frontier = refresh_replica.state_vector();
        let refresh_len = refresh_replica.text().chars().count() as u32;
        refresh_replica.apply_local_edit(refresh_len, 0, "current operator edit\n");
        let current_delta = refresh_replica.diff(&refresh_frontier).unwrap();
        relay_replica_update_for_file(&doc, &refresh_identity, &current_delta)
            .unwrap()
            .expect("current generation update should relay");
        // A durable replay of the same frame is idempotent in the current
        // lineage and can never append a second document copy.
        assert_eq!(
            apply_document_op_delta_for_file_in_lineage(
                &doc,
                Some(&refresh_lineage),
                &current_delta,
            )
            .unwrap(),
            Some(DocumentOpDeltaOutcome::Applied { changed: false }),
        );
        with_hub(&doc, |hub| {
            let canonical = hub.canonical_text();
            assert_eq!(canonical.matches("current operator edit").count(), 1);
            assert_eq!(
                canonical.matches("agent:boundary:").count(),
                clean_boundary_count,
            );
            assert!(!canonical.contains("late retired generation"));
            assert_eq!(hub.live_count(), 1);
            assert!(!hub.awaits_canonical_projection(refresh_id));
        })
        .unwrap();
    }

    /// Regression for a native save that rebuilt the canonical lineage between
    /// the reliable document-op frame and the same editor's direct update. The
    /// stale reliable frame must causally fence that still-current replica before
    /// its partial queue buffer can arrive on the second transport.
    fn assert_quarantined_document_op_fences_partial_queue_update(
        case: &str,
        scoped_lineage: bool,
        expected: DocumentOpDeltaOutcome,
    ) {
        let file_name = format!("{case}-document-op-origin-fence.md");
        let (_dir, doc) = temp_doc(&file_name);
        let base = concat!(
            "---\nagent_doc_format: template\nagent_doc_write: crdt\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ operator prompt\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue -->\n",
            "<!-- /agent:queue -->\n",
        );
        std::fs::write(&doc, base).unwrap();
        let file_str = doc.display().to_string();
        let editor = TestEditorProcess::spawn();
        seed_live_reliable_sync_open_for_pid(&file_str, editor.pid());
        let identity = format!(
            "jetbrains-{}-{case}-partial-queue:/tmp/{file_name}",
            editor.pid(),
        );
        let (client_id, bootstrap) =
            register_replica_for_file_with_liveness(&doc, &identity, |_| true)
                .unwrap()
                .expect("editor replica should attach");
        let old_lineage = current_lineage_for_file(&doc)
            .unwrap()
            .expect("initial lineage");

        let partial_item = "- Fix the rebase + merge conflicts in";
        let editor =
            agent_doc_merge::crdt_sync::ReplicaState::from_encoded(client_id, &bootstrap).unwrap();
        let frontier = editor.state_vector();
        let close = "<!-- /agent:queue -->";
        let byte_offset = editor.text().find(close).unwrap();
        let char_offset = editor.text()[..byte_offset].chars().count() as u32;
        editor.apply_local_edit(char_offset, 0, &format!("{partial_item}\n"));
        let stale_delta = editor.diff(&frontier).unwrap();

        let full_item =
            "- Fix the rebase + merge conflicts + failed CI tasks on the haiven-backen PRs.";
        let authoritative = base.replace(close, &format!("{full_item}\n{close}"));
        assert_eq!(
            adopt_authoritative_text_for_file(&doc, &authoritative).unwrap(),
            Some(true),
        );
        assert_ne!(
            current_lineage_for_file(&doc).unwrap().as_deref(),
            Some(old_lineage.as_str()),
        );

        assert_eq!(
            apply_document_op_delta_for_file_in_lineage(
                &doc,
                scoped_lineage.then_some(old_lineage.as_str()),
                &stale_delta,
            )
            .unwrap(),
            Some(expected),
        );
        with_hub(&doc, |hub| {
            assert_eq!(hub.canonical_text(), authoritative);
            assert!(hub.awaits_canonical_projection(client_id));
        })
        .unwrap();

        let quarantined = relay_replica_update_for_file(&doc, &identity, &stale_delta)
            .unwrap()
            .expect("the fenced direct update is terminally handled");
        assert!(quarantined.update.is_empty());
        assert!(quarantined.targets.is_empty());
        with_hub(&doc, |hub| {
            let canonical = hub.canonical_text();
            assert_eq!(canonical, authoritative);
            assert_eq!(
                canonical.lines().filter(|line| *line == full_item).count(),
                1
            );
            assert_eq!(
                canonical
                    .lines()
                    .filter(|line| *line == partial_item)
                    .count(),
                0,
            );
        })
        .unwrap();
    }

    /// One operator keystroke on a large session document reaches the
    /// controller as a durable document-op frame, a direct replica update, a
    /// pull, and visible-projection receipts. None of those may encode the
    /// whole CRDT state, fork or re-project the graph, and only an operation
    /// that changed the canonical may revisit the unsaved-canonical record.
    #[test]
    fn a_keystroke_on_a_large_document_does_no_whole_state_work_across_its_rpcs() {
        use agent_doc_merge::crdt_sync::{
            encode_state_misses_on_this_thread as encodes,
            preview_graph_forks_on_this_thread as forks,
            text_projection_misses_on_this_thread as projections,
        };
        let (_dir, doc) = temp_doc("large-keystroke-cost.md");
        let mut text = String::from(concat!(
            "---\nagent_doc_format: template\nagent_doc_write: crdt\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
        ));
        let mut line = 0usize;
        while text.len() < 640_000 {
            text.push_str(&format!(
                "Line {line}: sample operator notes that keep the generated document realistic.\n"
            ));
            line += 1;
        }
        text.push_str("<!-- /agent:exchange -->\n\n<!-- agent:queue -->\n<!-- /agent:queue -->\n");
        std::fs::write(&doc, &text).unwrap();
        let file_str = doc.display().to_string();
        let editor_process = TestEditorProcess::spawn();
        seed_live_reliable_sync_open_for_pid(&file_str, editor_process.pid());
        let identity = format!(
            "jetbrains-{}-keystroke-cost:/tmp/large-keystroke-cost.md",
            editor_process.pid()
        );
        let (client_id, bootstrap) =
            register_replica_for_file_with_liveness(&doc, &identity, |_| true)
                .unwrap()
                .expect("editor replica should attach");
        let lineage = current_lineage_for_file(&doc)
            .unwrap()
            .expect("initial lineage");
        let editor =
            agent_doc_merge::crdt_sync::ReplicaState::from_encoded(client_id, &bootstrap).unwrap();
        let middle = u32::try_from(text.chars().count() / 2).unwrap();
        let keystroke = |round: u32| {
            let frontier = editor.state_vector();
            editor.apply_local_edit(middle + round * 5, 0, "typed ");
            editor.diff(&frontier).unwrap()
        };
        let controller_rpcs = |delta: &[u8]| {
            assert_eq!(
                apply_document_op_delta_for_file_in_lineage(&doc, Some(&lineage), delta).unwrap(),
                Some(DocumentOpDeltaOutcome::Applied { changed: true }),
            );
            relay_replica_update_for_file(&doc, &identity, delta)
                .unwrap()
                .expect("the direct replica update is handled");
            let _ = pull_replica_updates_for_file(&doc, &identity).unwrap();
            let visible = agent_doc_hash::content_hash(&editor.text());
            observe_replica_projection_for_file(&doc, &identity, &visible).unwrap();
            // A repeated receipt and pull of the same revision are read-only.
            observe_replica_projection_for_file(&doc, &identity, &visible).unwrap();
            let _ = pull_replica_updates_for_file(&doc, &identity).unwrap();
        };
        // Warm-up: the first keystroke may build the canonical's order and
        // take the one size sample the history check scales afterwards.
        controller_rpcs(&keystroke(0));

        let rounds = 6u32;
        let (encodes_before, forks_before, projections_before, decisions_before) = (
            encodes(),
            forks(),
            projections(),
            unsaved_canonical::record_decisions_on_this_thread(),
        );
        for round in 1..=rounds {
            controller_rpcs(&keystroke(round));
        }
        assert_eq!(
            encodes() - encodes_before,
            0,
            "no full-state encode per keystroke"
        );
        assert_eq!(forks() - forks_before, 0, "no graph fork per keystroke");
        assert_eq!(
            projections() - projections_before,
            0,
            "no whole-graph projection per keystroke"
        );
        assert!(
            unsaved_canonical::record_decisions_on_this_thread() - decisions_before
                <= u64::from(rounds),
            "read-only RPCs must not revisit the unsaved-canonical record"
        );
        let canonical = with_hub(&doc, |hub| hub.canonical_text()).unwrap();
        assert_eq!(canonical, editor.text());
        // The retained projection is still served on demand, from the live hub.
        let hash = agent_doc_fs::document_state_hash(&doc).unwrap();
        let retained = retained_canonical_projections()
            .observe(&hash)
            .expect("a live hub serves its retained projection");
        assert_eq!(retained.current_text, canonical);
    }

    #[test]
    fn stale_document_op_fences_same_replica_before_partial_queue_update() {
        assert_quarantined_document_op_fences_partial_queue_update(
            "stale",
            true,
            DocumentOpDeltaOutcome::StaleLineage,
        );
    }

    #[test]
    fn legacy_document_op_fences_same_replica_before_partial_queue_update() {
        assert_quarantined_document_op_fences_partial_queue_update(
            "legacy",
            false,
            DocumentOpDeltaOutcome::LegacyQuarantined,
        );
    }

    #[test]
    fn retired_refresh_deregister_preserves_same_pid_attachment_until_last_generation_closes() {
        #[derive(Default)]
        struct NoopWatcher;
        impl agent_doc_document_realtime::editor_attach::ProcessExitWatcher for NoopWatcher {
            fn watch(&self, _pid: u32) {}
        }

        let (_dir, doc) = temp_doc("logical-refresh-pid-attachment.md");
        let file_str = doc.display().to_string();
        let editor = TestEditorProcess::spawn();
        let pid = editor.pid();
        seed_live_reliable_sync_open_for_pid(&file_str, pid);
        let attach = agent_doc_document_realtime::editor_attach::editor_attach();
        attach.install_watcher(std::sync::Arc::new(NoopWatcher));
        attach.attach(&file_str, pid);

        let base_identity =
            format!("jetbrains-{pid}-pid-refresh:/tmp/logical-refresh-pid-attachment.md");
        register_replica_for_file(&doc, &base_identity)
            .unwrap()
            .expect("initial logical replica should attach");
        let refresh_identity = format!("{base_identity}:refresh-1");
        register_replica_for_file(&doc, &refresh_identity)
            .unwrap()
            .expect("replacement logical replica should attach");

        assert!(
            !deregister_editor_replica_for_file(&doc, &base_identity, pid).unwrap(),
            "registration already retired the old logical generation"
        );
        assert!(
            attach.is_attached(&file_str),
            "retiring the old forwarder must preserve the replacement PID Source"
        );
        assert_eq!(crdt_authority_for_file(&doc), CrdtAuthority::MultiReplica);
        let document_hash = agent_doc_fs::document_state_hash(&doc).unwrap();
        assert!(
            allocated_routed_relay_document_hashes().contains(&document_hash),
            "the late retired close must not remove the replacement from allocated_model_docs"
        );
        assert!(
            agent_doc_document_realtime::editor_open_docs::editor_open_docs()
                .open_agent_docs()
                .contains(&file_str),
            "the late retired close must not remove the replacement from registry_open_docs"
        );

        assert!(deregister_editor_replica_for_file(&doc, &refresh_identity, pid).unwrap());
        assert!(
            !attach.is_attached(&file_str),
            "the final identity for the PID closes its attachment"
        );
    }

    #[test]
    fn new_plugin_classloader_retires_the_same_pid_document_replica() {
        #[derive(Default)]
        struct NoopWatcher;
        impl agent_doc_document_realtime::editor_attach::ProcessExitWatcher for NoopWatcher {
            fn watch(&self, _pid: u32) {}
        }

        let (_dir, doc) = temp_doc("same-pid-classloader-replacement.md");
        let file_str = doc.display().to_string();
        let editor = TestEditorProcess::spawn();
        let pid = editor.pid();
        seed_live_reliable_sync_open_for_pid(&file_str, pid);
        agent_doc_document_realtime::editor_attach::editor_attach()
            .install_watcher(std::sync::Arc::new(NoopWatcher));
        let retired_identity = format!("jetbrains-{pid}-retired-classloader:{}", doc.display());
        let current_identity = format!("jetbrains-{pid}-current-classloader:{}", doc.display());

        let retired =
            register_editor_replica_for_file_incremental(&doc, &retired_identity, None, pid)
                .unwrap()
                .expect("retired generation should initially attach");
        let current =
            register_editor_replica_for_file_incremental(&doc, &current_identity, None, pid)
                .unwrap()
                .expect("current generation should replace it");

        with_hub(&doc, |hub| {
            assert!(!hub.is_registered(retired.client_id));
            assert!(hub.is_registered(current.client_id));
            assert_eq!(hub.live_count(), 1);
        })
        .unwrap();
        assert!(matches!(
            current_text_for_file(&doc).unwrap(),
            CurrentText::Current {
                live_editors: 1,
                ..
            }
        ));
        assert!(
            !deregister_editor_replica_for_file(&doc, &retired_identity, pid).unwrap(),
            "a late unload callback from the retired classloader must be inert"
        );
        assert!(
            agent_doc_document_realtime::editor_attach::editor_attach().is_attached(&file_str),
            "the late callback must preserve the current same-PID attachment"
        );
    }

    /// `#staleeditorregprune`: a new plugin classloader that registers ONE
    /// document must also prune its process's old-classloader membership on
    /// documents it never re-registers, or every later reload fans out to the
    /// dead id and is rejected as `editor_id_mismatch`.
    #[test]
    fn new_classloader_prunes_its_old_editor_id_from_other_documents() {
        #[derive(Default)]
        struct NoopWatcher;
        impl agent_doc_document_realtime::editor_attach::ProcessExitWatcher for NoopWatcher {
            fn watch(&self, _pid: u32) {}
        }

        let (_dir_a, doc_a) = temp_doc("stale-endpoint-registered.md");
        let (_dir_b, doc_b) = temp_doc("stale-endpoint-never-reopened.md");
        // The prune is process-wide, so this test's editor pid must be live and
        // owned by no other test (see [`TestEditorProcess`]).
        let editor = TestEditorProcess::spawn();
        let pid = editor.pid();
        seed_live_reliable_sync_open_for_pid(&doc_a.display().to_string(), pid);
        seed_live_reliable_sync_open_for_pid(&doc_b.display().to_string(), pid);
        agent_doc_document_realtime::editor_attach::editor_attach()
            .install_watcher(std::sync::Arc::new(NoopWatcher));
        let old_a = format!("jetbrains-{pid}-old-classloader:{}", doc_a.display());
        let old_b = format!("jetbrains-{pid}-old-classloader:{}", doc_b.display());
        let new_a = format!("jetbrains-{pid}-new-classloader:{}", doc_a.display());

        register_editor_replica_for_file_incremental(&doc_a, &old_a, None, pid)
            .unwrap()
            .expect("old classloader attaches doc A");
        let stale_b = register_editor_replica_for_file_incremental(&doc_b, &old_b, None, pid)
            .unwrap()
            .expect("old classloader attaches doc B");
        register_editor_replica_for_file_incremental(&doc_a, &new_a, None, pid)
            .unwrap()
            .expect("new classloader re-registers doc A only");

        with_hub(&doc_b, |hub| {
            assert!(
                !hub.is_registered(stale_b.client_id),
                "doc B must not keep the old classloader's membership"
            );
        })
        .unwrap();
        let hash_b = agent_doc_fs::document_state_hash(&doc_b).unwrap();
        assert!(
            replica_identity_registry()
                .lock()
                .get(&hash_b)
                .is_none_or(|members| !members.values().any(|identity| identity == &old_b)),
            "the stale identity must leave the identity registry too"
        );
    }

    #[test]
    fn superseded_endpoint_selection_spares_other_processes_and_the_current_document() {
        let registry = HashMap::from([
            (
                "current".to_string(),
                HashMap::from([(1, "jetbrains-7-old:/a.md".to_string())]),
            ),
            (
                "other".to_string(),
                HashMap::from([
                    (2, "jetbrains-7-old:/b.md".to_string()),
                    (3, "jetbrains-7-new:/b.md".to_string()),
                    (4, "jetbrains-8-old:/b.md".to_string()),
                    (5, "headless-replica".to_string()),
                ]),
            ),
        ]);
        let route = ReplicaSignalRoute {
            editor_id: "jetbrains-7-new".to_string(),
            editor_pid: 7,
        };
        assert_eq!(
            superseded_endpoint_members_elsewhere(&registry, "current", &route),
            vec![("other".to_string(), 2, "jetbrains-7-old:/b.md".to_string())],
        );
    }

    #[test]
    fn stale_same_pid_classloader_cannot_reclaim_membership_after_liveness_advances() {
        let registration =
            |editor_id: &str, pid| agent_doc_reliable_sync_io::liveness::EditorRegistration {
                document_hash: "doc".into(),
                pid,
                path: "/tmp/session.md".into(),
                editor_id: editor_id.into(),
                editor_kind: "jetbrains".into(),
                editor_version: "0.0.0-test".into(),
                capabilities: Vec::new(),
                timestamp_ms: 1,
                activation_receipt: None,
            };
        let pid = u64::from(std::process::id());
        let current = format!("jetbrains-{pid}-current");
        let retired = format!("jetbrains-{pid}-retired");
        let registrations = vec![registration(&current, pid)];

        assert_eq!(
            identity_matches_current_liveness_endpoint(
                &format!("{current}:/tmp/session.md"),
                &registrations,
            ),
            Some(true)
        );
        assert_eq!(
            identity_matches_current_liveness_endpoint(
                &format!("{retired}:/tmp/session.md"),
                &registrations,
            ),
            Some(false),
            "a delayed request from the unloaded classloader must not retire its successor"
        );
        assert_eq!(
            identity_matches_current_liveness_endpoint(
                &format!("vscode-{}-peer:/tmp/session.md", pid + 1),
                &registrations,
            ),
            None,
            "an editor process whose liveness registration has not arrived remains admissible"
        );
    }

    #[test]
    fn provisional_classloader_replacement_retires_same_pid_member_on_promotion() {
        let (_dir, doc) = temp_doc("provisional-classloader-replacement.md");
        let editor = TestEditorProcess::spawn();
        seed_live_reliable_sync_open_for_pid(&doc.display().to_string(), editor.pid());
        let pid = editor.pid();
        let retired_identity = format!("jetbrains-{pid}-retired-provisional:{}", doc.display());
        let current_identity = format!("jetbrains-{pid}-current-provisional:{}", doc.display());
        let retired =
            register_editor_replica_for_file_incremental(&doc, &retired_identity, None, pid)
                .unwrap()
                .unwrap();
        let replacement = register_replica_for_file_with_precondition_and_replacement_mode(
            &doc,
            &current_identity,
            Some(&retired.canonical_state_vector),
            Some(pid),
            true,
            None,
            true,
        )
        .unwrap()
        .unwrap();

        with_hub(&doc, |hub| assert_eq!(hub.live_count(), 2)).unwrap();
        promote_replica_replacement_for_file(
            &doc,
            &current_identity,
            &replacement.canonical_state_vector,
        )
        .unwrap();
        with_hub(&doc, |hub| {
            assert!(!hub.is_registered(retired.client_id));
            assert!(hub.is_registered(replacement.client_id));
            assert_eq!(hub.live_count(), 1);
        })
        .unwrap();
    }

    #[test]
    fn stale_replacement_precondition_preserves_current_replica_and_authority() {
        struct NoopWatcher;
        impl agent_doc_document_realtime::editor_attach::ProcessExitWatcher for NoopWatcher {
            fn watch(&self, _pid: u32) {}
        }
        agent_doc_document_realtime::editor_attach::editor_attach()
            .install_watcher(std::sync::Arc::new(NoopWatcher));
        let (_dir, doc) = temp_doc("registration-captured-base.md");
        let editor = TestEditorProcess::spawn();
        seed_live_reliable_sync_open_for_pid(&doc.display().to_string(), editor.pid());
        let pid = editor.pid();
        let identity = format!("jetbrains-{pid}-base:{}", doc.display());
        let original = register_editor_replica_for_file_incremental(&doc, &identity, None, pid)
            .unwrap()
            .unwrap();
        let canonical = with_hub(&doc, |hub| hub.canonical_text()).unwrap();
        let replacement_identity = format!("{identity}:refresh-1");
        let hash = agent_doc_fs::document_state_hash(&doc).unwrap();
        let error = register_replica_for_file_with_precondition(
            &doc,
            &replacement_identity,
            None,
            Some(pid),
            true,
            Some(&agent_doc_hash::content_hash("a stale captured base")),
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("replica_register_canonical_precondition_failed")
        );
        assert!(
            agent_doc_document_realtime::editor_attach::editor_attach()
                .is_attached(&doc.display().to_string())
        );
        assert!(
            logical_replica_generation_is_current(&hash, &identity, original.client_id).unwrap()
        );
        with_hub(&doc, |hub| {
            assert!(hub.is_registered(original.client_id));
            assert!(!hub.is_registered(mint_client_id(&replacement_identity)));
            assert_eq!(hub.canonical_text(), canonical);
            assert_eq!(hub.live_count(), 1);
        })
        .unwrap();
        // A late cleanup for the rejected candidate cannot remove the winner.
        assert!(!deregister_editor_replica_for_file(&doc, &replacement_identity, pid).unwrap());
        assert!(matches!(
            current_text_for_file(&doc).unwrap(),
            CurrentText::Current {
                live_editors: 1,
                ..
            }
        ));
        let replacement = register_replica_for_file_with_precondition(
            &doc,
            &replacement_identity,
            None,
            Some(pid),
            true,
            Some(&agent_doc_hash::content_hash(&canonical)),
        )
        .unwrap()
        .unwrap();
        with_hub(&doc, |hub| {
            assert!(!hub.is_registered(original.client_id));
            assert!(hub.is_registered(replacement.client_id));
            assert_eq!(hub.canonical_text(), canonical);
        })
        .unwrap();
    }

    #[test]
    fn provisional_replacement_preserves_predecessor_until_promoted() {
        let (_dir, doc) = temp_doc("provisional-replacement.md");
        let file_str = doc.display().to_string();
        let editor = TestEditorProcess::spawn();
        seed_live_reliable_sync_open_for_pid(&file_str, editor.pid());
        let pid = editor.pid();
        let base_identity = format!("jetbrains-{pid}-provisional:/tmp/provisional-replacement.md");
        let original =
            register_editor_replica_for_file_incremental(&doc, &base_identity, None, pid)
                .unwrap()
                .expect("initial replica should attach");
        let replacement_identity = format!("{base_identity}:refresh-1");
        let replacement = register_replica_for_file_with_precondition_and_replacement_mode(
            &doc,
            &replacement_identity,
            Some(&original.canonical_state_vector),
            Some(pid),
            true,
            None,
            true,
        )
        .unwrap()
        .expect("provisional replacement should attach");
        let replacement_id = replacement.client_id;
        with_hub(&doc, |hub| {
            assert!(hub.is_registered(original.client_id));
            assert!(hub.is_registered(replacement_id));
            assert_eq!(hub.live_count(), 2);
        })
        .unwrap();

        assert!(deregister_editor_replica_for_file(&doc, &replacement_identity, pid).unwrap());
        with_hub(&doc, |hub| {
            assert!(hub.is_registered(original.client_id));
            assert!(!hub.is_registered(replacement_id));
            assert_eq!(hub.live_count(), 1);
        })
        .unwrap();
        assert_eq!(crdt_authority_for_file(&doc), CrdtAuthority::MultiReplica);

        let replacement = register_replica_for_file_with_precondition_and_replacement_mode(
            &doc,
            &replacement_identity,
            Some(&original.canonical_state_vector),
            Some(pid),
            true,
            None,
            true,
        )
        .unwrap()
        .expect("replacement retry should attach provisionally");
        let promoted_lineage = promote_replica_replacement_for_file(
            &doc,
            &replacement_identity,
            &replacement.canonical_state_vector,
        )
        .unwrap();
        assert!(!promoted_lineage.is_empty());
        with_hub(&doc, |hub| {
            assert!(!hub.is_registered(original.client_id));
            assert!(hub.is_registered(replacement.client_id));
            assert_eq!(hub.live_count(), 1);
        })
        .unwrap();
    }

    #[test]
    fn captured_base_registration_never_bootstraps_a_missing_model_from_disk() {
        let (_dir, doc) = temp_doc("registration-missing-model.md");
        seed_live_reliable_sync_open(&doc.display().to_string());
        let on_disk = std::fs::read_to_string(&doc).unwrap();
        let error = register_replica_for_file_with_precondition(
            &doc,
            "intellij:missing-base",
            None,
            None,
            true,
            Some(&agent_doc_hash::content_hash(&on_disk)),
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("live canonical model unavailable")
        );
        assert!(!hub_is_allocated_for_test(
            &agent_doc_fs::document_state_hash(&doc).unwrap()
        ));
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), on_disk);
    }

    #[test]
    fn concurrent_refresh_registrations_elect_one_logical_successor() {
        let (_dir, doc) = temp_doc("concurrent-logical-refresh.md");
        let file_str = doc.display().to_string();
        let editor = TestEditorProcess::spawn();
        seed_live_reliable_sync_open_for_pid(&file_str, editor.pid());
        let base_identity = format!(
            "jetbrains-{}-concurrent-refresh:/tmp/concurrent-logical-refresh.md",
            editor.pid(),
        );
        register_replica_for_file_with_liveness(&doc, &base_identity, |_| true)
            .unwrap()
            .expect("initial logical replica should attach");

        let barrier = Arc::new(std::sync::Barrier::new(3));
        let mut handles = Vec::new();
        for generation in [1, 2] {
            let doc = doc.clone();
            let identity = format!("{base_identity}:refresh-{generation}");
            let thread_barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                thread_barrier.wait();
                let (client_id, bootstrap) =
                    register_replica_for_file_with_liveness(&doc, &identity, |_| true)
                        .unwrap()
                        .expect("concurrent replacement should attach");
                (identity, client_id, bootstrap)
            }));
        }
        barrier.wait();
        let registrations = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect::<Vec<_>>();

        let document_hash = agent_doc_fs::document_state_hash(&doc).unwrap();
        let current_id = {
            let registry = replica_identity_registry().lock();
            let members = registry.get(&document_hash).expect("identity metadata");
            let logical_members = members
                .iter()
                .filter(|(_, identity)| logical_replica_identity(identity) == base_identity)
                .map(|(client_id, _)| *client_id)
                .collect::<Vec<_>>();
            assert_eq!(logical_members.len(), 1);
            logical_members[0]
        };
        with_hub(&doc, |hub| {
            assert_eq!(hub.live_count(), 1);
            assert!(hub.is_registered(current_id));
        })
        .unwrap();

        let (retired_identity, retired_id, retired_bootstrap) = registrations
            .iter()
            .find(|(_, client_id, _)| *client_id != current_id)
            .expect("one concurrent generation must be retired");
        let retired_replica =
            agent_doc_merge::crdt_sync::ReplicaState::from_encoded(*retired_id, retired_bootstrap)
                .unwrap();
        let frontier = retired_replica.state_vector();
        let len = retired_replica.text().chars().count() as u32;
        retired_replica.apply_local_edit(len, 0, "late concurrent generation\n");
        let late_delta = retired_replica.diff(&frontier).unwrap();
        let ignored = relay_replica_update_for_file(&doc, retired_identity, &late_delta)
            .unwrap()
            .expect("retired generation is terminally ignored");
        assert!(ignored.update.is_empty());
        with_hub(&doc, |hub| {
            assert_eq!(hub.live_count(), 1);
            assert!(!hub.canonical_text().contains("late concurrent generation"));
        })
        .unwrap();
    }

    #[test]
    fn replica_membership_replacement_does_not_close_document_authority() {
        let (_dir, doc) = temp_doc("membership-replacement.md");
        let file_str = doc.display().to_string();
        seed_live_reliable_sync_open(&file_str);

        register_replica_for_file(&doc, "intellij:old")
            .unwrap()
            .expect("old member should attach");
        register_replica_for_file(&doc, "intellij:replacement")
            .unwrap()
            .expect("replacement should attach before retirement");
        with_hub(&doc, |hub| assert_eq!(hub.live_count(), 2)).unwrap();

        assert!(deregister_replica_for_file(&doc, "intellij:old").unwrap());
        assert_eq!(crdt_authority_for_file(&doc), CrdtAuthority::MultiReplica);
        with_hub(&doc, |hub| {
            assert_eq!(hub.live_count(), 1);
            assert!(hub.is_registered(mint_client_id("intellij:replacement")));
        })
        .unwrap();

        assert!(deregister_replica_for_file(&doc, "intellij:replacement").unwrap());
        assert_eq!(
            crdt_authority_for_file(&doc),
            CrdtAuthority::MultiReplica,
            "replica membership is not the durable editor-open authority"
        );
        register_replica_for_file(&doc, "intellij:retry")
            .unwrap()
            .expect("a refresh retry must not be refused as detached authority");
    }

    #[test]
    fn committed_empty_hub_is_evicted_and_recontact_restores_canonical() {
        let (_dir, doc) = temp_doc("hub-eviction.md");
        let file_str = doc.display().to_string();
        seed_live_reliable_sync_open(&file_str);
        let document_hash = agent_doc_fs::document_state_hash(&doc).unwrap();
        let identity = "intellij:hub-eviction";
        let (client_id, _) = register_replica_for_file(&doc, identity)
            .unwrap()
            .expect("the live editor should attach");
        let on_disk = std::fs::read_to_string(&doc).unwrap();

        with_hub(&doc, |hub| {
            hub.apply_local(
                client_id,
                on_disk.chars().count() as u32,
                0,
                "\nunsaved canonical",
            )
            .unwrap();
        })
        .unwrap();
        let canonical = with_hub(&doc, |hub| hub.canonical_text()).unwrap();
        assert_ne!(canonical, on_disk);

        assert!(deregister_replica_for_file(&doc, identity).unwrap());
        assert!(
            hub_is_allocated_for_test(&document_hash),
            "an uncommitted canonical must pin an empty hub"
        );

        std::fs::write(&doc, &canonical).unwrap();
        record_committed_baseline_for_file(&doc);
        assert!(
            !hub_is_allocated_for_test(&document_hash),
            "the committed empty hub should be evicted"
        );
        assert_eq!(
            current_text_for_file(&doc).unwrap(),
            CurrentText::EditorAttachedMissingReplica,
            "eviction must remain a first-class missing-hub state"
        );

        register_replica_for_file(&doc, "intellij:hub-eviction-recontact")
            .unwrap()
            .expect("re-contact should seed a fresh hub from the durable projection");
        with_hub(&doc, |hub| {
            assert_eq!(hub.canonical_text(), canonical);
            assert_eq!(hub.live_count(), 1);
        })
        .unwrap();
        assert!(deregister_replica_for_file(&doc, "intellij:hub-eviction-recontact").unwrap());
        assert!(
            !hub_is_allocated_for_test(&document_hash),
            "last-member deregistration should evict an already committed hub"
        );
        assert!(
            pull_replica_updates_for_file(&doc, "intellij:hub-eviction-recontact")
                .unwrap()
                .is_none()
        );
        assert!(
            !hub_is_allocated_for_test(&document_hash),
            "a stale passive poll must not recreate the hub"
        );
        assert!(!deregister_replica_for_file(&doc, "intellij:hub-eviction-recontact").unwrap());
        assert!(
            !hub_is_allocated_for_test(&document_hash),
            "a late duplicate deregistration must not recreate the hub"
        );
    }

    #[test]
    fn detached_disk_commit_supersedes_evicted_retained_projection_on_recontact() {
        let (_dir, doc) = temp_doc("hub-detached-commit.md");
        let file_str = doc.display().to_string();
        seed_live_reliable_sync_open(&file_str);
        let document_hash = agent_doc_fs::document_state_hash(&doc).unwrap();
        let identity = "intellij:hub-detached-commit";

        register_replica_for_file(&doc, identity)
            .unwrap()
            .expect("the live editor should attach");
        let retained = with_hub(&doc, |hub| hub.canonical_text()).unwrap();
        assert!(deregister_replica_for_file(&doc, identity).unwrap());
        assert!(
            !hub_is_allocated_for_test(&document_hash),
            "an empty hub already matching disk should be evicted"
        );

        let detached_commit = format!("{retained}\nnewer detached response\n");
        std::fs::write(&doc, &detached_commit).unwrap();

        register_replica_for_file(&doc, "intellij:hub-detached-commit-recontact")
            .unwrap()
            .expect("re-contact should attach to the durable generation");
        with_hub(&doc, |hub| {
            assert_eq!(hub.canonical_text(), detached_commit);
            assert_ne!(hub.canonical_text(), retained);
        })
        .unwrap();
    }

    #[test]
    fn cp_relay_write_requires_current_canonical_baseline() {
        let (_dir, doc) = temp_doc("cp-baseline.md");
        let file_str = doc.display().to_string();
        seed_live_reliable_sync_open(&file_str);
        register_replica_for_file(&doc, "intellij:cp-baseline")
            .unwrap()
            .expect("editor replica should attach");

        let err = apply_cp_write_for_file(
            &doc,
            "stale baseline\n",
            "stale baseline\n### Re: no — gpt-5\n\nNo.\n",
            "test_cp_relay",
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("recovery=retry_crdt_merge"),
            "stale baseline must fail closed before relay mutation: {err:#}"
        );
        with_hub(&doc, |hub| {
            assert!(hub.canonical_text().contains("body"));
            assert_eq!(
                hub.pending_updates(mint_client_id("intellij:cp-baseline"))
                    .unwrap()
                    .len(),
                0
            );
        })
        .unwrap();
    }

    #[test]
    fn cp_relay_write_zero_live_editors_keeps_doc_op_canonical_authority() {
        // The document-op plane feeds canonical independently of relay-member
        // liveness. Zero live members must not demote an existing hub to disk.
        let (_dir, doc) = temp_doc("cp-stale-lease.md");
        let file_str = doc.display().to_string();
        seed_live_reliable_sync_open(&file_str);
        register_replica_for_file(&doc, "intellij:cp-stale")
            .unwrap()
            .expect("editor replica should attach");
        let baseline = match current_text_for_file(&doc).unwrap() {
            CurrentText::Current { text, .. } => text,
            other => panic!("expected relay current text, got {other:?}"),
        };
        // The member goes offline while the durable Open fact remains live.
        let client_id = mint_client_id("intellij:cp-stale");
        with_hub(&doc, |hub| {
            assert!(
                hub.disconnect(client_id),
                "disconnect should mark member offline"
            );
            assert_eq!(
                hub.live_count(),
                0,
                "editor disconnected -> zero live editors"
            );
        })
        .unwrap();

        let next = format!("{baseline}\n### Re: current — gpt-5\n\nCanonical authority.\n");
        let result = apply_cp_write_for_file(&doc, &baseline, &next, "test_cp_relay")
            .expect("zero-live canonical write should pass its CAS")
            .expect("an existing doc-op canonical must not demote to disk");
        assert!(result.applied);
        assert_eq!(result.live_editors, 0);
        with_hub(&doc, |hub| assert_eq!(hub.canonical_text(), next)).unwrap();
    }

    #[test]
    fn detached_cp_write_fences_reattach_and_is_exactly_once() {
        let (_dir, doc) = temp_doc("cp-coordinated-detach.md");
        let file_str = doc.display().to_string();
        seed_live_reliable_sync_open(&file_str);
        let identity = "intellij:cp-coordinated-detach";
        register_replica_for_file(&doc, identity)
            .unwrap()
            .expect("editor replica should attach");
        let baseline = match current_text_for_file(&doc).unwrap() {
            CurrentText::Current { text, .. } => text,
            other => panic!("expected relay current text, got {other:?}"),
        };
        let target = format!("{baseline}\ncoordinated transfer\n");

        let error =
            apply_detached_cp_write_for_file(&doc, &baseline, &target, "test_coordinated_detach")
                .unwrap_err();
        assert!(
            format!("{error:#}").contains("coordinated_detach_lost"),
            "a raced live replica must refuse the canonical mutation: {error:#}"
        );
        with_hub(&doc, |hub| assert_eq!(hub.canonical_text(), baseline)).unwrap();

        let client_id = mint_client_id(identity);
        with_hub(&doc, |hub| {
            assert!(hub.disconnect(client_id));
            assert_eq!(hub.live_count(), 0);
        })
        .unwrap();
        let first =
            apply_detached_cp_write_for_file(&doc, &baseline, &target, "test_coordinated_detach")
                .unwrap()
                .expect("the frozen document keeps its controller canonical");
        assert!(first.applied);
        assert_eq!(first.live_editors, 0);

        let replay = apply_detached_cp_write_for_file(
            &doc,
            &baseline,
            &target,
            "test_coordinated_detach_replay",
        )
        .unwrap()
        .expect("an exact replay remains on the canonical plane");
        assert!(!replay.applied);
        assert_eq!(replay.live_editors, 0);
        with_hub(&doc, |hub| assert_eq!(hub.canonical_text(), target)).unwrap();
        assert_eq!(
            std::fs::read_to_string(&doc).unwrap(),
            baseline,
            "the relay transition alone must not silently promote disk authority"
        );
    }

    #[test]
    fn cp_relay_write_queues_editor_pull_without_file_ipc_sidecar() {
        let (_dir, doc) = temp_doc("cp-write.md");
        let file_str = doc.display().to_string();
        seed_live_reliable_sync_open(&file_str);
        register_replica_for_file(&doc, "intellij:cp-write")
            .unwrap()
            .expect("editor replica should attach");
        let current = match current_text_for_file(&doc).unwrap() {
            CurrentText::Current { text, .. } => text,
            other => panic!("expected relay current text, got {other:?}"),
        };
        let next = format!("{current}\n### Re: relay — gpt-5\n\nRecovered via relay.\n");

        let result = apply_cp_write_for_file(&doc, &current, &next, "test_cp_relay")
            .unwrap()
            .expect("attached CP relay write should apply");
        assert!(result.applied);
        assert_eq!(result.targets, 1);
        assert!(!result.delivery_converged);
        with_hub(&doc, |hub| {
            assert_eq!(hub.canonical_text(), next);
            let pending = hub
                .pending_updates(mint_client_id("intellij:cp-write"))
                .unwrap();
            assert_eq!(pending.len(), 1);
            assert_eq!(pending[0].origin, CANONICAL_CLIENT_ID);
        })
        .unwrap();
    }

    #[test]
    fn idempotent_cp_relay_retry_accepts_an_already_published_target_with_a_stale_base() {
        let (_dir, doc) = temp_doc("cp-write-retained-retry.md");
        let file_str = doc.display().to_string();
        seed_live_reliable_sync_open(&file_str);
        let identity = "intellij:cp-write-retained-retry";
        register_replica_for_file(&doc, identity)
            .unwrap()
            .expect("editor replica should attach");
        let baseline = match current_text_for_file(&doc).unwrap() {
            CurrentText::Current { text, .. } => text,
            other => panic!("expected relay current text, got {other:?}"),
        };
        let target = format!("{baseline}\nretained target awaiting editor visibility\n");

        let first = apply_cp_write_for_file(&doc, &baseline, &target, "test_retained_retry")
            .unwrap()
            .expect("first retained publication should apply");
        assert!(first.applied);
        assert!(!first.delivery_converged);

        let retry = apply_cp_write_for_file(&doc, &baseline, &target, "test_retained_retry")
            .unwrap()
            .expect("an already-published exact target must be an idempotent retry");
        assert!(!retry.applied);
        assert_eq!(retry.targets, 0);
        assert!(!retry.delivery_converged);
        with_hub(&doc, |hub| {
            assert_eq!(hub.canonical_text(), target);
            assert_eq!(
                hub.pending_updates(mint_client_id(identity)).unwrap().len(),
                1,
                "the retry must preserve the original unacked delivery frontier"
            );
        })
        .unwrap();
    }

    /// Regression for a retained binary-owned target restored through the
    /// editor/document-op frontier before its CP Effect ran. The CP replay is
    /// an idempotent text fixed point, but registration must still receive the
    /// exact editor cut as a binary-attributed ancestor so it can adopt the
    /// canonical without `ambiguous-retained-projection`.
    #[test]
    fn idempotent_retained_target_preserves_expected_cut_for_reattach() {
        let (_dir, doc) = temp_doc("retained-target-reattach.md");
        let file_str = doc.display().to_string();
        seed_live_reliable_sync_open(&file_str);
        let expected = std::fs::read_to_string(&doc).unwrap();
        let target = format!("{expected}\n- completed item\n");

        // Model the retained editor/document-op frontier: canonical already
        // holds the exact binary target, but no binary-write run survived it.
        with_hub(&doc, |hub| {
            *hub = RelayHub::from_text(CANONICAL_CLIENT_ID, &target);
            assert!(hub.binary_attributed_ancestors().is_empty());
        })
        .unwrap();

        let replay = apply_cp_write_for_file(
            &doc,
            &expected,
            &target,
            "retained_transition_projection_effect",
        )
        .unwrap()
        .expect("the retained target remains on the canonical plane");
        assert!(!replay.applied, "the exact target is a text fixed point");

        let identity = "intellij:retained-target-reattach";
        let registration = register_replica_for_file_incremental(&doc, identity, None)
            .unwrap()
            .expect("the editor replica should reattach");
        assert_eq!(
            registration.canonical_content_hash,
            agent_doc_hash::content_hash(&target)
        );
        assert!(
            registration
                .binary_attributed_ancestor_hashes
                .contains(&agent_doc_hash::content_hash(&expected)),
            "registration must prove the editor's expected cut is a safe ancestor: {:?}",
            registration.binary_attributed_ancestor_hashes,
        );
    }

    #[test]
    fn idempotent_cp_relay_write_preserves_the_acked_delivery_frontier() {
        let (_dir, doc) = temp_doc("cp-write-fixed-point.md");
        let file_str = doc.display().to_string();
        seed_live_reliable_sync_open(&file_str);
        let identity = "intellij:cp-write-fixed-point";
        register_replica_for_file(&doc, identity)
            .unwrap()
            .expect("editor replica should attach");

        let pull = pull_replica_updates_for_file(&doc, identity)
            .unwrap()
            .expect("registered editor should expose its initial delivery");
        for update in pull.updates {
            assert_eq!(
                observe_replica_projection_for_file(&doc, identity, &update.expected_content_hash,)
                    .unwrap(),
                Some(true),
            );
        }
        let current = match current_text_for_file(&doc).unwrap() {
            CurrentText::Current { text, .. } => text,
            other => panic!("expected relay current text, got {other:?}"),
        };
        let before = with_hub(&doc, |hub| {
            assert!(hub.delivery_converged());
            hub.delivery_snapshot()
        })
        .unwrap();

        let result = apply_cp_write_for_file(&doc, &current, &current, "test_cp_fixed_point")
            .unwrap()
            .expect("equal canonical CP write should resolve as a relay no-op");
        assert!(!result.applied);
        assert_eq!(result.update_bytes, 0);
        assert_eq!(result.targets, 0);
        assert!(result.delivery_converged);

        with_hub(&doc, |hub| {
            assert_eq!(hub.delivery_snapshot(), before);
            assert!(
                hub.pending_updates(mint_client_id(identity))
                    .unwrap()
                    .is_empty()
            );
            assert!(hub.delivery_converged());
        })
        .unwrap();
    }

    /// `#deliveryackcut`: a dead editor process is a WRONG cache entry, so it is
    /// removed outright — no zombie member, no tombstone. The member set is a
    /// cache of which replicas exist; reconciling it against pid liveness is
    /// invalidation, and re-registration is the refill.
    #[test]
    fn reconcile_removes_replicas_whose_editor_process_is_gone() {
        let (_dir, file) = temp_doc("reconcile-dead-pid.md");
        std::fs::write(&file, "# Session\n\nseed\n").unwrap();
        let file_str = file.display().to_string();
        seed_live_reliable_sync_open(&file_str);
        // A Zed LSP identity carries the sidecar pid, which is what
        // `dead_editor_replica_ids` reconciles against when the sidecar exits
        // while the Zed application itself remains alive.
        let identity = format!("zed-424242-abcd:{file_str}");
        let (client_id, _bootstrap) = register_replica_for_file(&file, &identity)
            .unwrap()
            .expect("replica should attach");
        assert!(with_hub(&file, |hub| hub.is_registered(client_id)).unwrap());

        // The editor process is gone: every pid reports dead.
        let outcome = reconcile_replicas_against_liveness_with(&file, |_pid| false).unwrap();
        assert_eq!(
            outcome.removed_dead,
            vec![client_id],
            "a replica whose process is gone must be removed from the cache"
        );
        assert!(
            outcome.live_unacked.is_empty(),
            "a removed replica is not awaiting refill"
        );
        assert!(
            !with_hub(&file, |hub| hub.is_registered(client_id)).unwrap(),
            "the stale entry must be gone, not parked as a zombie"
        );
        evict_hub_keeping_projection_for_test(&agent_doc_fs::document_state_hash(&file).unwrap());
    }

    #[test]
    fn cp_relay_write_recovers_missing_replica_from_retained_projection() {
        // Editor attached (authority) but this process has NO registered relay
        // replica — the transient gap after a controller recycle / editor restart
        // that made JB `Compact Exchange` hard-fail with
        // `crdt_cp_write ... no registered replica yet` (#cpcwritemissingreplica).
        // With the keyed controller projection, the write must recreate the
        // disposable hub and apply rather than aborting.
        let (_dir, doc) = temp_doc("cp-missing-replica.md");
        let file_str = doc.display().to_string();
        seed_live_reliable_sync_open(&file_str);
        register_replica_for_file(&doc, "intellij:cp-recover")
            .unwrap()
            .expect("editor replica should attach");
        let current = match current_text_for_file(&doc).unwrap() {
            CurrentText::Current { text, .. } => text,
            other => panic!("expected relay current text, got {other:?}"),
        };
        // Evict only the relay membership object. The controller's Lazily target
        // remains and is the sole recovery input.
        let hash = agent_doc_fs::document_state_hash(&doc).unwrap();
        assert!(
            evict_hub_keeping_projection_for_test(&hash),
            "test setup should evict the live hub"
        );
        assert!(
            agent_doc_snapshot_io::load_crdt_recovery_projection(&doc)
                .unwrap()
                .is_none(),
            "relay recovery must not depend on a CRDT sidecar"
        );

        let next = format!("{current}\n### Re: recovered — gpt-5\n\nAfter recycle.\n");
        let result = apply_cp_write_for_file(&doc, &current, &next, "test_cp_relay")
            .unwrap()
            .expect("missing-replica CP write should recover from Lazily and apply");
        assert!(result.applied);
        with_hub(&doc, |hub| assert_eq!(hub.canonical_text(), next)).unwrap();
    }

    /// `#replica-structure-guard`: a connected editor whose merged update
    /// structurally breaks the canonical (here, tombstoning the
    /// `<!-- /agent:done -->` close marker so `agent:done` is left unclosed)
    /// must not be able to make that text authoritative. Regression for the
    /// 2026-08-06 agent-doc-bugs2.md wedge where a JetBrains replica_update left
    /// the canonical missing its close marker.
    ///
    /// `#componentownclose`: the guard used to restore the clean pre-update
    /// text and force the editor to re-project it, which reverts operator text
    /// whenever the operator made the edit. Now the editor buffer is kept and
    /// the canonical is fenced: not current text, not committable, diagnostic
    /// shown.
    #[test]
    fn relay_update_that_corrupts_canonical_structure_is_fenced_not_reverted() {
        let (_dir, doc) = temp_doc("replica-structure-guard.md");
        let body = concat!(
            "---\nagent_doc_format: template\nagent_doc_write: crdt\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ operator prompt\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:done -->\n",
            "<!-- completed work archived in tasks/x.done.md -->\n",
            "<!-- /agent:done -->\n",
        );
        std::fs::write(&doc, body).unwrap();
        std::fs::create_dir_all(doc.parent().unwrap().join(".agent-doc/logs")).unwrap();
        let file_str = doc.display().to_string();
        seed_live_reliable_sync_open(&file_str);
        let identity = "intellij:stale-truncated-buffer";
        let (client_id, bootstrap) =
            register_replica_for_file_with_liveness(&doc, identity, |_| true)
                .unwrap()
                .expect("editor replica should attach");
        // The canonical is structurally clean before the corrupting push.
        with_hub(&doc, |hub| {
            assert!(
                agent_doc_element::element::structural_corruption_reason(&hub.canonical_text())
                    .is_none()
            );
        })
        .unwrap();

        // The editor's replica mirrors the clean canonical. Simulate a stale /
        // truncated editor buffer by tombstoning the close marker, then diffing
        // out the corrupting delta exactly as a real plugin would.
        let editor =
            agent_doc_merge::crdt_sync::ReplicaState::from_encoded(client_id, &bootstrap).unwrap();
        let frontier = editor.state_vector();
        let close = "<!-- /agent:done -->";
        let byte_off = editor.text().find(close).unwrap();
        let char_off = editor.text()[..byte_off].chars().count() as u32;
        let char_len = close.chars().count() as u32;
        editor.apply_local_edit(char_off, char_len, "");
        assert!(agent_doc_element::element::structural_corruption_reason(&editor.text()).is_some());
        let corrupting_delta = editor.diff(&frontier).unwrap();

        relay_replica_update_for_file(&doc, identity, &corrupting_delta)
            .unwrap()
            .expect("corrupting relay update is handled, not a transport error");

        // The editor's text is kept, but the broken canonical is fenced: it
        // is neither a committable cut nor readable current text.
        with_hub(&doc, |hub| {
            assert_eq!(hub.canonical_text(), editor.text());
            assert!(
                !hub.awaits_canonical_projection(client_id),
                "the editor must not be forced to re-project over its buffer"
            );
            assert!(hub.component_structure_fenced());
            assert!(!hub.commit_barrier_ready().unwrap());
        })
        .unwrap();
        assert_eq!(
            current_text_for_file_with_authority(&doc, CrdtAuthority::MultiReplica).unwrap(),
            CurrentText::EditorSyncPending,
        );

        // The refusal is audited.
        let ops_log =
            std::fs::read_to_string(doc.parent().unwrap().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            ops_log.contains(LIVE_STRUCTURE_FENCED_EVENT),
            "ops.log must audit the fenced update:\n{ops_log}"
        );
        assert!(!ops_log.contains("crdt_replica_update_corruption_rejected"));
        // `#componentownclose`: and the operator is told at ingest, in the
        // editor status diagnostic, which markers the edit broke.
        assert!(
            ops_log.contains("crdt_replica_update_component_markers_removed"),
            "{ops_log}"
        );
        let status =
            agent_doc_controller::editor_route_error::editor_route_error_path_for_file(&doc)
                .unwrap();
        let diagnostic = std::fs::read_to_string(&status).unwrap();
        assert!(
            diagnostic.starts_with(RESEED_STRUCTURE_REFUSAL_HEADER),
            "{diagnostic}"
        );
        assert!(!diagnostic.contains("parse_error: "), "{diagnostic}");
    }

    /// `#typingfencerevert`: an operator typing an opening code fence inside
    /// `exchange` leaves the document transiently unparseable (the fence
    /// swallows `<!-- /agent:exchange -->`) without deleting any marker. That
    /// is operator text, not a stale buffer: the guard must keep it rather than
    /// restore the canonical and reproject over the operator's typing.
    #[test]
    fn relay_update_opening_code_fence_is_operator_text_not_corruption() {
        let (_dir, doc) = temp_doc("replica-structure-guard-fence.md");
        let body = concat!(
            "---\nagent_doc_format: template\nagent_doc_write: crdt\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "Fix api.md issue\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:done -->\n",
            "<!-- /agent:done -->\n",
        );
        std::fs::write(&doc, body).unwrap();
        std::fs::create_dir_all(doc.parent().unwrap().join(".agent-doc/logs")).unwrap();
        let file_str = doc.display().to_string();
        seed_live_reliable_sync_open(&file_str);
        let identity = "intellij:operator-typing-fence";
        let (client_id, bootstrap) =
            register_replica_for_file_with_liveness(&doc, identity, |_| true)
                .unwrap()
                .expect("editor replica should attach");

        let editor =
            agent_doc_merge::crdt_sync::ReplicaState::from_encoded(client_id, &bootstrap).unwrap();
        let frontier = editor.state_vector();
        let anchor = "Fix api.md issue\n";
        let byte_off = editor.text().find(anchor).unwrap() + anchor.len();
        let char_off = editor.text()[..byte_off].chars().count() as u32;
        editor.apply_local_edit(char_off, 0, "```\n");
        assert!(
            agent_doc_element::element::structural_corruption_reason(&editor.text())
                .is_some_and(|reason| reason.starts_with("parse_error:")),
            "fixture: the half-typed fence must make the document unparseable"
        );
        let typing_delta = editor.diff(&frontier).unwrap();

        relay_replica_update_for_file(&doc, identity, &typing_delta)
            .unwrap()
            .expect("operator typing is relayed, not a transport error");

        with_hub(&doc, |hub| {
            let canonical = hub.canonical_text();
            assert!(
                canonical.contains("Fix api.md issue\n```\n"),
                "the operator's typed fence must survive:\n{canonical}"
            );
            assert!(
                !hub.awaits_canonical_projection(client_id),
                "the typing editor must not be forced to reproject over its buffer"
            );
        })
        .unwrap();
        let ops_log =
            std::fs::read_to_string(doc.parent().unwrap().join(".agent-doc/logs/ops.log"))
                .unwrap_or_default();
        assert!(
            !ops_log.contains(LIVE_STRUCTURE_FENCED_EVENT),
            "operator typing must not be audited as corruption:\n{ops_log}"
        );
    }

    /// GH #239 fixture: a template document whose `backlog` opening marker
    /// carries attributes, attached to one live editor replica.
    fn marker_edit_fixture(
        name: &str,
        identity: &str,
    ) -> (
        tempfile::TempDir,
        std::path::PathBuf,
        u64,
        agent_doc_merge::crdt_sync::ReplicaState,
        String,
    ) {
        let (dir, doc) = temp_doc(name);
        let body = concat!(
            "---\nagent_doc_format: template\nagent_doc_write: crdt\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ operator prompt\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:backlog priority queue -->\n",
            "- [ ] first item\n",
            "<!-- /agent:backlog -->\n",
        );
        std::fs::write(&doc, body).unwrap();
        std::fs::create_dir_all(doc.parent().unwrap().join(".agent-doc/logs")).unwrap();
        assert!(
            agent_doc_element::element::structural_corruption_reason(body).is_none(),
            "fixture: the starting document must parse"
        );
        seed_live_reliable_sync_open(&doc.display().to_string());
        let (client_id, bootstrap) =
            register_replica_for_file_with_liveness(&doc, identity, |_| true)
                .unwrap()
                .expect("editor replica should attach");
        let editor =
            agent_doc_merge::crdt_sync::ReplicaState::from_encoded(client_id, &bootstrap).unwrap();
        assert_eq!(editor.text(), body, "fixture: editor mirrors the canonical");
        (dir, doc, client_id, editor, body.to_string())
    }

    /// Apply one editor keystroke (`delete_len` chars at char `offset`, then
    /// `insert`) and relay exactly that delta, as the plugin does per burst.
    /// Asserts the relay kept the operator's text: canonical equals the
    /// editor buffer and the editor was not forced to reproject.
    fn relay_operator_keystroke(
        doc: &Path,
        identity: &str,
        client_id: u64,
        editor: &agent_doc_merge::crdt_sync::ReplicaState,
        offset: u32,
        delete_len: u32,
        insert: &str,
    ) {
        let frontier = editor.state_vector();
        editor.apply_local_edit(offset, delete_len, insert);
        let delta = editor.diff(&frontier).unwrap();
        relay_replica_update_for_file(doc, identity, &delta)
            .unwrap()
            .expect("operator typing is relayed, not a transport error");
        let typed = editor.text();
        with_hub(doc, |hub| {
            assert_eq!(
                hub.canonical_text(),
                typed,
                "the relay must hold exactly what the operator typed"
            );
            assert!(
                !hub.awaits_canonical_projection(client_id),
                "the typing editor must not be forced to reproject over its buffer:\n{typed}"
            );
        })
        .unwrap();
    }

    fn char_offset_of_text(doc_text: &str, needle: &str) -> u32 {
        let byte_off = doc_text
            .find(needle)
            .unwrap_or_else(|| panic!("fixture: {needle:?} not found"));
        doc_text[..byte_off].chars().count() as u32
    }

    fn assert_no_corruption_rejected(doc: &Path) {
        let ops_log =
            std::fs::read_to_string(doc.parent().unwrap().join(".agent-doc/logs/ops.log"))
                .unwrap_or_default();
        assert!(
            !ops_log.contains(LIVE_STRUCTURE_FENCED_EVENT),
            "operator marker edits must not be audited as corruption:\n{ops_log}"
        );
    }

    /// GH #239 case 1: the operator deletes the component name and attributes
    /// out of `<!-- agent:backlog priority queue -->` and retypes them one
    /// character at a time. Every intermediate state is operator text even
    /// though several do not parse (`invalid component name: ''`, then a
    /// closing marker whose opener has a different name). The relay must never
    /// restore the old line under the keystrokes, and the final marker must hold
    /// the retyped text exactly once — not `backlog priority queue backlog
    /// priority queue`.
    #[test]
    fn relay_update_retyping_a_component_opening_marker_is_operator_text() {
        let identity = "intellij:retype-backlog-marker";
        let (_dir, doc, client_id, editor, body) =
            marker_edit_fixture("marker-edit-retype.md", identity);
        let typed = "backlog priority queue";
        let name_off = char_offset_of_text(&body, "backlog priority queue -->");

        relay_operator_keystroke(
            &doc,
            identity,
            client_id,
            &editor,
            name_off,
            typed.chars().count() as u32,
            "",
        );
        assert!(
            editor.text().contains("<!-- agent: -->\n"),
            "fixture: the name and attributes are deleted, the marker's frame kept"
        );
        assert!(
            agent_doc_element::element::structural_corruption_reason(&editor.text())
                .is_some_and(|reason| reason.starts_with("parse_error:")),
            "fixture: an empty component name must make the document unparseable"
        );

        for (index, ch) in typed.chars().enumerate() {
            relay_operator_keystroke(
                &doc,
                identity,
                client_id,
                &editor,
                name_off + index as u32,
                0,
                &ch.to_string(),
            );
        }

        with_hub(&doc, |hub| {
            let canonical = hub.canonical_text();
            assert_eq!(
                canonical, body,
                "the retyped marker must equal what was typed"
            );
            assert_eq!(
                canonical.matches("priority queue").count(),
                1,
                "the marker text must appear exactly once:\n{canonical}"
            );
        })
        .unwrap();
        assert_no_corruption_rejected(&doc);
    }

    /// GH #239 case 1, attribute edit: the operator deletes only the name
    /// (`backlog` -> empty, leaving the attributes), then changes the attributes
    /// while the name is still missing, then retypes the name. The committed
    /// marker carries the new attributes once.
    #[test]
    fn relay_update_editing_marker_attributes_mid_rename_is_operator_text() {
        let identity = "intellij:rename-backlog-marker";
        let (_dir, doc, client_id, editor, body) =
            marker_edit_fixture("marker-edit-attrs.md", identity);
        let name_off = char_offset_of_text(&body, "backlog priority queue -->");

        relay_operator_keystroke(&doc, identity, client_id, &editor, name_off, 7, "");
        assert!(editor.text().contains("<!-- agent: priority queue -->\n"));
        assert_eq!(
            agent_doc_element::element::structural_corruption_reason(&editor.text()).as_deref(),
            Some("parse_error: invalid component name in tag 'agent:' at line 10"),
            "fixture: reproduces the case-1 logged reason"
        );
        // Drop ` queue`, one backspace at a time, from the end of the attributes.
        let attrs_end = char_offset_of_text(&editor.text(), " -->\n- [ ] first item");
        for step in 1..=" queue".len() as u32 {
            relay_operator_keystroke(&doc, identity, client_id, &editor, attrs_end - step, 1, "");
        }
        for (index, ch) in "backlog".chars().enumerate() {
            relay_operator_keystroke(
                &doc,
                identity,
                client_id,
                &editor,
                name_off + index as u32,
                0,
                &ch.to_string(),
            );
        }

        let expected = body.replace(
            "<!-- agent:backlog priority queue -->",
            "<!-- agent:backlog priority -->",
        );
        with_hub(&doc, |hub| assert_eq!(hub.canonical_text(), expected)).unwrap();
        assert!(agent_doc_element::element::structural_corruption_reason(&expected).is_none());
        assert_no_corruption_rejected(&doc);
    }

    /// GH #239 case 2: one stray keystroke inside the opening marker's `<!--`
    /// (`<!-?-`) makes the closing marker unmatched. It is a one-key operator
    /// slip, not a stale buffer: the relay keeps it, and the next keystroke that
    /// deletes it converges back to the original text with no quarantine.
    #[test]
    fn relay_update_stray_keystroke_inside_marker_prefix_is_operator_text() {
        let identity = "intellij:marker-prefix-slip";
        let (_dir, doc, client_id, editor, body) =
            marker_edit_fixture("marker-edit-slip.md", identity);
        let slip_off = char_offset_of_text(&body, "<!-- agent:backlog") + 3;

        relay_operator_keystroke(&doc, identity, client_id, &editor, slip_off, 0, "?");
        assert!(
            editor
                .text()
                .contains("<!-?- agent:backlog priority queue -->\n")
        );
        assert_eq!(
            agent_doc_element::element::structural_corruption_reason(&editor.text()).as_deref(),
            Some(
                "parse_error: closing tag '/agent:backlog' for component 'backlog' without matching opening tag 'agent:backlog' (closing marker at line 12)"
            ),
            "fixture: reproduces the case-2 logged reason"
        );
        relay_operator_keystroke(&doc, identity, client_id, &editor, slip_off, 1, "");

        with_hub(&doc, |hub| assert_eq!(hub.canonical_text(), body)).unwrap();
        assert_no_corruption_rejected(&doc);
    }

    /// GH #239 keeps the stale-buffer guard: an editor update that deletes a
    /// whole opening marker LINE (text and newline, nothing in its place) is
    /// still caught. Since `#componentownclose` gap 2 it is fenced (kept in the
    /// editor, never adopted or committed) rather than restored over the
    /// editor, and restoring the line in the editor releases the fence.
    #[test]
    fn relay_update_deleting_a_whole_marker_line_is_fenced_until_restored() {
        let identity = "intellij:stale-buffer-drops-marker-line";
        let (_dir, doc, client_id, editor, body) =
            marker_edit_fixture("marker-edit-line-drop.md", identity);
        let line = "<!-- agent:backlog priority queue -->\n";
        let frontier = editor.state_vector();
        editor.apply_local_edit(
            char_offset_of_text(&body, line),
            line.chars().count() as u32,
            "",
        );
        assert!(
            agent_doc_element::element::structural_corruption_reason(&editor.text())
                .is_some_and(|reason| reason.starts_with("parse_error:"))
        );
        let delta = editor.diff(&frontier).unwrap();
        relay_replica_update_for_file(&doc, identity, &delta)
            .unwrap()
            .expect("corrupting relay update is handled, not a transport error");

        let dropped = editor.text();
        with_hub(&doc, |hub| {
            assert_eq!(
                hub.canonical_text(),
                dropped,
                "the editor's text is kept, not reverted"
            );
            assert!(!hub.awaits_canonical_projection(client_id));
            assert!(hub.component_structure_fenced());
            assert!(!hub.commit_barrier_ready().unwrap());
        })
        .unwrap();
        let ops_log =
            std::fs::read_to_string(doc.parent().unwrap().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(ops_log.contains(LIVE_STRUCTURE_FENCED_EVENT));

        // The operator retypes the marker line: adopted, fence released.
        relay_operator_keystroke(
            &doc,
            identity,
            client_id,
            &editor,
            char_offset_of_text(&body, line),
            0,
            line,
        );
        with_hub(&doc, |hub| {
            assert_eq!(hub.canonical_text(), body);
            assert!(!hub.component_structure_fenced());
            assert!(hub.commit_barrier_ready().unwrap());
        })
        .unwrap();
    }

    /// The `#markerlineedit` discriminator in isolation: what the update deleted
    /// decides, not whether the old marker text still appears.
    #[test]
    fn update_removed_component_marker_keys_on_deleted_lines_not_changed_text() {
        let before = concat!(
            "intro text\n",
            "<!-- agent:backlog priority queue -->\n",
            "- [ ] item\n",
            "<!-- /agent:backlog -->\n",
        );
        // In-place edits: every one keeps some of the marker line's characters.
        for edited in [
            before.replace("agent:backlog priority", "agent: priority"),
            before.replace("<!-- agent:backlog", "<!-?- agent:backlog"),
            before.replace("backlog priority queue", ""),
            before.replace("intro text\n<!--", "intro text<!--"),
            before.replace(" priority queue -->", "\n priority queue -->"),
        ] {
            assert!(
                !update_removed_component_marker(before, &edited),
                "an in-place marker edit must not read as a removal:\n{edited}"
            );
        }
        // Removals: the marker line is deleted with nothing in its place, its
        // characters all tombstoned, or swallowed by a truncation.
        for removed in [
            before.replace("<!-- /agent:backlog -->\n", ""),
            before.replace("<!-- /agent:backlog -->", ""),
            before.replace("<!-- agent:backlog priority queue -->", "new text"),
            "intro te".to_string(),
            before.replace("- [ ] item\n<!-- /agent:backlog -->\n", "- [ ] it"),
        ] {
            assert!(
                update_removed_component_marker(before, &removed),
                "a deleted marker line must read as a removal:\n{removed}"
            );
        }
        // No marker lost by count: typing elsewhere (e.g. a fence) never counts.
        assert!(!update_removed_component_marker(
            before,
            &before.replace("intro text\n", "intro text\n```\n"),
        ));
    }

    /// Any-heading prefix: a heading-prefixed opener line is a marker line for
    /// the `#markerlineedit` discriminator, so deleting it reads as a removal
    /// while retyping its heading text stays an in-place operator edit.
    #[test]
    fn update_removed_component_marker_counts_heading_prefixed_openers() {
        let before = concat!(
            "intro text\n",
            "## Queue: Main <!-- agent:run id=\"main\" subagents priority go -->\n",
            "- ship it\n",
            "<!-- /agent:run -->\n",
        );
        assert!(is_component_marker_line(
            "## Queue: Main <!-- agent:run id=\"main\" subagents priority go -->"
        ));
        assert!(!is_component_marker_line("Queue: Main <!-- agent:run -->"));
        assert!(!is_component_marker_line(
            "## Queue: Main <!-- /agent:run -->"
        ));
        assert!(!update_removed_component_marker(
            before,
            &before.replace("Queue: Main", "Queue: Mains"),
        ));
        assert!(update_removed_component_marker(
            before,
            &before.replace(
                "## Queue: Main <!-- agent:run id=\"main\" subagents priority go -->\n",
                ""
            ),
        ));
    }

    /// A ~1 MB session document: frontmatter, a queue, and a long exchange.
    fn keystroke_scale_session_document() -> String {
        let mut doc = String::from(
            "---\nagent_doc_session: keystroke-scale\n---\n\n<!-- agent:queue -->\n- ship it\n<!-- /agent:queue -->\n\n<!-- agent:exchange -->\n",
        );
        let mut index = 0usize;
        while doc.len() < 1_000_000 {
            doc.push_str(&format!(
                "### Re: row {index}\n\nProse with **bold**, `code`, and _emphasis_ number {index}.\n\n"
            ));
            index += 1;
        }
        doc.push_str("<!-- /agent:exchange -->\n");
        doc
    }

    /// `#keystrokeproportional`: a one-character operator edit far from every
    /// marker must not run the whole-document structural check. On the 1 MB
    /// sdk-dev.md the relay ran it twice per keystroke (about 25 ms each in
    /// release, ~550 ms per update in a debug build).
    #[test]
    fn one_character_prose_edit_skips_the_whole_document_marker_check() {
        let before = keystroke_scale_session_document();
        let offset = before.find("number 2000.").unwrap();
        let mut after = before.clone();
        after.insert(offset, 'x');
        let deleted = before.replacen("number 2000.", "number 200.", 1);

        let evaluations =
            agent_doc_element::element::structural_corruption_evaluations_on_this_thread();
        assert_eq!(edit_removed_component_marker(&before, &after), None);
        assert_eq!(edit_removed_component_marker(&after, &before), None);
        assert_eq!(edit_removed_component_marker(&before, &deleted), None);
        assert_eq!(edit_removed_component_marker(&before, &before), None);
        assert_eq!(
            agent_doc_element::element::structural_corruption_evaluations_on_this_thread()
                - evaluations,
            0,
            "a prose keystroke must not parse the whole document"
        );

        // The verdict for a real removal is unchanged.
        let removed = before.replacen("<!-- /agent:queue -->\n", "", 1);
        assert!(
            edit_removed_component_marker(&before, &removed)
                .is_some_and(|reason| reason.starts_with("parse_error:")),
            "deleting a close marker must still read as a removal"
        );
    }

    /// The changed-line window: lines wholly inside the common prefix or suffix
    /// are never consulted, a marker line the edit touches (even one character
    /// of it, or across a line join) always is.
    #[test]
    fn changed_lines_hold_component_marker_widens_to_whole_lines() {
        let before = "intro\n<!-- agent:queue -->\n- a\n<!-- /agent:queue -->\ntail\n";
        assert!(!changed_lines_hold_component_marker(before, before));
        assert!(!changed_lines_hold_component_marker(
            before,
            &before.replace("\n- a\n", "\n- ab\n")
        ));
        assert!(!changed_lines_hold_component_marker(
            before,
            &before.replace("intro", "intr")
        ));
        assert!(!changed_lines_hold_component_marker(
            before,
            &format!("{before}more\n")
        ));
        assert!(changed_lines_hold_component_marker(
            before,
            &before.replace("<!-- /agent:queue -->\n", "")
        ));
        assert!(changed_lines_hold_component_marker(
            before,
            &before.replace("- a\n<!--", "- a<!--")
        ));
        assert!(changed_lines_hold_component_marker(
            before,
            &before.replace("queue -->\ntail", "queue --\ntail")
        ));
        assert!(changed_lines_hold_component_marker(before, "intro\n"));
        // Multi-byte text around the edit keeps the window on char boundaries.
        let unicode = "⟦a⟧\n<!-- agent:queue -->\n- ⟦b⟧\n<!-- /agent:queue -->\n";
        assert!(!changed_lines_hold_component_marker(
            unicode,
            &unicode.replace("⟦b⟧", "⟦c⟧")
        ));
        assert!(changed_lines_hold_component_marker(
            unicode,
            &unicode.replace("- ⟦b⟧\n<!-- /agent:queue -->\n", "- ⟦b⟧\n")
        ));
    }

    #[test]
    fn cyclic_replica_update_is_quarantined_without_mutating_canonical() {
        let (_dir, doc) = temp_doc("replica-cycle-guard.md");
        let file_str = doc.display().to_string();
        seed_live_reliable_sync_open(&file_str);
        let identity = "intellij:cyclic-update";
        let (client_id, _) = register_replica_for_file_with_liveness(&doc, identity, |_| true)
            .unwrap()
            .expect("editor replica should attach");
        let canonical_before = with_hub(&doc, |hub| hub.canonical_text()).unwrap();
        let malformed = serde_json::to_vec(&serde_json::json!([{
            "id": { "counter": 9, "peer": client_id },
            "ch": "x",
            "origin": { "counter": 9, "peer": client_id },
            "deleted": null
        }]))
        .unwrap();

        let quarantined = relay_replica_update_for_file(&doc, identity, &malformed)
            .unwrap()
            .expect("invalid graph should be handled as a quarantined no-op");
        assert!(quarantined.update.is_empty());
        assert!(quarantined.targets.is_empty());
        with_hub(&doc, |hub| {
            assert_eq!(hub.canonical_text(), canonical_before);
            assert!(
                hub.awaits_canonical_projection(client_id),
                "the invalid replica must receive a clean canonical projection"
            );
        })
        .unwrap();
        let ops_log =
            std::fs::read_to_string(doc.parent().unwrap().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(ops_log.contains("crdt_replica_update_invalid_graph_rejected"));
    }

    /// Simulate the execve handoff: the replacement controller process has no
    /// relay and no retained projection for the document.
    fn drop_controller_state_for_test(doc: &Path) {
        let hash = agent_doc_fs::document_state_hash(doc).unwrap();
        hub_registry().lock().remove(&hash);
        let projections = retained_canonical_projections();
        projections.values.remove(&projections.ctx, &hash);
    }

    /// `#editorauth3` regression: replay of src/haiven-dev/tasks/api.md
    /// 2026-09-29 15:35. The operator typed; the update reached a replacement
    /// controller before the editor re-registered; the controller seeded a
    /// relay from disk, quarantined the typing, projected disk over the editor,
    /// and the re-registration then adopted that stale canonical. The editor is
    /// the top rung of the authority ladder, so its text must survive.
    #[test]
    fn relay_update_after_handoff_reseeds_from_the_editor_not_disk() {
        let (_dir, doc) = temp_doc("relay-lazy-projection.md");
        let file_str = doc.display().to_string();
        seed_live_reliable_sync_open(&file_str);
        let identity = "intellij:lazy-projection";
        let (client_id, bootstrap) = register_replica_for_file(&doc, identity)
            .unwrap()
            .expect("editor replica should attach");
        let disk_text = std::fs::read_to_string(&doc).unwrap();

        let editor =
            agent_doc_merge::crdt_sync::ReplicaState::from_encoded(client_id, &bootstrap).unwrap();
        let frontier = editor.state_vector();
        let end = editor.text().chars().count() as u32;
        editor.apply_local_edit(end, 0, "\nOPERATOR TYPING ACKED BEFORE HANDOFF\n");
        let typed_delta = editor.diff(&frontier).unwrap();

        drop_controller_state_for_test(&doc);
        let outcome = relay_replica_update_for_file(&doc, identity, &typed_delta)
            .unwrap()
            .expect("a cold relay update is handled, not a transport error");
        assert!(outcome.update.is_empty());
        assert!(outcome.targets.is_empty());
        with_hub(&doc, |hub| {
            assert!(
                !hub.is_registered(client_id),
                "the cold update must not attach the editor as a projection consumer"
            );
            assert!(!hub.controller_projection_established());
            assert_eq!(hub.canonical_text(), disk_text);
        })
        .unwrap();
        let ops_log =
            std::fs::read_to_string(doc.parent().unwrap().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(ops_log.contains("crdt_replica_update_editor_reseed_requested"));
        assert!(
            !ops_log.contains("crdt_replica_update_quarantined"),
            "operator typing must not be quarantined behind a disk projection:\n{ops_log}"
        );

        let registration =
            register_replica_for_file_incremental(&doc, identity, Some(&editor.state_vector()))
                .unwrap()
                .expect("the editor re-registers with its retained frontier");
        assert!(registration.retained_replica_reseed_pending);
        assert!(!registration.canonical_projection_retained);
        assert!(registration.incremental);
        assert!(
            registration.bootstrap.is_empty(),
            "no canonical text may be handed to the editor to adopt over its buffer"
        );

        let reseed = editor.diff(&registration.canonical_state_vector).unwrap();
        relay_replica_update_for_file(&doc, identity, &reseed)
            .unwrap()
            .expect("the editor's retained state reseeds the relay");
        with_hub(&doc, |hub| {
            assert_eq!(hub.canonical_text(), editor.text());
            assert!(!hub.retained_replica_reseed_pending());
            assert!(hub.pending_updates(client_id).unwrap().is_empty());
        })
        .unwrap();

        // Typing continues to merge forward in the reseeded lineage.
        let after_reseed = editor.state_vector();
        let end = editor.text().chars().count() as u32;
        editor.apply_local_edit(end, 0, "more typing\n");
        let next = editor.diff(&after_reseed).unwrap();
        let relayed = relay_replica_update_for_file(&doc, identity, &next)
            .unwrap()
            .expect("post-reseed typing relays");
        assert!(relayed.canonical_len > 0);
        with_hub(&doc, |hub| assert_eq!(hub.canonical_text(), editor.text())).unwrap();
    }

    /// `#editorauth3`: a bootstrap receipt is an obligation, not an update
    /// fence. The editor adopted the full bootstrap, so its typing is in this
    /// relay's lineage and merges forward before the receipt ACK arrives.
    #[test]
    fn typing_relays_while_a_bootstrap_receipt_is_outstanding() {
        let (_dir, doc) = temp_doc("receipt-not-fence.md");
        let file_str = doc.display().to_string();
        seed_live_reliable_sync_open(&file_str);
        let original = std::fs::read_to_string(&doc).unwrap();
        let (old_client_id, original_bootstrap) = register_replica_for_file(&doc, "intellij:rnf")
            .unwrap()
            .expect("initial editor attaches");
        let original_replica = agent_doc_merge::crdt_sync::ReplicaState::from_encoded(
            old_client_id,
            &original_bootstrap,
        )
        .unwrap();
        let updated = format!("{original}\ncontroller response awaiting visibility\n");
        apply_cp_write_for_file(&doc, &original, &updated, "test_receipt_not_fence")
            .unwrap()
            .expect("canonical write uses the live relay");

        let identity = "intellij:rnf:refresh-1";
        let registration = register_replica_for_file_incremental(
            &doc,
            identity,
            Some(&original_replica.state_vector()),
        )
        .unwrap()
        .expect("replacement registers");
        assert!(registration.canonical_projection_retained);
        let replacement = agent_doc_merge::crdt_sync::ReplicaState::from_encoded(
            registration.client_id,
            &registration.bootstrap,
        )
        .unwrap();
        with_hub(&doc, |hub| {
            assert!(hub.awaits_canonical_projection(registration.client_id));
            assert!(!hub.replica_updates_fenced(registration.client_id));
        })
        .unwrap();

        let frontier = replacement.state_vector();
        let end = replacement.text().chars().count() as u32;
        replacement.apply_local_edit(end, 0, "typed before the receipt ACK\n");
        let typed = replacement.diff(&frontier).unwrap();
        relay_replica_update_for_file(&doc, identity, &typed)
            .unwrap()
            .expect("typing relays");
        with_hub(&doc, |hub| {
            assert!(
                hub.canonical_text()
                    .contains("typed before the receipt ACK"),
                "in-lineage operator typing must not be quarantined"
            );
            assert_eq!(hub.canonical_text(), replacement.text());
        })
        .unwrap();
    }

    /// `#editorauth3`: a relay whose canonical differs from disk may hold an
    /// agent write that is not on disk yet, so it keeps authority. The editor
    /// gets the full bootstrap and its racing updates stay fenced until the
    /// projection is received.
    #[test]
    fn relay_ahead_of_disk_keeps_authority_over_a_retained_registration() {
        let (_dir, doc) = temp_doc("relay-ahead-of-disk.md");
        let file_str = doc.display().to_string();
        seed_live_reliable_sync_open(&file_str);
        let identity = "intellij:ahead-of-disk";
        let (client_id, bootstrap) = register_replica_for_file(&doc, identity)
            .unwrap()
            .expect("editor replica should attach");
        let editor =
            agent_doc_merge::crdt_sync::ReplicaState::from_encoded(client_id, &bootstrap).unwrap();
        let frontier = editor.state_vector();
        let end = editor.text().chars().count() as u32;
        editor.apply_local_edit(end, 0, "\nEDITOR TEXT\n");
        let editor_update = editor.encode_state();
        relay_replica_update_for_file(&doc, identity, &editor.diff(&frontier).unwrap())
            .unwrap()
            .expect("typing relays");

        // Evict the relay but keep its retained projection, which is ahead of disk.
        let hash = agent_doc_fs::document_state_hash(&doc).unwrap();
        assert!(evict_hub_keeping_projection_for_test(&hash));
        let registration =
            register_replica_for_file_incremental(&doc, identity, Some(&editor.state_vector()))
                .unwrap()
                .expect("registration-first recycle returns the controller bootstrap");
        assert!(registration.canonical_projection_retained);
        assert!(!registration.retained_replica_reseed_pending);
        with_hub(&doc, |hub| {
            assert!(hub.controller_projection_established());
            assert!(hub.replica_updates_fenced(client_id));
            assert!(hub.canonical_text().contains("EDITOR TEXT"));
        })
        .unwrap();
        let racing = relay_replica_update_for_file(&doc, identity, &editor_update)
            .unwrap()
            .expect("a racing update is handled");
        assert!(racing.update.is_empty());
    }

    /// `#editorauth3`: an unregistered editor whose update reaches a relay that
    /// already carries another live member does not outrank it; the existing
    /// canonical projection path still applies.
    #[test]
    fn cold_start_decision_prefers_the_editor_only_over_the_disk_rung() {
        use ColdStartReplicaUpdateDecision::*;
        assert_eq!(
            decide_cold_start_replica_update(true, true, false, false),
            Relay
        );
        assert_eq!(
            decide_cold_start_replica_update(true, false, false, false),
            ReprojectCanonical
        );
        assert_eq!(
            decide_cold_start_replica_update(true, true, true, false),
            ReprojectCanonical
        );
        assert_eq!(
            decide_cold_start_replica_update(false, false, false, true),
            RequestEditorReseed
        );
        assert_eq!(
            decide_cold_start_replica_update(false, true, false, false),
            ReprojectCanonical
        );
        // Registered members never reseed: they already joined this lineage.
        assert_eq!(
            decide_cold_start_replica_update(true, true, false, true),
            Relay
        );
    }

    #[test]
    fn cp_relay_write_without_projection_still_fails_closed_on_missing_replica() {
        // Missing replica AND no durable projection to recover from: the write must
        // still fail closed with the actionable "no registered replica yet" error
        // rather than fabricating a hub from raw disk.
        let (_dir, doc) = temp_doc("cp-no-projection.md");
        let file_str = doc.display().to_string();
        seed_live_reliable_sync_open(&file_str);
        let hash = agent_doc_fs::document_state_hash(&doc).unwrap();
        assert!(
            !hub_registry().lock().contains_key(&hash),
            "no hub should be allocated yet"
        );
        assert!(
            agent_doc_snapshot_io::load_crdt_recovery_projection(&doc)
                .unwrap()
                .is_none(),
            "no durable projection should exist"
        );

        let err = apply_cp_write_for_file(&doc, "baseline\n", "baseline\nmore\n", "test_cp_relay")
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("no registered replica yet"),
            "must fail closed without a projection to recover from: {err:#}"
        );
    }

    #[test]
    fn detached_commit_barrier_is_a_trivial_noop() {
        // Detached / GitAuthoritative: the barrier is trivially ready and NO hub is
        // allocated for the document — the headless commit path is untouched.
        let (_dir, doc) = temp_doc("detached.md");
        let hash = agent_doc_fs::document_state_hash(&doc).unwrap();
        assert!(commit_barrier_for_file_with_authority(
            &doc,
            CrdtAuthority::GitAuthoritative
        ));
        let registry = hub_registry().lock();
        assert!(
            !registry.contains_key(&hash),
            "the Detached path must not allocate a relay hub"
        );
    }

    #[test]
    fn detached_durable_checkpoint_skips_without_allocating_hub() {
        let (_dir, doc) = temp_doc("detached-checkpoint.md");
        let hash = agent_doc_fs::document_state_hash(&doc).unwrap();

        let outcome = checkpoint_durable_projection_for_file(&doc, "test_detached").unwrap();

        assert_eq!(outcome, DurableProjectionCheckpoint::Detached);
        assert!(
            !hub_registry().lock().contains_key(&hash),
            "detached checkpoint must not create a relay hub"
        );
        assert!(
            agent_doc_snapshot_io::load_crdt_recovery_projection(&doc)
                .unwrap()
                .is_none(),
            "detached checkpoint must not materialize a CRDT sidecar"
        );
    }

    #[test]
    fn detached_current_text_is_a_noop_and_allocates_no_hub() {
        let (_dir, doc) = temp_doc("detached-current.md");
        let hash = agent_doc_fs::document_state_hash(&doc).unwrap();
        let current = current_text_for_file_with_authority(&doc, CrdtAuthority::GitAuthoritative)
            .expect("detached current text should not fail");
        assert_eq!(current, CurrentText::Detached);
        assert!(
            !hub_is_allocated_for_test(&hash),
            "detached current-text reads must not seed a relay hub from disk"
        );
    }

    #[test]
    fn editor_attached_current_text_reads_relay_canonical_after_flush() {
        let (_dir, doc) = temp_doc("attached-current.md");
        let editor = mint_client_id("intellij:attached-current");
        with_hub(&doc, |hub| {
            hub.register(editor).unwrap();
            hub.local_edit(editor, 0, 0, "LIVE ").unwrap();
            assert!(
                !hub.canonical_text().starts_with("LIVE "),
                "the local editor op starts outside canonical"
            );
        })
        .unwrap();

        let current = current_text_for_file_with_authority(&doc, CrdtAuthority::MultiReplica)
            .expect("attached current text should read relay canonical");
        match current {
            CurrentText::Current {
                text, live_editors, ..
            } => {
                assert!(text.starts_with("LIVE "), "relay current text: {text:?}");
                assert_eq!(live_editors, 1);
            }
            other => panic!("expected relay current text, got {other:?}"),
        }
    }

    /// `#drainingpredecessorrelay` (GH #261): after a promoted handoff the
    /// predecessor's hub froze at the handoff instant but still witnessed
    /// `delivery_converged=true`, so in-process reads served the pre-handoff
    /// document as current. A retired root's hub is no longer authority: the
    /// read reports a missing replica and the embedded relay is unavailable, so
    /// callers ask the promoted controller instead.
    #[test]
    fn retired_relay_authority_never_serves_the_frozen_hub_as_current() {
        let (dir, doc) = temp_doc("retired-relay-authority.md");
        let (_other_dir, other) = temp_doc("still-authoritative.md");
        for file in [&doc, &other] {
            let editor = mint_client_id(&format!("intellij:{}", file.display()));
            with_hub(file, |hub| {
                hub.register(editor).unwrap();
                hub.local_edit(editor, 0, 0, "FROZEN ").unwrap();
            })
            .unwrap();
        }
        assert!(matches!(
            current_text_for_file_with_authority(&doc, CrdtAuthority::MultiReplica).unwrap(),
            CurrentText::Current {
                delivery_converged: true,
                ..
            }
        ));
        assert!(embedded_relay_is_available_for_file(&doc));

        retire_relay_authority_for_project(dir.path());

        assert!(relay_authority_retired_for_file(&doc));
        assert!(
            !embedded_relay_is_available_for_file(&doc),
            "in-process callers must route to the promoted controller"
        );
        assert_eq!(
            current_text_for_file_with_authority(&doc, CrdtAuthority::MultiReplica).unwrap(),
            CurrentText::EditorAttachedMissingReplica,
            "a retired hub must not answer as current"
        );
        assert_eq!(
            current_text_for_file_with_authority_nonblocking(&doc, CrdtAuthority::MultiReplica)
                .unwrap(),
            CurrentText::EditorAttachedMissingReplica,
        );
        // Scoped to the retired root: another project's hub stays authority.
        assert!(!relay_authority_retired_for_file(&other));
        assert!(embedded_relay_is_available_for_file(&other));
        assert!(matches!(
            current_text_for_file_with_authority(&other, CrdtAuthority::MultiReplica).unwrap(),
            CurrentText::Current { .. }
        ));
    }

    #[test]
    fn editor_attached_current_text_without_replica_does_not_read_disk() {
        let (_dir, doc) = temp_doc("attached-missing-current.md");
        let current = current_text_for_file_with_authority(&doc, CrdtAuthority::MultiReplica)
            .expect("missing replica is a legal relay state");
        assert_eq!(current, CurrentText::EditorAttachedMissingReplica);
    }

    #[test]
    fn editor_attached_projection_recovery_read_still_requires_live_editor_publish() {
        let (_dir, doc) = temp_doc("attached-projection-recovery.md");
        let hash = agent_doc_fs::document_state_hash(&doc).unwrap();
        let mut prior = RelayHub::new(CANONICAL_CLIENT_ID);
        let editor = mint_client_id("intellij:projection-recovery");
        prior.register(editor).unwrap();
        prior.apply_local(editor, 0, 0, "durable recovery").unwrap();
        agent_doc_snapshot_io::checkpoint_crdt_recovery_projection(
            &doc,
            &prior.projection_bytes(),
            "test:projection-recovery",
        )
        .unwrap();
        evict_hub_keeping_projection_for_test(&hash);

        let strict = current_text_for_file_with_authority(&doc, CrdtAuthority::MultiReplica)
            .expect("strict read should not fail");
        assert_eq!(strict, CurrentText::EditorAttachedMissingReplica);
        assert!(
            !hub_is_allocated_for_test(&hash),
            "strict current-text reads must not restore from the recovery projection"
        );

        let recovered = current_text_for_file_with_authority_recovering_projection(
            &doc,
            CrdtAuthority::MultiReplica,
        )
        .expect("recovery read should remain a legal missing-model state");
        assert_eq!(recovered, CurrentText::EditorAttachedMissingReplica);
        assert!(!hub_is_allocated_for_test(&hash));
    }

    #[test]
    fn nonblocking_current_text_does_not_flush_pending_editor_ops() {
        let (_dir, doc) = temp_doc("attached-nonblocking-current.md");
        let editor = mint_client_id("intellij:nonblocking-current");
        with_hub_seeded_from_file(&doc, |hub| {
            hub.register(editor).unwrap();
            hub.local_edit(editor, 0, 0, "LIVE ").unwrap();
            assert!(
                !hub.canonical_text().starts_with("LIVE "),
                "test setup should leave pending editor ops outside the canonical cut"
            );
        })
        .unwrap();

        let observed =
            current_text_for_file_with_authority_nonblocking(&doc, CrdtAuthority::MultiReplica)
                .expect("nonblocking read should not fail");
        assert_eq!(observed, CurrentText::EditorSyncPending);
        with_existing_hub(&doc, |hub| {
            assert!(
                !hub.canonical_text().starts_with("LIVE "),
                "nonblocking current-text read must not flush editor ops"
            );
        })
        .unwrap()
        .expect("hub should still exist");

        let flushed = current_text_for_file_with_authority(&doc, CrdtAuthority::MultiReplica)
            .expect("strict read should still flush the barrier");
        match flushed {
            CurrentText::Current { text, .. } => assert!(text.starts_with("LIVE ")),
            other => panic!("expected strict read to return current text, got {other:?}"),
        }
    }

    #[test]
    fn ensure_document_model_does_not_promote_projection_after_publish_timeout() {
        let (_dir, doc) = temp_doc("ensure-model-projection-recovery.md");
        let hash = agent_doc_fs::document_state_hash(&doc).unwrap();
        let mut prior = RelayHub::new(CANONICAL_CLIENT_ID);
        let editor = mint_client_id("intellij:ensure-projection-recovery");
        prior.register(editor).unwrap();
        prior
            .apply_local(editor, 0, 0, "projection after publish")
            .unwrap();
        agent_doc_snapshot_io::checkpoint_crdt_recovery_projection(
            &doc,
            &prior.projection_bytes(),
            "test:ensure-projection-recovery",
        )
        .unwrap();
        evict_hub_keeping_projection_for_test(&hash);

        let poll_count = Arc::new(Mutex::new(0usize));
        let poll_count_for_observer = Arc::clone(&poll_count);
        let err = ensure_document_model_with_current_text_recovery_observer(
            &doc,
            "test_projection_recovery",
            CurrentText::EditorAttachedMissingReplica,
            || {
                *poll_count_for_observer.lock() += 1;
                Ok(CurrentText::EditorAttachedMissingReplica)
            },
            || {
                current_text_for_file_with_authority_recovering_projection(
                    &doc,
                    CrdtAuthority::MultiReplica,
                )
            },
        )
        .expect_err("attached authority must wait for an exact live editor publish");

        assert!(
            *poll_count.lock() > 0,
            "ensure should poll the strict observer before recovery"
        );
        assert!(format!("{err:#}").contains("editor authority stayed"));
        assert!(!hub_is_allocated_for_test(&hash));
    }

    #[test]
    fn ensure_document_model_extends_window_when_editor_registers_a_replica() {
        // `#ensurewindowsize`: a LIVE editor whose bootstrap is too large to land
        // inside DOCUMENT_MODEL_ENSURE_MISSING_REPLICA_TIMEOUT_MS must not be
        // judged stale. A completed registration is liveness proof, so the window
        // extends and the editor gets to finish. Without the extension this
        // observer never gets far enough to return Current and queue maintenance
        // can never persist on a large document.
        let (_dir, doc) = temp_doc("ensure-model-window-extend.md");
        let polls = Arc::new(Mutex::new(0usize));
        let polls_for_observer = Arc::clone(&polls);
        let doc_for_observer = doc.clone();

        let current = ensure_document_model_with_current_text_observer(
            &doc,
            "test_window_extend",
            CurrentText::EditorAttachedMissingReplica,
            move || {
                let mut n = polls_for_observer.lock();
                *n += 1;
                if *n == 1 {
                    // The editor answers by registering, but its bootstrap is
                    // still in flight — the model is not observable yet.
                    note_replica_registration(&doc_for_observer);
                    return Ok(CurrentText::EditorAttachedMissingReplica);
                }
                if *n < 4 {
                    return Ok(CurrentText::EditorAttachedMissingReplica);
                }
                Ok(CurrentText::Current {
                    text: "live editor text".to_string(),
                    live_editors: 1,
                    delivery_converged: true,
                    delivery_version: 1,
                    semantics: None,
                    quarantined_replicas: 0,
                })
            },
        )
        .expect("a registering editor must be given the full window, not failed as stale");

        assert!(
            matches!(current, CurrentText::Current { .. }),
            "expected the extended window to reach Current, got {current:?}"
        );
        assert!(
            *polls.lock() >= 4,
            "the observer must keep polling past the short missing-replica window"
        );
    }

    #[test]
    fn ensure_document_model_poll_backoff_bounds_unavailable_endpoint_probes() {
        let first_delays = (0..8)
            .map(document_model_ensure_poll_delay)
            .map(|delay| delay.as_millis())
            .collect::<Vec<_>>();
        assert_eq!(first_delays, vec![25, 25, 25, 25, 50, 50, 50, 50]);

        // Exercise the production ceiling explicitly even though unit tests use
        // a shorter cap to keep the reconciliation tests fast. Four warm probes
        // plus capped exponential backoff turn a five-second outage from about
        // 200 RPCs into at most 27.
        let mut elapsed_ms = 0_u64;
        let mut probes = 0usize;
        while elapsed_ms < 5_000 {
            let delay_ms =
                document_model_ensure_poll_delay_with_max(probes, 250).as_millis() as u64;
            elapsed_ms = elapsed_ms.saturating_add(delay_ms);
            probes += 1;
        }
        assert!(probes <= 27, "five-second outage used {probes} probes");
    }

    #[test]
    fn ensure_document_model_fails_closed_for_missing_replica_within_short_window() {
        let (_dir, doc) = temp_doc("ensure-model-missing-replica-recycle.md");
        let hash = agent_doc_fs::document_state_hash(&doc).unwrap();
        let mut prior = RelayHub::new(CANONICAL_CLIENT_ID);
        let editor = mint_client_id("intellij:missing-replica-recycle");
        prior.register(editor).unwrap();
        prior
            .apply_local(editor, 0, 0, "recycled from projection")
            .unwrap();
        agent_doc_snapshot_io::checkpoint_crdt_recovery_projection(
            &doc,
            &prior.projection_bytes(),
            "test:missing-replica-recycle",
        )
        .unwrap();
        evict_hub_keeping_projection_for_test(&hash);

        let poll_count = Arc::new(Mutex::new(0usize));
        let poll_count_for_observer = Arc::clone(&poll_count);
        // The editor never registers a replica (stale/half-synced): the strict
        // observer stays at EditorAttachedMissingReplica forever.
        let err = ensure_document_model_with_current_text_recovery_observer(
            &doc,
            "test_missing_replica_recycle",
            CurrentText::EditorAttachedMissingReplica,
            || {
                *poll_count_for_observer.lock() += 1;
                Ok(CurrentText::EditorAttachedMissingReplica)
            },
            || {
                current_text_for_file_with_authority_recovering_projection(
                    &doc,
                    CrdtAuthority::MultiReplica,
                )
            },
        )
        .expect_err("missing-replica ensure must not replace a live editor from projection");
        assert!(format!("{err:#}").contains("editor authority stayed"));
        assert!(!hub_is_allocated_for_test(&hash));
        // `#missingreplicarecycle`: the missing-replica case uses the short window
        // (`DOCUMENT_MODEL_ENSURE_MISSING_REPLICA_TIMEOUT_MS` = 60ms in test /
        // `DOCUMENT_MODEL_ENSURE_POLL_MS` = 25ms → ~2-3 polls), well under the full
        // `DOCUMENT_MODEL_ENSURE_TIMEOUT_MS` (150ms → ~6 polls), so a stale editor
        // cannot block the single-threaded controller for the full window.
        let polls = *poll_count.lock();
        assert!(
            (1..=4).contains(&polls),
            "missing-replica ensure should poll only within the short window, got {polls}"
        );
    }

    /// Model ensure is a projection observer. Missing and syncing replicas both
    /// fail closed without emitting a re-registration or editor-content request.
    #[test]
    fn ensure_document_model_does_not_request_editor_recovery() {
        let (_dir, doc) = temp_doc("ensure-model-reactive-projection.md");
        let hash = agent_doc_fs::document_state_hash(&doc).unwrap();
        evict_hub_keeping_projection_for_test(&hash);

        for state in [
            CurrentText::EditorAttachedMissingReplica,
            CurrentText::EditorSyncPending,
        ] {
            let _ = ensure_document_model_with_current_text_observer(
                &doc,
                "test_reactive_projection",
                state.clone(),
                || Ok(state.clone()),
            );
        }

        let log = std::fs::read_to_string(_dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            !log.contains("document_model_ensure_replica_reregister")
                && !log.contains("lazily_current_observation_requested"),
            "projection observation must not send recovery commands, got:\n{log}"
        );
    }

    #[test]
    fn ensure_document_model_does_not_promote_compacted_projection_over_live_editor() {
        let (_dir, doc) = temp_doc("ensure-model-compact-exchange-recovery.md");
        let hash = agent_doc_fs::document_state_hash(&doc).unwrap();
        let old_blocks = (0..8)
            .map(|idx| {
                format!(
                    "### Re: archived {idx} - gpt-5\n\n{}\n",
                    "Archived response body.\n".repeat(4)
                )
            })
            .collect::<String>();
        let kept_block = "### Re: kept - gpt-5\n\nKept response.\n";
        let pre_compact = format!(
            "---\nagent_doc_session: test\nagent_doc_format: template\nagent_doc_write: crdt\n---\n\n\
## Exchange\n\n<!-- agent:exchange patch=append -->\n{old_blocks}{kept_block}<!-- agent:boundary:old -->\n<!-- /agent:exchange -->\n\n\
## Queue\n\n<!-- agent:queue -->\n<!-- /agent:queue -->\n"
        );
        let compacted = format!(
            "---\nagent_doc_session: test\nagent_doc_format: template\nagent_doc_write: crdt\n---\n\n\
## Exchange\n\n<!-- agent:exchange patch=append -->\n### Session Summary\n\n*Compacted. Content archived to `.agent-doc/archives/session.md`*\n\nCompacted content:\n- Archived 8 response topic(s): archived 0; archived 1; archived 2; 5 more\n- Prior summary/context: compacted prior responses\n{kept_block}<!-- agent:boundary:new -->\n<!-- /agent:exchange -->\n\n\
## Queue\n\n<!-- agent:queue -->\n<!-- /agent:queue -->\n"
        );
        std::fs::write(&doc, &pre_compact).unwrap();

        let mut prior = RelayHub::new(CANONICAL_CLIENT_ID);
        let editor = mint_client_id("intellij:compact-exchange-recovery");
        prior.register(editor).unwrap();
        prior.apply_local(editor, 0, 0, &compacted).unwrap();
        agent_doc_snapshot_io::checkpoint_crdt_recovery_projection(
            &doc,
            &prior.projection_bytes(),
            "test:compact-exchange-recovery",
        )
        .unwrap();
        evict_hub_keeping_projection_for_test(&hash);

        let err = ensure_document_model_with_current_text_recovery_observer(
            &doc,
            "test_compact_exchange_projection_recovery",
            CurrentText::EditorAttachedMissingReplica,
            || Ok(CurrentText::EditorAttachedMissingReplica),
            || {
                current_text_for_file_with_authority_recovering_projection(
                    &doc,
                    CrdtAuthority::MultiReplica,
                )
            },
        )
        .expect_err("compacted restart state must not replace an attached editor cut");
        assert!(format!("{err:#}").contains("editor authority stayed"));
        assert!(!hub_is_allocated_for_test(&hash));
        let retained = agent_doc_snapshot_io::load_crdt_recovery_projection(&doc)
            .unwrap()
            .unwrap();
        let rebuilt =
            RelayHub::recover_from_projection(CANONICAL_CLIENT_ID, &retained.projection).unwrap();
        assert_eq!(rebuilt.canonical_text(), compacted);
        assert!(rebuilt.canonical_text().contains(kept_block));
    }

    #[test]
    fn ensure_document_model_does_not_promote_projection_after_publish_transport_failure() {
        let (dir, doc) = temp_doc("ensure-model-publish-transport-failure.md");
        let canonical = doc.canonicalize().unwrap();
        let file_str = canonical.to_string_lossy().to_string();
        seed_live_reliable_sync_open(&file_str);
        let hash = agent_doc_fs::document_state_hash(&canonical).unwrap();
        let compacted = "---\nagent_doc_session: test\nagent_doc_format: template\nagent_doc_write: crdt\n---\n\n\
## Exchange\n\n<!-- agent:exchange patch=append -->\n### Session Summary\n\nCompacted exchange body.\n<!-- /agent:exchange -->\n";

        let mut prior = RelayHub::new(CANONICAL_CLIENT_ID);
        let editor = mint_client_id("intellij:publish-transport-failure");
        prior.register(editor).unwrap();
        prior.apply_local(editor, 0, 0, compacted).unwrap();
        agent_doc_snapshot_io::checkpoint_crdt_recovery_projection(
            &canonical,
            &prior.projection_bytes(),
            "test:publish-transport-failure",
        )
        .unwrap();
        evict_hub_keeping_projection_for_test(&hash);

        std::fs::write(dir.path().join(".agent-doc").join("patches"), "not a dir").unwrap();

        let err = ensure_document_model(&canonical, "test_publish_transport_failure")
            .expect_err("transport failure must not authorize stale projection promotion");
        assert!(format!("{err:#}").contains("editor authority stayed"));
        assert!(!hub_is_allocated_for_test(&hash));

        let log = std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains("document_model_ensure_republish_observer_not_ready")
                && log.contains("recovery=retry_without_disk_write")
                && log.contains("document_model_ensure_failed")
                && log.contains("source=test_publish_transport_failure"),
            "failed publish transport should be audited and fail closed for live-editor republish:\n{log}"
        );
    }

    #[test]
    fn ensure_document_model_observes_registered_replica() {
        let (_dir, doc) = temp_doc("ensure-model-register.md");
        let file_str = doc.display().to_string();
        seed_live_reliable_sync_open(&file_str);
        let (client_id, _bootstrap) = register_replica_for_file(&doc, "intellij:ensure-model")
            .expect("register should not fail")
            .expect("editor-attached register should allocate model");

        let current = ensure_document_model(&doc, "test_ensure_model")
            .expect("ensure should observe the registered model");
        match current {
            CurrentText::Current {
                text, live_editors, ..
            } => {
                assert!(text.contains("ensure-model-register.md"));
                assert_eq!(live_editors, 1);
                with_hub(&doc, |hub| {
                    assert_eq!(hub.live_count(), 1);
                    assert!(hub.is_registered(client_id));
                })
                .unwrap();
            }
            other => panic!("expected current model after ensure, got {other:?}"),
        }
    }

    #[test]
    fn ensure_document_model_retries_transient_observer_timeout_until_ready() {
        let (_dir, doc) = temp_doc("ensure-model-observer-timeout.md");
        let file_str = doc.display().to_string();
        seed_live_reliable_sync_open(&file_str);
        let mut attempts = 0usize;

        let current = ensure_document_model_with_current_text_observer(
            &doc,
            "test_observer_timeout_retry",
            CurrentText::EditorAttachedMissingReplica,
            || {
                attempts += 1;
                if attempts == 1 {
                    return Err(anyhow::anyhow!(
                        "timed out after 1.0s waiting for project controller response"
                    ));
                }
                if attempts == 2 {
                    register_replica_for_file(&doc, "intellij:observer-timeout-retry")
                        .expect("retry should be able to register the model")
                        .expect("editor-attached register should allocate model");
                }
                current_text_for_file(&doc)
            },
        )
        .expect("transient observer timeout should retry until the model is ready");

        assert!(
            attempts >= 2,
            "ensure should poll again after the first observer timeout"
        );
        match current {
            CurrentText::Current {
                text, live_editors, ..
            } => {
                assert!(text.contains("ensure-model-observer-timeout.md"));
                assert_eq!(live_editors, 1);
            }
            other => panic!("expected current model after observer retry, got {other:?}"),
        }
        let log = std::fs::read_to_string(_dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains("document_model_ensure_observer_error")
                && log.contains("recovery=retry_until_deadline")
                && log.contains("document_model_ensure_ready"),
            "transient observer errors should be retried inside model ensure:\n{log}"
        );
    }

    #[test]
    fn ensure_document_model_failure_is_bounded_and_names_reconciliation() {
        let (_dir, doc) = temp_doc("ensure-model-missing.md");
        let file_str = doc.display().to_string();
        seed_live_reliable_sync_open(&file_str);

        let err = ensure_document_model(&doc, "test_ensure_model_missing")
            .expect_err("no editor consumer registered a model")
            .to_string();
        assert!(
            err.contains("document model startup/reconciliation failed"),
            "error should name the recovery contract: {err}"
        );
        assert!(
            err.contains("disk remained non-authoritative and was not read as a fallback"),
            "error should preserve disk authority safety: {err}"
        );
        assert!(
            !err.contains("CRDT relay has no registered replica yet"),
            "raw missing-replica text should not be the final contract: {err}"
        );
        let repeat_err = ensure_document_model(&doc, "test_ensure_model_missing_repeat")
            .expect_err("a later retry should make a fresh publish/poll attempt")
            .to_string();
        assert!(
            repeat_err.contains("recovery=retry_without_disk_write"),
            "retry should preserve retry-class error: {repeat_err}"
        );
        let log = std::fs::read_to_string(_dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            !log.contains("reason=recent_failure"),
            "failed ensures must not leave a retry-blocking cooldown:\n{log}"
        );
        assert_eq!(
            log.matches("document_model_ensure_start").count(),
            2,
            "a fresh retry should start another bounded ensure loop:\n{log}"
        );
    }

    #[test]
    fn projection_observation_defers_without_creating_a_repair_request() {
        let (_dir, doc) = temp_doc("durable-checkpoint-deferred.md");
        let file_str = doc.display().to_string();
        seed_live_reliable_sync_open(&file_str);

        let outcome = checkpoint_durable_projection_for_file(&doc, "test_recycle").unwrap();
        match outcome {
            DurableProjectionCheckpoint::Deferred { reason } => {
                assert_eq!(reason, "controller_projection_unavailable");
            }
            other => panic!("expected deferred projection observation, got {other:?}"),
        }
        assert!(
            !_dir.path().join(".agent-doc/crdt-repair").exists(),
            "projection observation must not create a sidecar repair request"
        );
        let log = std::fs::read_to_string(_dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains("crdt_projection_observe_deferred"),
            "projection observation should report the unavailable cell:\n{log}"
        );
        assert!(
            !log.contains("background_yrs_repair"),
            "projection observation must not schedule a repair request:\n{log}"
        );
    }

    #[test]
    fn editor_attached_commit_barrier_defers_when_relay_model_missing() {
        let (_dir, doc) = temp_doc("epoch-defers.md");
        let file_str = doc.display().to_string();
        seed_live_reliable_sync_open(&file_str);

        assert!(!commit_barrier_for_file_with_authority(
            &doc,
            CrdtAuthority::MultiReplica
        ));
        let log = std::fs::read_to_string(_dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains("crdt_commit_barrier_deferred")
                && log.contains("reason=missing_relay_model"),
            "multi-replica commit barrier must fail closed on missing CP relay model:\n{log}"
        );
    }

    #[test]
    fn editor_attached_commit_barrier_flushes_live_replicas_on_a_consistent_cut() {
        // EditorAttached / MultiReplica: a live editor replica with an un-flushed
        // local op is flushed into the canonical replica at the barrier, and the
        // committed cut holds the editor's keystrokes.
        let (_dir, doc) = temp_doc("attached.md");
        let editor = mint_client_id("intellij:attached-test");
        with_hub(&doc, |hub| {
            hub.register(editor).unwrap();
            // Editor types locally; the op is NOT yet relayed to canonical.
            hub.local_edit(editor, 0, 0, "typed-before-commit").unwrap();
            assert!(
                !hub.canonical_text().contains("typed-before-commit"),
                "the un-relayed op is not in canonical before the barrier"
            );
        })
        .unwrap();

        // The barrier flushes the live editor into canonical (consistent cut).
        assert!(commit_barrier_for_file_with_authority(
            &doc,
            CrdtAuthority::MultiReplica
        ));
        with_hub(&doc, |hub| {
            assert!(
                hub.canonical_text().contains("typed-before-commit"),
                "the barrier flushed the live editor's op into the committed cut"
            );
        })
        .unwrap();
    }

    #[test]
    fn editor_attached_projection_observation_does_not_write_recovery_sidecar() {
        let (_dir, doc) = temp_doc("attached-checkpoint.md");
        let file_str = doc.display().to_string();
        seed_live_reliable_sync_open(&file_str);
        let editor = mint_client_id("intellij:durable-checkpoint");
        with_hub(&doc, |hub| {
            hub.register(editor).unwrap();
            hub.apply_local(editor, 0, 0, "checkpointed").unwrap();
        })
        .unwrap();

        let outcome = checkpoint_durable_projection_for_file(&doc, "test_recycle").unwrap();

        match outcome {
            DurableProjectionCheckpoint::Checkpointed {
                changed: false,
                live_editors: 1,
                ..
            } => {}
            other => panic!("expected retained projection observation, got {other:?}"),
        }
        assert!(
            agent_doc_snapshot_io::load_crdt_recovery_projection(&doc)
                .unwrap()
                .is_none(),
            "observing the live projection must not materialize a recovery sidecar"
        );
        let document_hash = agent_doc_fs::document_state_hash(&doc).unwrap();
        assert!(evict_hub_keeping_projection_for_test(&document_hash));
        with_hub(&doc, |hub| {
            assert!(hub.canonical_text().contains("checkpointed"));
        })
        .unwrap();
    }

    #[test]
    fn editor_attached_commit_barrier_does_not_block_on_a_disconnected_editor() {
        // A slow / disconnected editor must NOT deadlock the commit barrier — its
        // op is excluded from the live cut and contributes on reconnect.
        let (_dir, doc) = temp_doc("disconnected.md");
        let live = mint_client_id("vscode:live");
        let slow = mint_client_id("intellij:slow");
        with_hub(&doc, |hub| {
            hub.register(live).unwrap();
            hub.register(slow).unwrap();
            hub.local_edit(live, 0, 0, "LIVE").unwrap();
            hub.local_edit(slow, 0, 0, "SLOW").unwrap();
            // The slow editor disconnects with an un-flushed op.
            hub.disconnect(slow);
        })
        .unwrap();

        // The barrier returns ready WITHOUT blocking; the live op is in the cut,
        // the disconnected op is not.
        assert!(commit_barrier_for_file_with_authority(
            &doc,
            CrdtAuthority::MultiReplica
        ));
        with_hub(&doc, |hub| {
            let cut = hub.canonical_text();
            assert!(cut.contains("LIVE"), "the live editor's op is in the cut");
            assert!(
                !cut.contains("SLOW"),
                "the disconnected editor's op is excluded (no deadlock)"
            );
            // No data loss: the slow editor contributes on reconnect.
            hub.reconnect(slow).unwrap();
            assert!(hub.canonical_text().contains("SLOW"));
        })
        .unwrap();
    }

    #[test]
    fn disk_demotion_in_memory_wins_at_the_live_load_seam() {
        // EditorAttached: a STALE disk projection reconciled at the live load seam
        // must not regress the live in-memory text (in-memory wins).
        let (_dir, doc) = temp_doc("demotion.md");
        let editor = mint_client_id("intellij:demotion");
        let stale_projection = with_hub(&doc, |hub| {
            hub.register(editor).unwrap();
            hub.apply_local(editor, 0, 0, "v1").unwrap();
            // Flush a durable recovery projection (what hits .yrs) at "v1".
            let proj = hub.projection_bytes();
            // The live session advances past the projection to "v1 v2".
            let len = hub.canonical_text().chars().count() as u32;
            hub.apply_local(editor, len, 0, " v2").unwrap();
            assert_eq!(hub.canonical_text(), "v1 v2");
            proj
        })
        .unwrap();

        // Reconciling the STALE disk projection holds no new ops and never regresses.
        let changed = reconcile_disk_projection_for_file_with_authority(
            &doc,
            &stale_projection,
            CrdtAuthority::MultiReplica,
        )
        .unwrap();
        assert_eq!(changed, Some(false), "a stale disk projection adds no ops");
        with_hub(&doc, |hub| {
            assert_eq!(hub.canonical_text(), "v1 v2", "in-memory replica wins");
        })
        .unwrap();
    }

    #[test]
    fn commit_barrier_rebuilds_canonical_after_out_of_band_disk_correction_without_live_editor() {
        // `#staleinmem`: after a corrupt commit, an out-of-band disk correction
        // (e.g. `git checkout HEAD` / `reset --from-current`) must rebuild the stale
        // canonical at the NEXT commit barrier so the discarded content cannot
        // re-commit. This is the process-global-hub bug ("git checkout HEAD won't
        // hold; only a supervisor restart clears the in-memory CRDT") fixed in-place
        // without a restart.
        let (_dir, doc) = temp_doc("oob-correction.md");
        let editor = mint_client_id("intellij:oob");
        let corrupt = "GOOD\nCORRUPT-RESPONSE\n";
        with_hub(&doc, |hub| {
            hub.register(editor).unwrap();
            hub.apply_local(editor, 0, 0, corrupt).unwrap();
            // Mark this as the state we last committed to disk.
            hub.record_committed_baseline(corrupt);
            hub.disconnect(editor);
        })
        .unwrap();

        // Operator corrects the document out of band (drops the corrupt block).
        let good = "GOOD\n";
        std::fs::write(&doc, good).unwrap();

        // The next commit barrier reconciles against the corrected disk first.
        assert!(commit_barrier_for_file_with_authority(
            &doc,
            CrdtAuthority::MultiReplica
        ));
        with_hub(&doc, |hub| {
            assert_eq!(
                hub.canonical_text(),
                good,
                "the barrier rebuilt the canonical from the corrected disk"
            );
            assert!(
                !hub.canonical_text().contains("CORRUPT-RESPONSE"),
                "the discarded out-of-band content is gone from the canonical"
            );
        })
        .unwrap();
    }

    #[test]
    fn commit_barrier_preserves_live_editor_when_disk_is_an_intermediate_save() {
        // Regression for #entitlementsliveeditloss: a synthetic commit raced a
        // JetBrains typing burst. Disk had advanced beyond the last commit but
        // still lagged the live CRDT, so treating it as an out-of-band correction
        // rotated the lineage and the next queue/backlog edits were quarantined.
        let (_dir, doc) = temp_doc("live-intermediate-save.md");
        let editor = mint_client_id("intellij:live-intermediate-save");
        let baseline = "# Session\n\n";
        let first_live_edit = "prompt preset\n";
        let queued_edit = "queue item + priority\n";
        std::fs::write(&doc, baseline).unwrap();
        let lineage_before = with_hub(&doc, |hub| {
            hub.register(editor).unwrap();
            hub.apply_local(editor, 0, 0, baseline).unwrap();
            hub.record_committed_baseline(baseline);
            let end = hub.canonical_text().chars().count() as u32;
            hub.apply_local(editor, end, 0, first_live_edit).unwrap();
            let end = hub.member_text(editor).unwrap().chars().count() as u32;
            // This edit is still local when the commit barrier begins.
            hub.local_edit(editor, end, 0, queued_edit).unwrap();
            hub.lineage().to_string()
        })
        .unwrap();

        // The IDE has saved one intermediate revision. It is neither the last
        // committed baseline nor the current live editor projection.
        std::fs::write(&doc, format!("{baseline}{first_live_edit}")).unwrap();

        assert!(commit_barrier_for_file_with_authority(
            &doc,
            CrdtAuthority::MultiReplica,
        ));
        with_hub(&doc, |hub| {
            assert_eq!(
                hub.canonical_text(),
                format!("{baseline}{first_live_edit}{queued_edit}"),
                "the live editor, including its in-flight local edit, must win over lagging disk"
            );
            assert_eq!(
                hub.lineage(),
                lineage_before,
                "an intermediate editor save must not rotate the live document lineage"
            );
        })
        .unwrap();
    }

    /// `#clobberfollowups` (2): a live editor whose updates are quarantined
    /// holds operator text the canonical lacks. The commit barrier refuses, so
    /// neither the controller's `commit_document` nor the local fallback commit
    /// can seal the canonical without that text, and releases once the editor
    /// rolls forward onto the canonical projection.
    #[test]
    fn clobberfollowups_commit_barrier_refuses_while_a_live_replica_is_quarantined() {
        let (_dir, doc) = temp_doc("quarantined-commit.md");
        let editor = mint_client_id("intellij:quarantined-commit");
        let baseline = "# Session\n\nbody\n";
        std::fs::write(&doc, baseline).unwrap();
        with_hub(&doc, |hub| {
            hub.register(editor).unwrap();
            hub.apply_local(editor, 0, 0, baseline).unwrap();
            hub.record_committed_baseline(baseline);
            let canonical_hash = agent_doc_hash::content_hash(&hub.canonical_text());
            hub.observe_delivery_projection(editor, &canonical_hash)
                .unwrap();
        })
        .unwrap();
        assert!(
            commit_barrier_for_file_with_authority(&doc, CrdtAuthority::MultiReplica),
            "an unquarantined live editor does not block the commit"
        );

        with_hub(&doc, |hub| {
            hub.fence_registered_document_op_origins([editor]).unwrap();
            assert_eq!(hub.quarantined_live_replicas(), vec![editor]);
        })
        .unwrap();
        assert!(
            !commit_barrier_for_file_with_authority(&doc, CrdtAuthority::MultiReplica),
            "a quarantined live editor must refuse the commit barrier"
        );
        // `#inflighttypinghold` (3): the refusal carries its reason, so the CLI
        // can name the quarantine instead of the generic convergence wait.
        assert_eq!(
            commit_barrier_verdict_for_file_with_authority(&doc, CrdtAuthority::MultiReplica),
            CommitBarrierVerdict::Refused(CommitBarrierRefusal::QuarantinedReplica)
        );
        // `#clobberfollowups` (3): the current-text read reports the
        // quarantine, which `realtime_doc_resolve` renders as `diverged=true`.
        assert!(matches!(
            current_text_for_file_with_authority_nonblocking(&doc, CrdtAuthority::MultiReplica)
                .unwrap(),
            CurrentText::Current {
                quarantined_replicas: 1,
                ..
            }
        ));
        assert!(
            !commit_barrier_for_file_with_authority(&doc, CrdtAuthority::MultiReplica),
            "the refusal is stable: it does not consume the quarantine"
        );
        let log = std::fs::read_to_string(doc.parent().unwrap().join(".agent-doc/logs/ops.log"))
            .unwrap_or_default();
        assert!(
            log.contains("crdt_commit_barrier_refused_quarantined_replica")
                && log.contains("recovery=await_editor_roll_forward_no_commit"),
            "{log}"
        );

        with_hub(&doc, |hub| {
            let canonical_hash = agent_doc_hash::content_hash(&hub.canonical_text());
            assert!(
                hub.observe_delivery_projection(editor, &canonical_hash)
                    .unwrap()
            );
            assert!(hub.quarantined_live_replicas().is_empty());
        })
        .unwrap();
        assert!(
            commit_barrier_for_file_with_authority(&doc, CrdtAuthority::MultiReplica),
            "the editor's roll-forward receipt releases the barrier"
        );
        assert_eq!(
            commit_barrier_verdict_for_file_with_authority(&doc, CrdtAuthority::MultiReplica),
            CommitBarrierVerdict::Ready
        );
        assert!(matches!(
            current_text_for_file_with_authority_nonblocking(&doc, CrdtAuthority::MultiReplica)
                .unwrap(),
            CurrentText::Current {
                quarantined_replicas: 0,
                ..
            }
        ));
    }

    #[test]
    fn commit_barrier_keeps_in_memory_when_disk_matches_last_commit() {
        // The normal path: disk unchanged since the last commit → no rebuild, and a
        // live editor's un-flushed op is still flushed into the cut (in-memory wins).
        let (_dir, doc) = temp_doc("no-oob.md");
        let editor = mint_client_id("intellij:no-oob");
        let committed = "# no-oob.md\n\nbody\n";
        std::fs::write(&doc, committed).unwrap();
        with_hub(&doc, |hub| {
            hub.register(editor).unwrap();
            hub.apply_local(editor, 0, 0, committed).unwrap();
            hub.record_committed_baseline(committed);
            // Editor types more locally AFTER the commit (canonical ahead of disk).
            hub.local_edit(editor, 0, 0, "NEW ").unwrap();
        })
        .unwrap();

        assert!(commit_barrier_for_file_with_authority(
            &doc,
            CrdtAuthority::MultiReplica
        ));
        with_hub(&doc, |hub| {
            assert!(
                hub.canonical_text().starts_with("NEW "),
                "disk == last commit → no rebuild; the new live op flushes into the cut"
            );
        })
        .unwrap();
    }

    #[test]
    fn disk_demotion_is_skipped_on_the_headless_path() {
        // GitAuthoritative: no live in-memory authority — the live reconcile is
        // skipped (the baseline-wins snapshot load path runs unchanged) and no hub
        // is allocated.
        let (_dir, doc) = temp_doc("headless-demotion.md");
        let hash = agent_doc_fs::document_state_hash(&doc).unwrap();
        let result = reconcile_disk_projection_for_file_with_authority(
            &doc,
            b"any-bytes-are-ignored",
            CrdtAuthority::GitAuthoritative,
        )
        .unwrap();
        assert_eq!(result, None, "the headless path performs no live reconcile");
        assert!(
            !hub_registry().lock().contains_key(&hash),
            "the headless path must not allocate a relay hub"
        );
    }

    #[test]
    fn recover_hub_from_projection_rebuilds_canonical_on_restart() {
        // Supervisor restart: rebuild the canonical replica from the last disk
        // recovery projection; members re-register / re-sync afterward.
        let (_dir, doc) = temp_doc("recover.md");
        // Build a projection from a throwaway hub (simulating a prior session).
        let mut prior = RelayHub::new(CANONICAL_CLIENT_ID);
        let ed = mint_client_id("intellij:prior");
        prior.register(ed).unwrap();
        prior.apply_local(ed, 0, 0, "durable").unwrap();
        let projection = prior.projection_bytes();

        recover_hub_from_projection(&doc, &projection, None).unwrap();
        with_hub(&doc, |hub| {
            assert_eq!(hub.canonical_text(), "durable");
            assert_eq!(hub.live_count(), 0, "members re-register after restart");
        })
        .unwrap();
    }

    /// Test-only authority-explicit variant of [`reconcile_disk_projection_for_file`]
    /// so the demotion seam is deterministically exercisable without a live lease.
    fn reconcile_disk_projection_for_file_with_authority(
        file: &Path,
        projection: &[u8],
        authority: CrdtAuthority,
    ) -> Result<Option<bool>> {
        if !authority.editor_attached() {
            return Ok(None);
        }
        let changed = with_hub(file, |hub| hub.reconcile_disk_projection(projection))??;
        Ok(Some(changed))
    }

    /// Test-only authority-explicit variant of [`apply_disk_change_for_file`]
    /// (skips the live sync barrier + lease resolution), so the C1 host seam is
    /// deterministically exercisable.
    fn apply_disk_change_for_file_with_authority(
        file: &Path,
        on_disk: &str,
        authority: CrdtAuthority,
    ) -> Result<Option<DiskChangeOutcome>> {
        if !authority.editor_attached() {
            return Ok(None);
        }
        let outcome = with_hub_seeded_from_file(file, |hub| hub.apply_disk_change(on_disk))??;
        Ok(Some(outcome))
    }

    #[test]
    fn pull_rebootstrap_is_none_when_headless() {
        // No live editor → no hub → nothing to re-bootstrap.
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("headless-rebootstrap.md");
        std::fs::write(&file, "# doc\n").unwrap();
        assert_eq!(pull_rebootstrap_for_file(&file, "editor:x").unwrap(), None);
    }

    /// Test-only authority-explicit variant of [`adopt_authoritative_text_for_file`]
    /// so the compaction convergence seam is deterministically exercisable without a
    /// live lease.
    fn adopt_authoritative_text_for_file_with_authority(
        file: &Path,
        text: &str,
        authority: CrdtAuthority,
    ) -> Result<Option<bool>> {
        if !authority.editor_attached() {
            return Ok(None);
        }
        let changed = with_hub_seeded_from_file(file, |hub| hub.adopt_authoritative_text(text))??;
        Ok(Some(changed))
    }

    #[test]
    fn adopt_authoritative_text_is_none_when_headless() {
        // GitAuthoritative (no live editor) → no live canonical; the caller's
        // disk+snapshot write is already authoritative.
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("headless-adopt.md");
        std::fs::write(&file, "# doc\n\nbody\n").unwrap();
        assert_eq!(
            adopt_authoritative_text_for_file_with_authority(
                &file,
                "# doc\n\ncompacted\n",
                CrdtAuthority::GitAuthoritative,
            )
            .unwrap(),
            None,
        );
    }

    #[test]
    fn adopt_authoritative_text_converges_a_stale_canonical_for_the_commit_read() {
        // `#jb-compact-commit-stale-relay-canonical`: seed the hub from the
        // PRE-COMPACT text (the frozen phantom-lease canonical), then adopt the
        // COMPACTED content the compaction already wrote to disk+snapshot. The hub
        // canonical must converge so the authoritative-compaction commit's
        // `try_resolve_current_document_content` reads the compacted document.
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("attached-adopt.md");
        let pre_compact = "# doc\n\nturn 1\nturn 2\nturn 3\nturn 4 (kept)\n";
        std::fs::write(&file, pre_compact).unwrap();
        let compacted = "# doc\n\n*Compacted. 3 turns archived.*\nturn 4 (kept)\n";
        let changed = adopt_authoritative_text_for_file_with_authority(
            &file,
            compacted,
            CrdtAuthority::MultiReplica,
        )
        .unwrap();
        assert_eq!(changed, Some(true), "the stale canonical is converged");
    }

    #[test]
    fn apply_disk_change_host_is_none_when_headless() {
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("headless.md");
        std::fs::write(&file, "# doc\n\nbody\n").unwrap();
        // GitAuthoritative (no live editor) → no live canonical to reconcile.
        assert_eq!(
            apply_disk_change_for_file_with_authority(
                &file,
                "# doc\n\nchanged\n",
                CrdtAuthority::GitAuthoritative,
            )
            .unwrap(),
            None,
        );
    }

    #[test]
    fn apply_disk_change_host_reconciles_noop_when_editor_already_has_it() {
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("attached.md");
        // Seed the hub from this exact text; an identical disk change is a no-op.
        std::fs::write(&file, "# doc\n\nbody\n").unwrap();
        let outcome = apply_disk_change_for_file_with_authority(
            &file,
            "# doc\n\nbody\n",
            CrdtAuthority::MultiReplica,
        )
        .unwrap();
        assert_eq!(outcome, Some(DiskChangeOutcome::AlreadyReconciled));
    }

    #[test]
    fn route_signal_leaves_headless_disk_as_authority() {
        // No live editor → decide_watch_action yields ApplyAsDiskAuthority, which
        // the disk-authority load path owns — no marker for a supervisor to consume.
        let (_dir, file) = temp_doc("route-headless.md");
        let action =
            route_disk_change_signal(&file, &WatchDelivery::Change { generation: 1 }).unwrap();
        assert_eq!(action, WatchAction::ApplyAsDiskAuthority);
    }

    #[test]
    fn route_signal_ignores_non_change_delivery() {
        let (_dir, file) = temp_doc("route-echo.md");
        let action = route_disk_change_signal(&file, &WatchDelivery::SelfWriteEcho).unwrap();
        assert_eq!(action, WatchAction::None);
    }

    /// `#qtypeclobber`: the survival property, not just the routing verdict.
    /// A disk change that the additive delta cannot express makes
    /// `apply_disk_change` rebuild canonical from disk and re-bootstrap every
    /// live editor buffer. While an operator edit is in flight that rebuild is
    /// exactly what reverts their keystrokes, so the reconcile must be deferred
    /// and the canonical text left untouched.
    #[test]
    fn route_signal_defers_reconcile_and_preserves_editor_text_while_operator_edit_in_flight() {
        let (_dir, file) = temp_doc("route-defer.md");
        let editor_text = "# Plan\n\nGOOD\nOPERATOR-KEYSTROKES\n";
        std::fs::write(&file, editor_text).unwrap();
        let file_str = file.display().to_string();
        seed_live_reliable_sync_open(&file_str);
        register_replica_for_file(&file, "intellij:route-defer")
            .unwrap()
            .expect("live editor should register with the relay");

        // Something else rewrites the file out of band, dropping the operator's
        // still-unsaved line.
        std::fs::write(&file, "# Plan\n\nGOOD\n").unwrap();

        let action =
            route_disk_change_signal_with(&file, &WatchDelivery::Change { generation: 1 }, |_| {
                true
            })
            .unwrap();
        assert_eq!(action, WatchAction::DeferForEditSettle);
        let current = current_text_for_file(&file).unwrap();
        assert!(
            matches!(current, CurrentText::Current { ref text, .. } if text == editor_text),
            "a deferred reconcile must not overwrite the live editor buffer: {current:?}"
        );
    }

    /// The other half of the property: once the operator edit settles, the same
    /// delivery reconciles. A defer that never resolves would strand disk state.
    #[test]
    fn route_signal_reconciles_once_operator_edit_settles() {
        let (_dir, file) = temp_doc("route-settled.md");
        std::fs::write(&file, "# Plan\n\nGOOD\nCORRUPT-BLOCK\n").unwrap();
        let file_str = file.display().to_string();
        seed_live_reliable_sync_open(&file_str);
        register_replica_for_file(&file, "intellij:route-settled")
            .unwrap()
            .expect("live editor should register with the relay");

        std::fs::write(&file, "# Plan\n\nGOOD\n").unwrap();

        let action =
            route_disk_change_signal_with(&file, &WatchDelivery::Change { generation: 1 }, |_| {
                false
            })
            .unwrap();
        assert_eq!(action, WatchAction::ReconcileIntoCanonical);
        let current = current_text_for_file(&file).unwrap();
        assert!(
            matches!(current, CurrentText::Current { ref text, .. } if text == "# Plan\n\nGOOD\n"),
            "a settled reconcile must adopt the disk change: {current:?}"
        );
    }

    #[test]
    fn definitive_replica_and_native_save_refusals_share_transport_health() {
        for transport in ["crdt_replica_notify", "native_editor_save_request"] {
            let (dir, file) = temp_doc(&format!("{transport}.md"));
            std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
            std::fs::write(
                &file,
                format!("---\nsession: {transport}\n---\n\n# Session\n"),
            )
            .unwrap();
            let refusal = ReplicaSignalOutcome {
                found: 1,
                notified: 0,
                build_mismatches: Vec::new(),
                build_mismatch_refusals: Vec::new(),
                generation_mismatches: 0,
                definitive_refusals: 1,
                dead_endpoints: Vec::new(),
                endpoint_unregistered: false,
            };
            for attempt in 0..agent_doc_ipc_protocol::EDITOR_ENDPOINT_UNREGISTER_REFUSAL_THRESHOLD {
                record_replica_signal_transport_health(
                    &file,
                    Some(&format!("attempt-{attempt}")),
                    transport,
                    &refusal,
                )
                .unwrap();
            }
            let conn = agent_doc_sqlite::state_store::open_state_db(dir.path()).unwrap();
            let hash = agent_doc_fs::document_state_hash(&file).unwrap();
            let health =
                agent_doc_sqlite::state_store::load_editor_transport_health_from_db(&conn, &hash)
                    .unwrap()
                    .unwrap();
            assert!(health.degraded, "{transport} must drive degradation");
            assert_eq!(
                health.consecutive_rejections,
                agent_doc_ipc_protocol::EDITOR_ENDPOINT_UNREGISTER_REFUSAL_THRESHOLD,
                "{transport} must reach the endpoint-unregistration threshold"
            );

            let success = ReplicaSignalOutcome {
                found: 1,
                notified: 1,
                build_mismatches: Vec::new(),
                build_mismatch_refusals: Vec::new(),
                generation_mismatches: 0,
                definitive_refusals: 0,
                dead_endpoints: Vec::new(),
                endpoint_unregistered: false,
            };
            record_replica_signal_transport_health(&file, Some("success"), transport, &success)
                .unwrap();
            assert!(
                agent_doc_sqlite::state_store::load_editor_transport_health_from_db(&conn, &hash)
                    .unwrap()
                    .is_none(),
                "a proven {transport} success must recover the whole health episode"
            );
        }
    }

    /// `#crosstransportclear` regression, replaying the 2026-10-11 sdk.md
    /// wedge through the relay's own health fold: the editor refuses every
    /// native save while the replica rewake keeps ACKing. Before the fix each
    /// ACK deleted the row, the refusal run read 1 forever and nothing
    /// escalated. Now the run accumulates, degrades, and unregisters the
    /// refusing endpoint; an exact native-save receipt still recovers it.
    #[test]
    fn replica_notify_acks_do_not_erase_a_native_save_refusal_run() {
        let (dir, file) = temp_doc("crosstransport.md");
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        std::fs::write(&file, "---\nsession: crosstransport\n---\n\n# Session\n").unwrap();
        let outcome = |notified: usize, definitive_refusals: usize| ReplicaSignalOutcome {
            found: 1,
            notified,
            build_mismatches: Vec::new(),
            build_mismatch_refusals: Vec::new(),
            generation_mismatches: 0,
            definitive_refusals,
            dead_endpoints: Vec::new(),
            endpoint_unregistered: false,
        };
        let conn = agent_doc_sqlite::state_store::open_state_db(dir.path()).unwrap();
        let hash = agent_doc_fs::document_state_hash(&file).unwrap();
        let threshold = agent_doc_ipc_protocol::EDITOR_ENDPOINT_UNREGISTER_REFUSAL_THRESHOLD;
        for attempt in 0..threshold {
            record_replica_signal_transport_health(
                &file,
                Some("133762ee"),
                NATIVE_EDITOR_SAVE_TRANSPORT,
                &outcome(0, 1),
            )
            .unwrap();
            record_replica_signal_transport_health(
                &file,
                Some(&format!("rewake-{attempt}")),
                "crdt_replica_notify",
                &outcome(1, 0),
            )
            .unwrap();
            let health =
                agent_doc_sqlite::state_store::load_editor_transport_health_from_db(&conn, &hash)
                    .unwrap()
                    .expect("a replica ACK must not delete an open native-save refusal run");
            assert_eq!(health.consecutive_rejections, attempt + 1);
        }
        let health =
            agent_doc_sqlite::state_store::load_editor_transport_health_from_db(&conn, &hash)
                .unwrap()
                .unwrap();
        assert!(health.degraded, "the refusing endpoint must degrade");
        assert!(
            agent_doc_editor_transport_health_io::endpoint_unregistered(dir.path(), &file).unwrap(),
            "the refusal run must reach the unregister threshold"
        );

        record_replica_signal_transport_health(
            &file,
            Some("133762ee"),
            NATIVE_EDITOR_SAVE_TRANSPORT,
            &outcome(1, 0),
        )
        .unwrap();
        assert!(
            agent_doc_sqlite::state_store::load_editor_transport_health_from_db(&conn, &hash)
                .unwrap()
                .is_none(),
            "an exact native-save receipt is delivery proof and recovers the episode"
        );
    }

    /// Relay-hub SimWorld coverage for editor attach (`#resumefrontierlostonfailedattach`,
    /// `#lagcanonicalrollforward`).
    mod editor_attach_simworld;
}
