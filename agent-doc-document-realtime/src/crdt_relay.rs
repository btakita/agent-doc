//! Multiple-editor relay hub + ephemeral awareness (`#crdtauth4`, plan phase 5).
//!
//! A **star-topology relay hub** built on top of the state-vector sync primitive
//! ([`agent_doc_merge::crdt_sync`]) and gated by the CRDT-authority state machine
//! ([`crate::crdt_authority`]). It is the fan-out / registry
//! layer the plan calls for (`tasks/agent-doc/plan-crdt-authority-model.md`,
//! "Multiple editors"):
//!
//! - The **project controller/CP hosts the canonical replica**; editor replicas
//!   register/deregister with the hub. On a replica's local update the hub pulls
//!   that op into the canonical replica and **broadcasts only the missing update**
//!   to every OTHER live replica via the existing `diff(their_sv)` /
//!   `apply_update` state-vector machinery — never a whole-document snapshot after
//!   first contact (a registering replica bootstraps once from canonical's encoded
//!   state, then exchanges deltas).
//! - **Unique stable client-ids** are enforced: a collision is a hard error
//!   (collision = corruption per the plan). [`mint_client_id`] mints a
//!   deterministic id from a stable string identity.
//! - **Awareness / presence** ([`AwarenessChannel`]) is a SEPARATE in-memory
//!   structure (cursor / selection / user per client-id). It is explicitly **NOT
//!   part of the document CRDT, NOT persisted, NOT committed** — it is dropped on
//!   deregister and never reaches the durable CRDT projection / git.
//! - The **commit barrier is a consistent cut of the currently-live replicas**:
//!   [`RelayHub::commit_barrier`] flushes only the live members (reusing
//!   [`agent_doc_merge::crdt_sync::flush_to_commit_barrier`]) and never blocks on a
//!   slow / disconnected editor — a commit is a checkpoint, not a global lock. An
//!   offline editor contributes its ops at next sync ([`RelayHub::reconnect`]).
//! - **Offline → reconnect convergence**: a replica that missed updates while
//!   disconnected converges via a bidirectional state-vector catch-up on
//!   reconnect (no data loss — its offline edits flow into canonical and the
//!   missed updates flow back into it).
//!
//! Disk demotion (plan phase 6) lives alongside this: the canonical replica is
//! the live authority while a session is up; the durable CRDT projection is a
//! write-through **recovery projection only**. See [`RelayHub::projection_bytes`],
//! [`RelayHub::recover_from_projection`], [`RelayHub::reconcile_disk_projection`],
//! and [`DISK_IS_RECOVERY_PROJECTION_ONLY`].

use similar::{Algorithm, DiffOp, DiffTag, capture_diff_slices};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fmt::Write;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use lazily::{
    Computed, EphemeralMapCore, Source, ThreadSafeContext, ThreadSafeQueueCell, ThreadSafeSemTree,
    ThreadSafeSourceMap,
};
use parking_lot::{Condvar, Mutex};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use agent_doc_element::element::{self, Component};
use agent_doc_merge::captured_splice_request::{registration_rebase, single_splice};
use agent_doc_merge::crdt_sync::{
    ReplicaState, commit_barrier_ready, decode_update_ops, flush_to_commit_barrier,
};
pub use agent_doc_merge::crdt_sync::{TextSnapshot, TextSplice};
use agent_doc_merge::document_cell::{ThreadSafeDocumentCellTree, project_document};

use crate::crdt_authority::CrdtAuthority;

/// **Persistence-demotion contract (plan phase 6).** The CRDT bytes checkpointed
/// in `state.db` are a **durable recovery projection only** — never the coordination
/// medium and never the source of truth while a session is live. The Lazily-owned
/// canonical replica is authoritative; the ledger is recovered from on restart.
/// This constant is the
/// single in-code statement of that contract, asserted by tests and consulted by
/// callers that must not treat a persisted projection as authority.
pub const DISK_IS_RECOVERY_PROJECTION_ONLY: bool = true;

/// A tiny document may carry normal CRDT metadata that is much larger than its
/// visible text. Do not rotate epochs for that fixed overhead alone.
pub const AUTO_COMPACT_MIN_STATE_BYTES: usize = 1024 * 1024;
/// Beyond the fixed floor, keep retained history proportional to visible text.
pub const AUTO_COMPACT_TEXT_MULTIPLIER: usize = 8;
/// Leave room for state vectors and encoding metadata around the text payload.
pub const AUTO_COMPACT_STATE_SLACK_BYTES: usize = 64 * 1024;

/// Replaces [`automatic_history_compaction_limit`] with a fixed byte count in
/// a `test-support` build, so a fixture crosses compactions with short rows
/// instead of megabytes of history.
#[cfg(feature = "test-support")]
pub const TEST_HISTORY_COMPACTION_BYTES_ENV: &str = "AGENT_DOC_TEST_HISTORY_COMPACTION_BYTES";

#[cfg(feature = "test-support")]
fn test_history_compaction_limit() -> Option<usize> {
    static LIMIT: std::sync::OnceLock<Option<usize>> = std::sync::OnceLock::new();
    *LIMIT.get_or_init(|| {
        std::env::var(TEST_HISTORY_COMPACTION_BYTES_ENV)
            .ok()?
            .parse()
            .ok()
    })
}

pub fn automatic_history_compaction_limit(text_bytes: usize) -> usize {
    #[cfg(feature = "test-support")]
    if let Some(limit) = test_history_compaction_limit() {
        return limit;
    }
    let proportional = text_bytes
        .saturating_mul(AUTO_COMPACT_TEXT_MULTIPLIER)
        .saturating_add(AUTO_COMPACT_STATE_SLACK_BYTES);
    if AUTO_COMPACT_MIN_STATE_BYTES > proportional {
        AUTO_COMPACT_MIN_STATE_BYTES
    } else {
        proportional
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AutomaticHistoryCompaction {
    pub before_bytes: usize,
    pub after_bytes: usize,
    pub text_bytes: usize,
    pub limit_bytes: usize,
}

/// Explicit opt-in for the live, per-node document projection (`#cdtcutover`).
///
/// The projection is default-off while it gathers live-session evidence. An
/// explicit truthy value (`1`, `true`, `on`, or `yes`) enables it for newly
/// constructed relay hubs.
pub const CELL_DOC_TREE_CUTOVER_ENV: &str = "AGENT_DOC_CELL_DOC_TREE_CUTOVER";

fn cell_doc_tree_cutover_enabled() -> bool {
    std::env::var(CELL_DOC_TREE_CUTOVER_ENV)
        .ok()
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "on" | "yes"
            )
        })
        .unwrap_or(false)
}

struct LiveDocumentProjection {
    tree: ThreadSafeDocumentCellTree,
    unresolved_prompts: ThreadSafeSemTree<String, usize>,
}

impl LiveDocumentProjection {
    fn new(ctx: &ThreadSafeContext, document: &str) -> Self {
        let tree = ThreadSafeDocumentCellTree::from_document(ctx, document);
        let unresolved_prompts = tree.unresolved_prompt_counts(ctx);
        Self {
            tree,
            unresolved_prompts,
        }
    }

    fn update_to(&mut self, ctx: &ThreadSafeContext, old_document: &str, new_document: &str) {
        if old_document == new_document {
            return;
        }
        if self.tree.update_to(ctx, old_document, new_document) {
            self.unresolved_prompts = self.tree.unresolved_prompt_counts(ctx);
        }
    }
}

/// One registered editor replica's hub-side mirror.
struct Member {
    /// The supervisor's mirror of this editor's replica (synced via deltas).
    replica: ReplicaState,
    /// The last replica frontier the editor has either published itself or
    /// acknowledged as visibly projected. Unlike `replica`, this does not
    /// optimistically absorb outbound deliveries. It therefore preserves the
    /// semantic base of a local edit that races a controller replacement.
    observed_replica: ReplicaState,
    /// `#q-2ee6b28990cc`: this mirror as it was when a text rebuild retired
    /// the history the editor's own replica still holds. Updates the editor
    /// publishes until it registers again are encoded in that history, so
    /// they are read here and republished in the current one. `None` while
    /// the editor holds the current history, and after an edit that could
    /// not be carried over.
    retired_replica: Option<ReplicaState>,
    generation: u64,
    last_ack_generation: u64,
    pending: VecDeque<PendingReplicaUpdate>,
    /// `#pullnoackdeadlock`: how many times this member has been handed the same
    /// undelivered head without its ACK ever advancing. Reset by any ACK that
    /// moves `last_ack_generation`, and by a fresh enqueue.
    redeliveries_without_ack: u32,
    /// `#silentreplicabarrier` / `#pullthenstallbarrier`: bounded
    /// delivery-convergence waits that expired against this member's unacked
    /// head without convergence progress. Duplicate pulls preserve this evidence;
    /// ACK/projection or a fresh obligation resets it.
    barrier_waits_without_progress: u32,
    /// A released barrier still needs the editor to rebuild and visibly project
    /// the queued revision. This latch makes that recovery signal one-shot even
    /// when the replica keeps polling the same pending head.
    nonconvergence_recovery_signaled: bool,
    /// `#netadv3` F10: a recovery signal that did not reach the endpoint (a
    /// retryable disposition, or a send error) re-arms the latch with this
    /// backoff instead of leaving it latched forever. Counted in observations
    /// (pulls and expired barrier waits that re-ask), not in time.
    nonconvergence_recovery_retry: RecoveryRetryBackoff,
}

/// `#q-2ee6b28990cc`: an editor update made in a history the canonical was
/// rebuilt from, which cannot be carried into the current history. The update
/// was not applied. The editor must register again from its visible buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetiredHistoryEdit {
    pub client_id: u64,
}

impl std::fmt::Display for RetiredHistoryEdit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "replica {} edited a retired CRDT history and its edit does not merge with the rebuilt text; it must register again (#q-2ee6b28990cc)",
            self.client_id,
        )
    }
}

impl std::error::Error for RetiredHistoryEdit {}

/// An update of a retired history, restated in the current one.
struct RestatedUpdate {
    update: Vec<u8>,
    /// The member mirror's text before the restated edit.
    mirror_before: String,
}

/// Backoff for re-sending a non-convergence recovery that was lost (`#netadv3`
/// F10). A lost request and a lost answer are indistinguishable to the sender,
/// so the only safe responses are "send it again" or "re-derive it"; the
/// latch used to do neither and the refusing replica vetoed the receipt
/// forever (`formal/tla/VisibleDeliveryReceiptNet.tla`,
/// `VisibleDeliveryReceiptNetRecoveryLatchWedge`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct RecoveryRetryBackoff {
    /// Re-arms since the last forward progress.
    rearms: u32,
    /// Observations still to skip before the next claim may re-send.
    skip: u32,
}

/// First observation backoff after a lost recovery signal. Pulls run at a few
/// per second, so a duplicate-looking burst of pulls never re-sends at once.
pub const INITIAL_RECOVERY_RETRY_SKIP: u32 = 4;
/// Cap on the observation backoff between recovery re-sends (about a minute
/// of pulls).
pub const MAX_RECOVERY_RETRY_SKIP: u32 = 256;

impl RecoveryRetryBackoff {
    fn rearm(&mut self) {
        self.rearms = self.rearms.saturating_add(1);
        self.skip = INITIAL_RECOVERY_RETRY_SKIP
            .saturating_mul(1u32 << self.rearms.saturating_sub(1).min(16))
            .min(MAX_RECOVERY_RETRY_SKIP);
    }

    /// Spend one observation of the backoff; `true` once it is exhausted.
    fn ready(&mut self) -> bool {
        if self.skip == 0 {
            return true;
        }
        self.skip -= 1;
        false
    }
}

impl Member {
    /// Forward progress from this member clears every non-convergence streak.
    ///
    /// The two streaks bound different wedges (`#pullnoackdeadlock` a replica
    /// that pulls forever without ACKing, `#silentreplicabarrier` one that never
    /// pulls at all), but they are released by exactly the same evidence, so
    /// they are cleared together rather than at eight separate call sites each.
    fn clear_nonconvergence_streaks(&mut self) {
        self.redeliveries_without_ack = 0;
        self.barrier_waits_without_progress = 0;
        self.nonconvergence_recovery_signaled = false;
        self.nonconvergence_recovery_retry = RecoveryRetryBackoff::default();
    }

    /// Advance `observed_replica` to exactly `replica` once the editor has
    /// visibly projected everything the hub queued for it.
    ///
    /// This used to rebuild the mirror from `replica.encode_state()` on every
    /// such projection, which the editors report after nearly every update:
    /// a full columnar encode, a full decode into a fresh lazily graph, and —
    /// because a fresh graph has no order index to fold the next delta into —
    /// a whole-graph text projection on the next `relay_update_capture`. On a
    /// 500 KB session document that was most of a CPU-second and ~200 MB of
    /// transient allocation per editor per edit, all under the document's hub
    /// lock. The observed mirror only ever holds a subset of `replica`'s
    /// operations (the editor's own updates plus acknowledged deliveries, all
    /// of which `replica` also absorbed), so the missing suffix is exactly
    /// `replica.diff(observed frontier)`. The rebuild stays as the fallback
    /// whenever the catch-up does not provably land on the same frontier and
    /// text.
    fn catch_up_observed_replica(&mut self, client_id: u64) -> Result<()> {
        let observed_frontier = self.observed_replica.state_vector();
        let caught_up = self
            .replica
            .covers_state_vector(&observed_frontier)
            .unwrap_or(false)
            && self
                .replica
                .diff(&observed_frontier)
                .and_then(|missing| self.observed_replica.apply_update(&missing))
                .is_ok()
            && self.observed_replica.state_vector() == self.replica.state_vector()
            && self.observed_replica.text() == self.replica.text();
        if !caught_up {
            self.observed_replica =
                ReplicaState::from_encoded(client_id, &self.replica.encode_state())?;
        }
        Ok(())
    }
}

/// `#pullnoackdeadlock`: redeliveries of one unacked head before a replica stops
/// holding the convergence barrier.
///
/// A healthy editor ACKs the delivery it just pulled, so this is never reached.
/// The wedge it bounds is a replica that pulls forever and never ACKs: observed
/// 2026-08-09 on `tasks/agent-doc/agent-doc-bugs2.md`, where client
/// `5162727547735464` re-pulled `current_generation=5 last_ack_generation=4` at
/// ~2/s indefinitely — 23372 `delivery_converged=false` observations — wedging
/// every write behind the delivery barrier and making preflight refuse
/// admission with `Lazily current authority remained delivery_pending`.
///
/// At the observed ~2 pulls/second this is roughly 25 seconds of a replica
/// asking for the same bytes over and over, which no healthy editor does.
pub const MAX_REDELIVERIES_WITHOUT_ACK: u32 = 50;

/// `#silentreplicabarrier`: expired delivery-convergence waits before a replica
/// that has said *nothing* stops holding the barrier.
///
/// [`MAX_REDELIVERIES_WITHOUT_ACK`] bounds a replica that keeps pulling the same
/// head. It cannot bound a replica that never pulls: its counter only advances
/// inside [`RelayHub::pending_updates`], so a member that registers and then goes
/// silent holds [`RelayHub::delivery_converged`] false forever. Observed
/// 2026-09-12 on `tasks/agent-doc/agent-doc-bugs.md`, where a JetBrains replica
/// restart left client `2121428668057853` registered with a queued canonical
/// projection receipt and zero subsequent traffic — no pull, no ACK, no
/// projection — so `redeliveries_without_ack` stayed at 0 while every preflight
/// refused admission with `Lazily current authority remained delivery_pending`.
///
/// The charge is one expired bounded wait on the delivery-convergence cell. That
/// wait returns early on *any* delivery-epoch change, so an expiry proves nothing
/// moved: no ACK, no enqueue, no liveness transition. Preflight parks in 500ms
/// slices for a ~3s budget, so a single preflight attempt charges ~6 and fails
/// closed on a frontier it cannot yet distinguish from a slow one; a second
/// attempt crosses this threshold and admits. Pulling the same unacknowledged head
/// is liveness, but it is not convergence progress and therefore does not erase
/// this independent stalled-wait evidence.
pub const MAX_BARRIER_WAITS_WITHOUT_PROGRESS: u32 = 12;

/// A fan-out packet: an `update` (delta) originating from `origin` that must be
/// delivered to each replica in `targets`. Returned by
/// [`RelayHub::submit_local`] so a caller (or a SimWorld) controls delivery
/// timing / ordering; [`RelayHub::apply_local`] delivers immediately.
#[derive(Debug, Clone)]
pub struct BroadcastPacket {
    /// The replica whose local edit produced this update.
    pub origin: u64,
    /// The incremental update (only the new op(s)) to apply on each target.
    pub update: Vec<u8>,
    /// The currently-live replicas that should receive `update` — the OTHER
    /// members, plus `origin` itself when `component_isolation_reconciled` is set
    /// (a repair has to reach the buffer that can see the damage).
    pub targets: Vec<u64>,
    /// `#reconcilesyntheticbase`: the raw union materialized this member's ops in
    /// a region the member never edited, and the hub restored ONLY those regions
    /// to the content the canonical already held. `update` carries the restoring
    /// ops like any other delta; no lineage is rotated and no replica is
    /// rebootstrapped. Previously this reported a whole-document rebuild from a
    /// merge taken over a synthetic base, which reset every replica.
    pub component_isolation_reconciled: bool,
    /// `#queuelineclobber`: the region-scoped repair was REFUSED because it would
    /// have dropped text this member had just inserted, so the raw union was
    /// published instead. Callers log this: the member's characters demonstrably
    /// landed outside the component it was editing, and the only repair available
    /// would delete them, which is a defect to investigate rather than a steady
    /// state.
    pub component_isolation_refused_lossy: bool,
    /// `#cpwritecomponentscoped`: whether this packet's edits were bounded by a
    /// caller-declared component scope, and if not, why. Only a CP write can
    /// declare a scope; member-originated packets are always
    /// [`ComponentScopeOutcome::NotRequested`].
    pub component_scope: ComponentScopeOutcome,
}

/// One supervisor-to-editor delivery awaiting a matching visible-state projection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingReplicaUpdate {
    pub patch_id: String,
    pub origin: u64,
    pub target: u64,
    pub generation: u64,
    /// Hash of the canonical visible text the editor must actually show before
    /// this delivery may advance the projection frontier. Generation alone proves only
    /// that a frame was handled, not that the native replica and editor buffer
    /// converged (#crdt-content-ack).
    pub expected_content_hash: String,
    pub update: Vec<u8>,
    /// The hub's [`RelayHub::history_lineage`] when this update was encoded
    /// (`#deliverylineagestamp`). An update names op ids of exactly one CRDT
    /// history; the editor compares this stamp with the history lineage its
    /// registration bootstrapped from and refuses a mismatch, which catches a
    /// cross-history delta whose op ids are all new to the replica (the shape
    /// [`ReplicaState::apply_update_verified`] cannot detect).
    pub history_lineage: String,
}

/// Whether an editor replica must refuse a controller delivery
/// (`#deliverylineagestamp`): its registration bootstrapped history
/// `registered`, and the delivery is stamped with history `stamped`.
///
/// A missing value on either side is *unknown*, never a mismatch: an older
/// controller sends no stamp and an older registration recorded none, and both
/// keep the behaviour they had before the stamp existed. Only two known,
/// different histories refuse.
pub fn delivery_history_lineage_mismatch(registered: Option<&str>, stamped: Option<&str>) -> bool {
    matches!(
        (registered, stamped),
        (Some(registered), Some(stamped))
            if !registered.is_empty() && !stamped.is_empty() && registered != stamped
    )
}

fn content_hash(text: &str) -> String {
    let mut out = String::with_capacity(64);
    for byte in Sha256::digest(text.as_bytes()) {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Line Myers above this many bytes is replaced by anchored line spans.
///
/// The same bound as a component-body diff: a bugs-sized session document must
/// not hand Myers the unpeeled middle of a `queue_maintenance` write.
const SPAN_LINE_MYERS_MAX_BYTES: usize = 64 * 1024;

/// A hunk whose deleted or inserted text exceeds this is one replacement.
/// Character-peeling a multi-kilobyte row is the diff that pegged the controller.
const ROW_REPLACEMENT_MAX_BYTES: usize = 2048;

/// Split a whole-document CP replacement into the disjoint codepoint spans that
/// actually changed (`#exchangetypingrevert`), highest offset first.
///
/// Peeling one shared prefix and one shared suffix (what this replaced) means
/// every difference collapses into a SINGLE delete+insert span running from the
/// first differing character to the last. A `queue_maintenance` write that
/// strikes a queue line *and* rewrites the status line therefore tombstoned
/// every character between those two regions — whole untouched components and
/// both of their markers included — and reinserted them as brand-new
/// characters. An insertion a member made concurrently inside that range is
/// anchored among those tombstones, so the raw union materializes it on the far
/// side of a component marker and `relay_update_capture`'s isolation reconcile
/// rebootstraps the hub from the reconciled text. That rebootstrap is what the
/// operator sees as their own exchange typing reverting under them.
///
/// Diffing per line first keeps the tombstoned set to the lines the CP actually
/// rewrote. A component the write left byte-identical keeps its original
/// character identities, so a concurrent insertion inside it merges natively
/// with no cross-component union to reconcile at all.
///
/// Every returned span addresses the PRE-edit text, so they are ordered by
/// descending offset: applying them in order never invalidates a later offset.
fn minimal_char_span_edits(current: &str, content: &str) -> Result<Vec<(u32, u32, String)>> {
    if current == content {
        return Ok(Vec::new());
    }
    let current_lines = split_lines_inclusive(current);
    let content_lines = split_lines_inclusive(content);
    let mut line_start_chars = Vec::with_capacity(current_lines.len() + 1);
    let mut running = 0usize;
    line_start_chars.push(running);
    for line in &current_lines {
        running += line.chars().count();
        line_start_chars.push(running);
    }

    // Myers is O(N*D); on a 60KB session document a full rewrite would make D
    // the whole document. Peeling the identical head and tail first is linear
    // and leaves Myers only the region that actually differs, which is what a CP
    // write always is. Offsets stay in whole-document space via `head`.
    let mut head = 0usize;
    while head < current_lines.len().min(content_lines.len())
        && current_lines[head] == content_lines[head]
    {
        head += 1;
    }
    let mut tail = 0usize;
    while tail < current_lines.len() - head
        && tail < content_lines.len() - head
        && current_lines[current_lines.len() - 1 - tail]
            == content_lines[content_lines.len() - 1 - tail]
    {
        tail += 1;
    }
    let current_middle = &current_lines[head..current_lines.len() - tail];
    let content_middle = &content_lines[head..content_lines.len() - tail];

    // Merge adjacent non-equal ops (Myers emits Delete then Insert for a
    // replacement) so one changed region becomes one span rather than two
    // spans sharing an offset, whose relative order a sort could not preserve.
    let mut hunks: Vec<(std::ops::Range<usize>, std::ops::Range<usize>)> = Vec::new();
    for op in span_line_diff_ops(current_middle, content_middle) {
        if op.tag() == DiffTag::Equal {
            continue;
        }
        let (old, new) = (
            op.old_range().start + head..op.old_range().end + head,
            op.new_range().start + head..op.new_range().end + head,
        );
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

    let mut edits = Vec::with_capacity(hunks.len());
    for (old, new) in hunks {
        let deleted_bytes: usize = current_lines[old.clone()]
            .iter()
            .map(|line| line.len())
            .sum();
        let inserted_bytes: usize = content_lines[new.clone()]
            .iter()
            .map(|line| line.len())
            .sum();
        if deleted_bytes > ROW_REPLACEMENT_MAX_BYTES || inserted_bytes > ROW_REPLACEMENT_MAX_BYTES {
            let delete_len: usize = current_lines[old.clone()]
                .iter()
                .map(|line| line.chars().count())
                .sum();
            let insert: String = content_lines[new].concat();
            if delete_len == 0 && insert.is_empty() {
                continue;
            }
            edits.push((
                line_start_chars[old.start]
                    .try_into()
                    .map_err(|_| anyhow!("canonical edit offset exceeds CRDT codepoint range"))?,
                delete_len
                    .try_into()
                    .map_err(|_| anyhow!("canonical edit length exceeds CRDT codepoint range"))?,
                insert,
            ));
            continue;
        }
        let deleted: Vec<char> = current_lines[old.clone()].concat().chars().collect();
        let inserted: Vec<char> = content_lines[new].concat().chars().collect();
        // Line granularity bounds the blast radius; peeling the hunk's own
        // shared prefix/suffix keeps a one-character edit a one-character edit.
        let mut lead = 0usize;
        while lead < deleted.len() && lead < inserted.len() && deleted[lead] == inserted[lead] {
            lead += 1;
        }
        let mut tail = 0usize;
        while tail < deleted.len() - lead
            && tail < inserted.len() - lead
            && deleted[deleted.len() - 1 - tail] == inserted[inserted.len() - 1 - tail]
        {
            tail += 1;
        }
        let delete_len = deleted.len() - lead - tail;
        let insert: String = inserted[lead..inserted.len() - tail].iter().collect();
        if delete_len == 0 && insert.is_empty() {
            continue;
        }
        edits.push((
            (line_start_chars[old.start] + lead)
                .try_into()
                .map_err(|_| anyhow!("canonical edit offset exceeds CRDT codepoint range"))?,
            delete_len
                .try_into()
                .map_err(|_| anyhow!("canonical edit length exceeds CRDT codepoint range"))?,
            insert,
        ));
    }
    edits.sort_unstable_by_key(|edit| std::cmp::Reverse(edit.0));
    Ok(edits)
}

/// Derive position-preserving edits when a component changed only by queue
/// lifecycle markers.
///
/// Repeated prompts make a line-level Myers diff ambiguous: it may align an
/// updated row with a later near-duplicate and express a one-glyph marker
/// transition as a large delete/reinsert. In a CRDT that broad tombstone can
/// intersect a concurrent editor insertion and fork the operator's text onto a
/// second lineage. Stripping lifecycle markers gives us a stronger identity
/// proof: when the stripped bodies are byte-identical, every line has the same
/// non-lifecycle payload at the same position. Diffing each corresponding line
/// independently is therefore complete and cannot reach a sibling row.
fn lifecycle_marker_only_char_span_edits(
    current: &str,
    content: &str,
) -> Result<Option<Vec<(u32, u32, String)>>> {
    let current_lines = split_lines_inclusive(current);
    let content_lines = split_lines_inclusive(content);
    if current_lines.len() != content_lines.len() {
        return Ok(None);
    }

    fn without_projection_prefix(line: &str) -> Option<String> {
        let indent_end = line
            .find(|ch| ch != ' ' && ch != '\t')
            .unwrap_or(line.len());
        let rest = &line[indent_end..];
        let marker = rest.chars().next()?;
        if !matches!(marker, '-' | '*' | '+') {
            return None;
        }
        let mut payload_start = indent_end + marker.len_utf8();
        let whitespace = line[payload_start..]
            .find(|ch| ch != ' ' && ch != '\t')
            .unwrap_or(line.len() - payload_start);
        if whitespace == 0 {
            return None;
        }
        payload_start += whitespace;

        // Backlog/run rows may have a Markdown task checkbox between the list
        // marker and the lifecycle prefix. It is structural, not projection.
        let payload = &line[payload_start..];
        if payload.len() >= 3
            && payload.as_bytes()[0] == b'['
            && payload.as_bytes()[2] == b']'
            && matches!(payload.as_bytes()[1], b' ' | b'x' | b'X' | b'/')
        {
            let checkbox_end = payload_start + 3;
            let checkbox_space = line[checkbox_end..]
                .find(|ch| ch != ' ' && ch != '\t')
                .unwrap_or(line.len() - checkbox_end);
            if checkbox_space > 0 {
                payload_start = checkbox_end + checkbox_space;
            }
        }

        let stripped =
            agent_doc_element_queue::strip_attempt_projection_prefix(&line[payload_start..]);
        Some(format!("{}{}", &line[..payload_start], stripped))
    }

    if current_lines
        .iter()
        .zip(content_lines.iter())
        .any(|(before, after)| {
            before != after
                && match (
                    without_projection_prefix(before),
                    without_projection_prefix(after),
                ) {
                    (Some(before), Some(after)) => before != after,
                    _ => true,
                }
        })
    {
        return Ok(None);
    }

    let mut edits = Vec::new();
    let mut base = 0u32;
    for (before, after) in current_lines.iter().zip(content_lines.iter()) {
        for (offset, delete_len, insert) in minimal_char_span_edits(before, after)? {
            edits.push((
                base.checked_add(offset)
                    .ok_or_else(|| anyhow!("canonical edit offset exceeds CRDT codepoint range"))?,
                delete_len,
                insert,
            ));
        }
        let line_chars: u32 = before
            .chars()
            .count()
            .try_into()
            .map_err(|_| anyhow!("canonical edit offset exceeds CRDT codepoint range"))?;
        base = base
            .checked_add(line_chars)
            .ok_or_else(|| anyhow!("canonical edit offset exceeds CRDT codepoint range"))?;
    }
    edits.sort_unstable_by_key(|edit| std::cmp::Reverse(edit.0));
    Ok(Some(edits))
}

/// Recover the visible insertion strings carried by one text-CRDT delta.
///
/// Existing characters appear in a delta only when their tombstone changed, so
/// live operations are newly inserted characters. A local insertion is a causal
/// chain: each character names the preceding inserted character as its origin.
/// One published delta may contain several edits from the same peer with
/// consecutive counters, so origin discontinuities—not counter gaps—separate
/// the lossless strings that can serve as structural-repair evidence.
fn visible_insertion_runs(delta: &[u8]) -> Result<Vec<String>> {
    let mut by_peer = BTreeMap::<u64, Vec<_>>::new();
    for op in decode_update_ops(delta)? {
        if op.deleted.is_none() {
            by_peer.entry(op.id.peer()).or_default().push((
                op.id.counter(),
                op.origin.map(|origin| (origin.counter(), origin.peer())),
                op.ch,
            ));
        }
    }

    let mut runs = Vec::new();
    for (&peer, entries) in &mut by_peer {
        entries.sort_unstable_by_key(|(counter, _, _)| *counter);
        let mut prior = None::<(u64, u64)>;
        let mut run = String::new();
        for &(counter, origin, ch) in entries.iter() {
            if prior.is_some_and(|prior_id| origin != Some(prior_id)) && !run.is_empty() {
                runs.push(std::mem::take(&mut run));
            }
            run.push(ch);
            // Every entry in this bucket has the same peer. Preserve it in the
            // causal id rather than treating consecutive Lamport counters as a
            // single insertion: one published delta can contain several edits
            // at unrelated document positions.
            prior = Some((counter, peer));
        }
        if !run.is_empty() {
            runs.push(run);
        }
    }
    Ok(runs)
}

/// Outcome of the component-scope check a CP write carried (`#cpwritecomponentscoped`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComponentScopeOutcome {
    /// The caller supplied no scope, so the changed regions were rediscovered
    /// by a whole-document text diff.
    NotRequested,
    /// The scope resolved against both documents and the edits were computed
    /// **only** inside the scoped component bodies.
    Enforced,
    /// A scoped component is absent from one of the two documents, so the write
    /// is materializing or removing a component rather than editing one. The
    /// scope cannot bound such a write, so the unscoped path was used; callers
    /// log this because a steady-state CP write should not hit it.
    Unresolvable,
}

/// Char offset of `byte_offset` in `doc`.
fn char_offset_of(doc: &str, byte_offset: usize) -> usize {
    doc[..byte_offset].chars().count()
}

/// Edits for a CP write that declared which components it mutates
/// (`#cpwritecomponentscoped`).
///
/// The whole-document diff is never taken. Each scoped component body is diffed
/// against its counterpart and the resulting spans are shifted into document
/// space, so no edit can be emitted for any other region — the property the
/// scope exists to provide. Everything outside the scoped bodies must match
/// exactly; a target that moved text outside its own scope is a CP defect and is
/// refused here rather than published to every replica.
fn component_scoped_char_span_edits(
    current: &str,
    content: &str,
    scope: &agent_doc_element::ComponentWriteScope,
) -> Result<Option<Vec<(u32, u32, String)>>> {
    let (Some(current_bodies), Some(content_bodies)) = (
        agent_doc_element::component_scope::scoped_component_bodies(current, scope),
        agent_doc_element::component_scope::scoped_component_bodies(content, scope),
    ) else {
        return Ok(None);
    };
    if current_bodies.len() != content_bodies.len() {
        return Ok(None);
    }
    if agent_doc_element::component_scope::text_outside_bodies(current, &current_bodies)
        != agent_doc_element::component_scope::text_outside_bodies(content, &content_bodies)
    {
        return Err(anyhow!(
            "CP write changed text outside its declared component scope [{}]; refusing to publish (#cpwritecomponentscoped)",
            scope
                .components()
                .iter()
                .map(|component| format!("{}:{}", component.name, component.occurrence))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    let mut edits = Vec::new();
    for (current_body, content_body) in current_bodies.iter().zip(content_bodies.iter()) {
        let before = &current[current_body.clone()];
        let after = &content[content_body.clone()];
        if before == after {
            continue;
        }
        let base: u32 = char_offset_of(current, current_body.start)
            .try_into()
            .map_err(|_| anyhow!("canonical edit offset exceeds CRDT codepoint range"))?;
        let body_edits = match lifecycle_marker_only_char_span_edits(before, after)? {
            Some(edits) => edits,
            None => minimal_char_span_edits(before, after)?,
        };
        for (offset, delete_len, insert) in body_edits {
            edits.push((
                base.checked_add(offset)
                    .ok_or_else(|| anyhow!("canonical edit offset exceeds CRDT codepoint range"))?,
                delete_len,
                insert,
            ));
        }
    }
    // Highest offset first, so applying them in order keeps every later offset
    // valid — the same contract `minimal_char_span_edits` publishes.
    edits.sort_unstable_by_key(|edit| std::cmp::Reverse(edit.0));
    Ok(Some(edits))
}

/// Split on `\n` while keeping each terminator with its line, so concatenating
/// the result reproduces the input exactly.
fn split_lines_inclusive(text: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut start = 0usize;
    for (index, ch) in text.char_indices() {
        if ch == '\n' {
            lines.push(&text[start..index + 1]);
            start = index + 1;
        }
    }
    if start < text.len() {
        lines.push(&text[start..]);
    }
    lines
}

/// Line diff of a peeled middle. Small middles keep Myers, including the
/// existing two-region session fixtures. A larger middle uses lines that are
/// unique on both sides as anchors and Myers only the gaps between them, so
/// two distant edits do not tombstone the component in between. A gap that is
/// itself a whole document, or one multi-kilobyte row, is one replacement.
fn span_line_diff_ops(current: &[&str], content: &[&str]) -> Vec<DiffOp> {
    let current_bytes: usize = current.iter().map(|line| line.len()).sum();
    let content_bytes: usize = content.iter().map(|line| line.len()).sum();
    if current_bytes <= SPAN_LINE_MYERS_MAX_BYTES && content_bytes <= SPAN_LINE_MYERS_MAX_BYTES {
        return capture_diff_slices(Algorithm::Myers, current, content);
    }
    anchored_line_diff_ops(current, content)
}

fn anchored_line_diff_ops(current: &[&str], content: &[&str]) -> Vec<DiffOp> {
    let mut ops = Vec::new();
    let mut old_cursor = 0usize;
    let mut new_cursor = 0usize;
    for (old_index, new_index) in unique_increasing_anchors(current, content) {
        push_line_gap(
            &mut ops, current, content, old_cursor, old_index, new_cursor, new_index,
        );
        ops.push(DiffOp::Equal {
            old_index,
            new_index,
            len: 1,
        });
        old_cursor = old_index + 1;
        new_cursor = new_index + 1;
    }
    push_line_gap(
        &mut ops,
        current,
        content,
        old_cursor,
        current.len(),
        new_cursor,
        content.len(),
    );
    ops
}

fn unique_increasing_anchors(current: &[&str], content: &[&str]) -> Vec<(usize, usize)> {
    let mut current_counts: HashMap<&str, usize> = HashMap::new();
    let mut content_counts: HashMap<&str, usize> = HashMap::new();
    for line in current {
        *current_counts.entry(*line).or_default() += 1;
    }
    for line in content {
        *content_counts.entry(*line).or_default() += 1;
    }
    let mut current_at: HashMap<&str, usize> = HashMap::new();
    for (index, line) in current.iter().enumerate() {
        if current_counts.get(line) == Some(&1) && content_counts.get(line) == Some(&1) {
            current_at.insert(*line, index);
        }
    }
    let mut anchors = Vec::new();
    let mut last_old = -1isize;
    for (new_index, line) in content.iter().enumerate() {
        let Some(&old_index) = current_at.get(line) else {
            continue;
        };
        if (old_index as isize) <= last_old {
            continue;
        }
        anchors.push((old_index, new_index));
        last_old = old_index as isize;
    }
    anchors
}

fn push_line_gap(
    ops: &mut Vec<DiffOp>,
    current: &[&str],
    content: &[&str],
    old_start: usize,
    old_end: usize,
    new_start: usize,
    new_end: usize,
) {
    if old_start == old_end && new_start == new_end {
        return;
    }
    let old_gap = &current[old_start..old_end];
    let new_gap = &content[new_start..new_end];
    if line_gap_uses_myers(old_gap, new_gap) {
        for op in capture_diff_slices(Algorithm::Myers, old_gap, new_gap) {
            ops.push(shift_diff_op(op, old_start, new_start));
        }
        return;
    }
    let old_len = old_end - old_start;
    let new_len = new_end - new_start;
    ops.push(if new_len == 0 {
        DiffOp::Delete {
            old_index: old_start,
            old_len,
            new_index: new_start,
        }
    } else if old_len == 0 {
        DiffOp::Insert {
            old_index: old_start,
            new_index: new_start,
            new_len,
        }
    } else {
        DiffOp::Replace {
            old_index: old_start,
            old_len,
            new_index: new_start,
            new_len,
        }
    });
}

fn line_gap_uses_myers(old_lines: &[&str], new_lines: &[&str]) -> bool {
    let old_bytes: usize = old_lines.iter().map(|line| line.len()).sum();
    let new_bytes: usize = new_lines.iter().map(|line| line.len()).sum();
    if old_bytes > SPAN_LINE_MYERS_MAX_BYTES || new_bytes > SPAN_LINE_MYERS_MAX_BYTES {
        return false;
    }
    let single_row = old_lines.len() <= 1 && new_lines.len() <= 1;
    !(single_row
        && (old_bytes > ROW_REPLACEMENT_MAX_BYTES || new_bytes > ROW_REPLACEMENT_MAX_BYTES))
}

fn shift_diff_op(op: DiffOp, old_base: usize, new_base: usize) -> DiffOp {
    match op {
        DiffOp::Equal {
            old_index,
            new_index,
            len,
        } => DiffOp::Equal {
            old_index: old_index + old_base,
            new_index: new_index + new_base,
            len,
        },
        DiffOp::Delete {
            old_index,
            old_len,
            new_index,
        } => DiffOp::Delete {
            old_index: old_index + old_base,
            old_len,
            new_index: new_index + new_base,
        },
        DiffOp::Insert {
            old_index,
            new_index,
            new_len,
        } => DiffOp::Insert {
            old_index: old_index + old_base,
            new_index: new_index + new_base,
            new_len,
        },
        DiffOp::Replace {
            old_index,
            old_len,
            new_index,
            new_len,
        } => DiffOp::Replace {
            old_index: old_index + old_base,
            old_len,
            new_index: new_index + new_base,
            new_len,
        },
    }
}

/// Delivery/ACK state for one registered editor replica.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplicaDeliverySnapshot {
    pub client_id: u64,
    pub live: bool,
    pub pending_updates: usize,
    pub current_generation: u64,
    pub last_ack_generation: u64,
    /// `#pullnoackdeadlock`: redeliveries of the same unacked head.
    pub redeliveries_without_ack: u32,
    /// Whether this replica still blocks [`RelayHub::delivery_converged`].
    pub holds_delivery_barrier: bool,
}

/// Outcome of routing an out-of-band disk change into the hub
/// ([`RelayHub::apply_disk_change`]). This is the CP-replica side of the
/// file-watch propagation path (`plan-crdt-scramble-and-disk-propagation.md`
/// Phases C/D): the watcher hands the settled disk text to the hub, and the hub
/// decides how it relates to the live canonical replica.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DiskChangeOutcome {
    /// The canonical replica already reflects the disk text — a live editor that
    /// authored the change (or a peer that already pulled it) means reconcile is
    /// a **no-op**. This is the "editor buffer already has the changes" case
    /// (goal 5): nothing to propagate.
    AlreadyReconciled,
    /// The disk was corrected **out of band** (a `git checkout HEAD` /
    /// `reset --from-current` / external edit the hub did not author) in a way the
    /// additive CRDT delta cannot express — typically a content-removing
    /// correction. The canonical replica was rebuilt from disk and hub-side member
    /// mirrors reseeded, but the `live_members` live editor buffers still hold the
    /// stale text. Propagating a *deletion* to them needs a replace-capable
    /// delivery (Phase D2 — a bootstrap/replace message the editor applies by
    /// replacing its buffer, not CRDT-merging). Until D2 lands, the caller must
    /// re-bootstrap those editors; this variant makes that requirement explicit
    /// rather than silently leaving them stale.
    RebuiltFromDisk { live_members: usize },
    /// No commit baseline had been recorded yet (a hub allocated mid-session
    /// before its first finalize), so the disk text was adopted as the baseline
    /// without touching the canonical replica — a later out-of-band correction is
    /// now detectable. The canonical still differs from disk; the change is
    /// deferred to the normal editor-delta / commit-barrier path rather than being
    /// forced through here.
    BaselineDeferred,
}

/// Result of admitting a durable document-op batch into the canonical CRDT.
/// Additive updates are idempotent only inside one CRDT lineage; a batch from
/// an obsolete lineage or one whose visible projection is structurally unsafe
/// is terminally quarantined so reliable-sync can advance its ACK cursor
/// without corrupting the canonical.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DocumentOpDeltaOutcome {
    Applied {
        changed: bool,
    },
    StaleLineage,
    LegacyQuarantined,
    /// The matching-lineage delta would make binary-owned component markers
    /// structurally invalid and no unique lossless repair was provable. This is
    /// a permanent admission result, not a retryable transport failure.
    StructuralQuarantined,
}

impl DocumentOpDeltaOutcome {
    /// Whether this terminal outcome must also fence the live replica(s) that
    /// authored the rejected operations. A durable frame and a direct replica
    /// update are two transports for the same CRDT intent; quarantining only the
    /// durable copy would let the direct transport replay stale state.
    pub const fn requires_origin_projection(self) -> bool {
        matches!(
            self,
            Self::StaleLineage | Self::LegacyQuarantined | Self::StructuralQuarantined
        )
    }
}

/// Observable result of fencing registered replica origins after a durable
/// document-op quarantine.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DocumentOpOriginFence {
    pub registered_origins: usize,
    pub projections_queued: usize,
}

/// `#attachauthorattribution`: the most attributed binary-authored writes one
/// hub remembers. Each entry is one hash, so the bound is a few KiB.
pub const BINARY_WRITE_ATTRIBUTION_CAPACITY: usize = 64;

/// Retained binary-authored branches kept while a controller and an editor
/// temporarily carry different canonical frontiers across a handoff.
pub const BINARY_WRITE_ATTRIBUTION_BRANCH_CAPACITY: usize = 8;

/// One canonical generation that agent-doc's own binary-authored writes carried
/// forward to the current canonical (`#attachauthorattribution`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BinaryAttributedAncestor {
    /// `sha256` hex of the canonical text immediately before the write.
    pub content_hash: String,
    /// The binary write's `source` label (e.g. `queue_claim_runtime_projection`).
    pub source: String,
}

/// `#attachauthorattribution`: the unbroken run of binary-authored canonical
/// writes that produced the current canonical, recorded by the hub as each
/// write lands.
///
/// After the 2026-11-05 IDE restart a JetBrains replica attach was refused as
/// `ambiguous-retained-projection` although every canonical-vs-buffer
/// difference was a queue marker projection agent-doc had written itself while
/// no editor replica was attached (`📥` lifecycle icons and subagent claim
/// markers). The restarted editor's buffer was the canonical generation before
/// those writes; nothing in the attach evidence said so, because the IDE had
/// discarded its settled shadow.
///
/// The record is an op record, never a reading of the text: an entry exists
/// only because the hub applied that write through
/// [`RelayHub::apply_binary_authored_replace_scoped`]. The run is a hash
/// chain: each write's pre-image must be the previous write's post-image
/// ([`Self::tip`]), so any canonical change that did not come through a
/// recorded binary write (an editor relay update, a durable document-op
/// delta, a disk rebuild, a reseed) breaks it and the next binary write
/// starts a fresh run. A read checks the tip against the current canonical,
/// so an unrecorded change after the last write empties the answer without
/// hooking every mutation path. The record is content-addressed, so it can
/// outlive the process that wrote it: the relay keeps a durable copy, and a hub
/// whose canonical is not exactly the tip reads as "unattributed" (fail closed).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BinaryWriteAttribution {
    /// Oldest first.
    ancestors: VecDeque<BinaryAttributedAncestor>,
    /// `sha256` hex of the canonical the newest recorded write produced.
    tip: Option<String>,
    /// Superseded binary-authored runs whose exact tips may still return from a
    /// retained editor frontier. New binaries can read records written before
    /// this field existed because serde defaults it to empty.
    #[serde(default)]
    retained_runs: VecDeque<BinaryWriteAttributionRun>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct BinaryWriteAttributionRun {
    ancestors: VecDeque<BinaryAttributedAncestor>,
    tip: String,
}

impl BinaryWriteAttribution {
    /// Record one binary-authored write `before -> after` (both hashes).
    pub fn record(&mut self, before_hash: &str, after_hash: &str, source: &str) {
        if before_hash == after_hash {
            return;
        }
        if self.tip.as_deref() != Some(before_hash) {
            // A replacement controller can branch from its recovered cut while
            // an editor still carries the predecessor's binary-authored tip.
            // Keep that exact content-addressed run: if the retained editor
            // frontier later returns its tip, registration can still prove its
            // expected cut. Any other canonical remains unattributed.
            if let Some(tip) = self.tip.take()
                && !self.ancestors.is_empty()
            {
                self.retained_runs.retain(|run| run.tip != tip);
                self.retained_runs.push_back(BinaryWriteAttributionRun {
                    ancestors: std::mem::take(&mut self.ancestors),
                    tip,
                });
                while self.retained_runs.len() > BINARY_WRITE_ATTRIBUTION_BRANCH_CAPACITY {
                    self.retained_runs.pop_front();
                }
            }
            self.ancestors.clear();
        }
        self.ancestors.push_back(BinaryAttributedAncestor {
            content_hash: before_hash.to_string(),
            source: source.to_string(),
        });
        while self.ancestors.len() > BINARY_WRITE_ATTRIBUTION_CAPACITY {
            self.ancestors.pop_front();
        }
        self.tip = Some(after_hash.to_string());
    }

    /// The newest recorded post-image, if any.
    pub fn tip(&self) -> Option<&str> {
        self.tip.as_deref()
    }

    /// The generations from which only recorded binary-authored writes lead to
    /// `canonical_hash`, newest first. Empty unless the newest recorded write
    /// produced exactly `canonical_hash`.
    pub fn ancestors_of(&self, canonical_hash: &str) -> Vec<BinaryAttributedAncestor> {
        let ancestors = if self.tip.as_deref() == Some(canonical_hash) {
            Some(&self.ancestors)
        } else {
            self.retained_runs
                .iter()
                .rev()
                .find(|run| run.tip == canonical_hash)
                .map(|run| &run.ancestors)
        };
        ancestors
            .into_iter()
            .flatten()
            .rev()
            .filter(|ancestor| ancestor.content_hash != canonical_hash)
            .cloned()
            .collect()
    }
}

/// Controller-owned in-memory projection retained independently of a relay
/// member generation. It is deliberately not serialized to the CRDT recovery
/// sidecar: a relay recycle reattaches to this live value, while a cold process
/// starts from the normal controller document input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetainedCanonicalProjection {
    pub state: Vec<u8>,
    /// Exact visible text captured beside `state` at the same hub frontier.
    /// This is an in-memory controller handoff value, not a second authority.
    pub current_text: String,
    pub lineage: String,
    /// [`RelayHub::history_lineage`] at the same frontier
    /// (`#deliverylineagestamp`).
    pub history_lineage: String,
    pub last_committed_text: Option<String>,
    pub last_committed_state_vector: Option<Vec<u8>>,
    pub compact_epoch_requested: bool,
    /// The retained epoch request was raised by the automatic history budget.
    pub automatic_history_compaction_requested: bool,
    /// A replacement controller temporarily starts with an empty canonical so
    /// a retained editor can publish its complete missing delta. Until that
    /// round trip lands, the empty hub is transport state, not document
    /// authority, and must not satisfy a commit/read barrier.
    pub retained_replica_reseed_pending: bool,
    /// `#componentownclose` live fence: a live editor update removed a
    /// component marker and broke the pairing. A replacement controller that
    /// reattaches to this projection keeps refusing adoption until the
    /// operator repairs the markers.
    pub component_structure_fenced: bool,
    /// `#attachauthorattribution`: the binary-authored write run survives a
    /// relay recycle with the canonical it describes.
    pub binary_write_attribution: BinaryWriteAttribution,
}

/// Star-topology relay hub: one canonical replica + N registered editor replicas.
pub struct RelayHub {
    /// The CP-owned canonical replica (the hub / git-checkpoint authority).
    canonical: ReplicaState,
    canonical_id: u64,
    /// Opaque identity of the current additive CRDT history. Rotated whenever
    /// the canonical is replaced from text/full-state rather than advanced by
    /// an update from that history.
    lineage: String,
    /// Opaque identity of the CRDT *history* (op-id namespace) the canonical
    /// extends (`#deliverylineagestamp`). Unlike [`Self::lineage`], which also
    /// rotates to fence a superseded editor generation's durable frames while
    /// the history is unchanged, this rotates only when the canonical is
    /// rebuilt from text (a fresh epoch that mints `(canonical, 1..n)` again).
    /// Every delivery and registration carries it, so an editor replica can
    /// refuse a delivery from a history other than the one it bootstrapped.
    history_lineage: String,
    /// Rolling-upgrade compatibility for plugins that predate lineage-tagged
    /// document-op frames. Once a replacement rotates lineage, untagged frames
    /// are ambiguous and must be quarantined.
    legacy_document_ops_allowed: bool,
    members: HashMap<u64, Member>,
    awareness: AwarenessChannel,
    /// The document text this hub last committed to disk (`#staleinmem`). `None`
    /// until the first commit is recorded via [`Self::record_committed_baseline`].
    /// Used by [`Self::reconcile_canonical_against_baseline`] to detect an
    /// out-of-band disk correction (a `git checkout HEAD` / `reset` recovery the
    /// hub did not author) so the stale canonical can be rebuilt from the
    /// correction instead of re-committing the discarded content forever.
    last_committed_text: Option<String>,
    /// O(1)-sized CRDT frontier paired with [`Self::last_committed_text`] when
    /// that text exactly matched the canonical at the commit boundary. Hub
    /// eviction compares this token instead of materializing the entire CRDT
    /// while the global relay registry is locked.
    last_committed_state_vector: Option<Vec<u8>>,
    /// Live editors that need a **replace-capable re-bootstrap** (D2): after an
    /// out-of-band deletion rebuilds the canonical, an additive CRDT delta cannot
    /// express the removal, so each live editor must replace its buffer with the
    /// corrected canonical text. Populated by [`Self::apply_disk_change`] on a
    /// `RebuiltFromDisk`; drained by the caller which delivers the replace and
    /// calls [`Self::clear_rebootstrap`].
    pending_rebootstrap: HashSet<u64>,
    /// Members registered before the canonical history was last rebuilt from
    /// text (`#replicapositiondrift`). Their editor-side replica still holds the
    /// retired history, while every later delta is encoded in the fresh one and
    /// reuses the same op ids (the fresh epoch mints `(canonical, 1..n)` again),
    /// so a delta handed to them lands by id on unrelated characters. Only a
    /// new registration leaves this set: a replace delivery or a matching
    /// visible projection proves the buffer *text*, never the replica history.
    lineage_retired_members: HashSet<u64>,
    /// Compact Exchange or the automatic history budget requested a fresh
    /// lineage, but a newer canonical delivery still lacks the all-live
    /// visible-state proof. The final matching projection settles this retained
    /// effect and then queues rebootstrap.
    compact_epoch_requested: bool,
    /// Distinguishes the automatic request at its eventual settlement edge.
    automatic_history_compaction_requested: bool,
    /// Members carrying retained state into a restarted relay, whether
    /// registration or update arrives first. Their retained CRDT lineage cannot
    /// be union-merged with a canonical freshly seeded from disk: both lineages
    /// may encode the complete visible document, which would concatenate it.
    /// Updates remain fenced until the controller's retained canonical target
    /// has been projected to the member. This is a reactive source-map
    /// projection joined to the hub graph, not state inferred from RPC arrival
    /// order or recovered from an editor whole-buffer request.
    canonical_projection_required: ThreadSafeSourceMap<u64, bool>,
    /// `#editorauth3`: members whose incremental updates stay quarantined until
    /// the canonical projection is visibly received. A narrower fact than
    /// [`Self::canonical_projection_required`]: a bootstrap *receipt* obligation
    /// alone never quarantines, because a member that adopted this hub's
    /// bootstrap edits inside this hub's lineage and its operator typing must
    /// merge forward. Only an unproven lineage (a first-contact incremental
    /// frame, a retained frontier against an unestablished relay) or an
    /// explicit structural/graph rejection fences updates. Quarantining
    /// in-lineage typing dropped ~468 acked characters on api.md 2026-09-29.
    replica_updates_fenced: ThreadSafeSourceMap<u64, bool>,
    /// Optional live per-node document projection. It shares this hub's
    /// [`ThreadSafeContext`] and is updated at every canonical mutation boundary.
    /// Default-off; see [`CELL_DOC_TREE_CUTOVER_ENV`].
    live_document_projection: Option<Mutex<LiveDocumentProjection>>,
    /// The thread-safe reactive graph that owns member liveness (#live-editor-reactive).
    /// `RelayHub` lives in a `static Mutex<HashMap<String, RelayHub>>`, so every
    /// reactive handle stored here must be `Send`; [`ThreadSafeContext`] and the
    /// `Arc`-based [`ThreadSafeSourceMap`]/[`Source`]/[`Computed`] all qualify.
    ctx: ThreadSafeContext,
    /// False until the controller canonical has been projected into the current
    /// relay generation. This reactive fact prevents command arrival order from
    /// selecting an editor buffer as authority.
    controller_projection_established: Source<bool>,
    /// True only during the two-RPC retained-editor handoff: registration has
    /// installed an empty relay frontier, but the editor has not yet published
    /// the retained state that makes that frontier authoritative.
    retained_replica_reseed_pending: Source<bool>,
    /// `#componentownclose` live fence: set when a live editor update removed
    /// a component marker and left the canonical with a component parse
    /// failure. The CRDT canonical keeps absorbing the editor's ops (so the
    /// operator's buffer is never reverted), but while the canonical still
    /// fails to parse it is not current text and does not pass the commit
    /// barrier, so nothing persists, snapshots, or commits it. The last valid
    /// revision stays the committed/persisted one. Cleared by the first op
    /// that leaves the canonical parseable again.
    component_structure_fenced: bool,
    /// `#attachauthorattribution`: the unbroken run of binary-authored writes
    /// that produced the current canonical.
    binary_write_attribution: BinaryWriteAttribution,
    /// Per-member liveness as a keyed reactive family (keyed by `client_id`). This is
    /// the **single** source of truth for whether a member is connected — the former
    /// `Member.live` field is gone. The present set only grows (deferral, not
    /// de-allocation): a deregistered `client_id`'s cell stays present-but-false, so it
    /// is bounded per session and never counted as live.
    liveness: ThreadSafeSourceMap<u64, bool>,
    /// Bumped on [`Self::register`] so the derived count picks up a newly-present key
    /// (a brand-new cell is not yet a dependency of `live_editor_count`; the epoch is,
    /// so the register forces a recompute that then observes the new cell).
    membership_epoch: Source<u64>,
    /// Reactive derived count of currently-live members: recomputes as
    /// `count(present_keys whose cell is true)` whenever the epoch or any observed
    /// liveness cell changes. [`Self::live_count`] is a reactive read of this slot.
    live_editor_count: Computed<usize>,
    /// `#lazily-hot-path` Theme A — monotonic version of every input to the
    /// delivery-convergence fold: the member set, each member's `pending` queue, and
    /// liveness. Bumped by [`Self::bump_delivery_epoch`] at each of those writes.
    ///
    /// This exists so a consumer can ask *"has convergence changed since I looked?"*
    /// instead of re-running an expensive re-read on a timer — the
    /// [`EditorReplicaLivenessWitness`] idiom, where suppression tracks the fact
    /// rather than a clock. The fold itself ([`Self::delivery_converged`]) stays
    /// authoritative; the epoch only says when re-folding could produce a new answer.
    delivery_epoch: Source<u64>,
    /// Race-free blocking subscription for changes to [`Self::delivery_epoch`].
    ///
    /// Lazily's thread-safe queue supplies the reactive notification cell. The
    /// one-element queue always retains the newest published epoch, while the
    /// condition variable parks non-reactive RPC threads without polling the
    /// graph. Publication and the pre-wait observation share one gate, so a
    /// transition cannot land between "unchanged" and sleeping.
    delivery_subscription: DeliveryConvergenceSubscription,
}

/// The reactive core shared by every [`RelayHub`] constructor. A named struct rather
/// than a tuple so adding an input to the graph stays readable at the call site.
struct LivenessCore {
    ctx: ThreadSafeContext,
    liveness: ThreadSafeSourceMap<u64, bool>,
    canonical_projection_required: ThreadSafeSourceMap<u64, bool>,
    replica_updates_fenced: ThreadSafeSourceMap<u64, bool>,
    controller_projection_established: Source<bool>,
    retained_replica_reseed_pending: Source<bool>,
    membership_epoch: Source<u64>,
    live_editor_count: Computed<usize>,
    delivery_epoch: Source<u64>,
    delivery_subscription: DeliveryConvergenceSubscription,
}

/// `#lazily-hot-path` Theme A — a point-in-time reading of delivery convergence
/// together with the version of the inputs that produced it.
///
/// Two witnesses with the same `version` were computed from identical inputs, so a
/// consumer holding an unchanged version can skip its retry work outright. A changed
/// version means only that an input moved — `converged` still carries the answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeliveryConvergenceWitness {
    pub version: u64,
    pub converged: bool,
}

/// A cloneable, race-free subscription to delivery-convergence input changes.
///
/// `ThreadSafeQueueCell` is intentionally bounded to one element: subscribers
/// need the newest invalidation version, not a replay of every intermediate
/// member/queue write. The queue is the reactive notification source; the
/// condition variable is only the blocking adapter for controller RPC threads.
#[derive(Clone)]
pub struct DeliveryConvergenceSubscription {
    ctx: ThreadSafeContext,
    notifications: ThreadSafeQueueCell<u64>,
    wait_gate: Arc<(Mutex<()>, Condvar)>,
}

impl DeliveryConvergenceSubscription {
    fn new(ctx: &ThreadSafeContext) -> Self {
        Self {
            ctx: ctx.clone(),
            notifications: ThreadSafeQueueCell::with_capacity(ctx, 1),
            wait_gate: Arc::new((Mutex::new(()), Condvar::new())),
        }
    }

    fn publish(&self, version: u64) {
        let (gate, changed) = &*self.wait_gate;
        let _guard = gate.lock();

        // Keep one coalesced latest-version notification. All queue operations
        // run under the same gate as wait registration, while lazily itself
        // releases queue storage before invalidating the ThreadSafeContext.
        if self.notifications.try_push(&self.ctx, version).is_err() {
            let _ = self.notifications.try_pop(&self.ctx);
            self.notifications
                .try_push(&self.ctx, version)
                .expect("coalesced convergence queue must accept its replacement");
        }
        changed.notify_all();
    }

    /// Block until the published convergence version differs from `after`, or
    /// until `timeout` elapses. Returns `true` for a changed version.
    pub fn wait_for_change(&self, after: u64, timeout: Duration) -> bool {
        let deadline = Instant::now().checked_add(timeout);
        let (gate, changed) = &*self.wait_gate;
        let mut guard = gate.lock();

        loop {
            if self
                .notifications
                .head(&self.ctx)
                .is_some_and(|version| version != after)
            {
                return true;
            }
            let Some(deadline) = deadline else {
                changed.wait(&mut guard);
                continue;
            };
            if changed.wait_until(&mut guard, deadline).timed_out() {
                return self
                    .notifications
                    .head(&self.ctx)
                    .is_some_and(|version| version != after);
            }
        }
    }
}

/// `#queuelineclobber`: non-blank lines the member just inserted that `isolated`
/// would not carry through.
///
/// A line present in the member's post-edit buffer more often than in their own
/// pre-edit buffer is text they just typed. No other replica has observed it yet,
/// so no concurrent side can legitimately have deleted it — if the reconciled text
/// does not contain it, the reconcile is losing operator-authored bytes.
///
/// Counts are multisets so a duplicated insertion is not masked by one surviving
/// copy, and non-blank lines are compared trimmed so pure re-indentation inside
/// the repair is not reported as loss. Blank lines are counted under their own
/// key: a blank line the member typed is still operator-authored text, and
/// skipping it was a hole in the net (`#reconcilesyntheticbase`). Lines the
/// canonical already held independently only make the check more permissive,
/// which keeps it conservative against false alarms.
///
/// The surviving-count comparison is against the member's POST-edit count, not
/// against the inserted delta. A member that duplicates a line the document
/// already held inserts one copy while one copy survives, so comparing against
/// the delta alone read `1 < 1` and reported no loss even though the duplicate
/// was dropped (`#reconcilesyntheticbase`).
fn member_insertions_lost_by(
    intent_before: &str,
    intent_after: &str,
    isolated: &str,
) -> Vec<String> {
    fn line_counts(text: &str) -> BTreeMap<&str, usize> {
        let mut counts = BTreeMap::new();
        for line in text.lines() {
            *counts.entry(line.trim()).or_default() += 1;
        }
        counts
    }
    let before = line_counts(intent_before);
    let after = line_counts(intent_after);
    let result = line_counts(isolated);
    let mut lost = Vec::new();
    for (line, after_count) in after {
        let inserted = after_count.saturating_sub(before.get(line).copied().unwrap_or(0));
        if inserted > 0 && result.get(line).copied().unwrap_or(0) < after_count {
            lost.push(line.to_string());
        }
    }
    lost
}

/// One comparable region of a session document: either a component occurrence's
/// body, or the framing text between two bodies (the markers themselves plus any
/// prose that sits outside every component).
///
/// Regions are the unit the component firewall reasons over. A component carrying
/// an explicit `id=` is keyed by `component:<name>:id=<id>`; otherwise its body is
/// keyed by `component:<name>:<occurrence>`. The explicit id keeps independently
/// addressable runnable queues stable when a concurrent projection reorders them.
/// Each framing run is keyed by the component it follows (`frame:head` for the
/// leading run) so it follows the same stable identity.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DocumentRegion {
    key: String,
    /// Byte offset of the region's first character in the source document.
    start: usize,
    /// Byte offset past the region's last character in the source document.
    end: usize,
}

/// Split `doc` into stably keyed regions, or `None` when it does not parse as a
/// component document.
///
/// Only top-level occurrences contribute a body region: a nested component's body
/// is already inside its parent's body, so projecting both would count one change
/// twice.
fn document_regions(doc: &str) -> Option<Vec<DocumentRegion>> {
    let components = element::parse(doc).ok()?;
    let mut top: Vec<&Component> = components
        .iter()
        .filter(|c| {
            !components.iter().any(|other| {
                !std::ptr::eq(other, *c)
                    && other.open_start <= c.open_start
                    && c.close_end <= other.close_end
            })
        })
        .collect();
    top.sort_by_key(|c| c.open_start);

    let mut occurrences: HashMap<&str, usize> = HashMap::new();
    let mut keyed_occurrences: HashMap<String, usize> = HashMap::new();
    let mut out: Vec<DocumentRegion> = Vec::with_capacity(top.len() * 2 + 1);
    let mut cursor = 0usize;
    let mut previous = "head".to_string();
    for comp in top {
        let explicit_id = comp
            .attrs
            .get("id")
            .map(String::as_str)
            .filter(|id| !id.is_empty() && *id != "true");
        let key = if let Some(id) = explicit_id {
            let base = format!("component:{}:id={id}", comp.name);
            let occurrence = keyed_occurrences.entry(base.clone()).or_insert(0);
            let key = if *occurrence == 0 {
                base
            } else {
                format!("{base}:occurrence={occurrence}")
            };
            *occurrence += 1;
            key
        } else {
            let occurrence = occurrences.entry(comp.name.as_str()).or_insert(0);
            let key = format!("component:{}:{}", comp.name, *occurrence);
            *occurrence += 1;
            key
        };
        out.push(DocumentRegion {
            key: format!("frame:{previous}"),
            start: cursor,
            end: comp.open_end,
        });
        out.push(DocumentRegion {
            key: key.clone(),
            start: comp.open_end,
            end: comp.close_start,
        });
        cursor = comp.close_start;
        previous = key;
    }
    out.push(DocumentRegion {
        key: format!("frame:{previous}"),
        start: cursor,
        end: doc.len(),
    });
    Some(out)
}

/// The keyed region contents of `doc`, or `None` when it does not parse.
fn region_texts(doc: &str) -> Option<BTreeMap<String, &str>> {
    Some(
        document_regions(doc)?
            .into_iter()
            .map(|region| (region.key, &doc[region.start..region.end]))
            .collect(),
    )
}

/// Regions of the raw peer union that hold **positive evidence** of
/// cross-component damage: they changed, and the member that produced the update
/// never touched them in its own buffer.
///
/// `#reconcilesyntheticbase`. The previous trigger was a disagreement between the
/// union and a component-scoped three-way merge taken over a SYNTHETIC
/// `CrdtDoc::from_text` base — an arbiter reasoning over fabricated op identities,
/// which the code could not trust to decide anything, least of all to authorize a
/// repair that rebootstrapped every replica. Merge disagreement is not damage: the
/// component-scoped merge and a native union routinely order the same
/// non-conflicting result differently.
///
/// This asks the question the firewall actually exists to answer. `union_after` is
/// `canonical_before` plus exactly one delta — the ops pulled from this member's
/// mirror — so a region that changed while the member's own before/after buffers
/// agree on it can only have changed because the member's characters materialized
/// there. That is the cross-component materialization, observed rather than
/// inferred. A region the member DID edit is native single-component convergence
/// and is never reported.
///
/// A region key missing from either the canonical or the member's own projection
/// is not comparable (the member is editing a projection with different framing),
/// and is deliberately not reported: an unprovable suspicion must not authorize a
/// repair that can cost operator bytes. Structural breakage that reaches the
/// canonical is still caught downstream by the `agent-doc-crdt-relay-io` parse
/// guard, which restores the pre-update canonical.
fn cross_component_union_damage(
    canonical_before: &str,
    union_after: &str,
    intent_before: &str,
    intent_after: &str,
) -> Vec<String> {
    let (Some(before), Some(after), Some(intent_pre), Some(intent_post)) = (
        region_texts(canonical_before),
        region_texts(union_after),
        region_texts(intent_before),
        region_texts(intent_after),
    ) else {
        return Vec::new();
    };
    let mut damaged = Vec::new();
    for (key, after_text) in &after {
        let Some(before_text) = before.get(key) else {
            continue;
        };
        if after_text == before_text {
            continue;
        }
        let (Some(member_pre), Some(member_post)) = (intent_pre.get(key), intent_post.get(key))
        else {
            continue;
        };
        if member_pre != member_post {
            continue;
        }
        damaged.push(key.clone());
    }
    damaged
}

/// Byte-span replacements that restore the named damaged regions of `union_after`
/// to the content the canonical held before the update, ordered by DESCENDING
/// start offset so each edit addresses pre-edit text.
///
/// This is the narrow half of `#reconcilesyntheticbase`. The repair it replaces —
/// `rebuild_component_isolated_epoch` — rebuilt the canonical and every member
/// replica from a merge result, which is the only mechanism in the system that can
/// reset an operator's buffer wholesale; a single misjudged trigger cost every
/// replica its unacknowledged typing. Restoring only the regions that carry
/// evidence of damage is structurally incapable of touching the region the member
/// was actually editing, so the worst case of a wrong call is a reverted marker
/// run rather than a lost document.
fn component_scoped_region_restore(
    union_after: &str,
    canonical_before: &str,
    damaged: &[String],
) -> Option<Vec<(usize, usize, String)>> {
    let regions = document_regions(union_after)?;
    let before = region_texts(canonical_before)?;
    let mut edits = Vec::new();
    for region in regions.iter().rev() {
        if !damaged.iter().any(|key| key == &region.key) {
            continue;
        }
        edits.push((
            region.start,
            region.end,
            (*before.get(&region.key)?).to_string(),
        ));
    }
    Some(edits)
}

/// Apply [`component_scoped_region_restore`] edits to a document string.
fn apply_region_restore(union_after: &str, edits: &[(usize, usize, String)]) -> String {
    let mut out = union_after.to_string();
    for (start, end, text) in edits {
        out.replace_range(*start..*end, text);
    }
    out
}

/// Restore member-authored lines that a component-isolation repair would
/// otherwise remove (`#isolationrelocate`).
///
/// The source component is identified from the member's own before/after
/// projection, where its intent is unambiguous. If that component still exists
/// in the repaired canonical, the insertion is placed at the corresponding line
/// boundary. If a concurrent CP write deleted it, the closest surviving
/// component in document order receives the insertion; ties prefer the preceding
/// component so prose is not accidentally promoted into a following queue.
fn relocate_lost_member_insertions(
    intent_before: &str,
    intent_after: &str,
    repaired: &str,
) -> Option<String> {
    #[derive(Debug)]
    struct Insertion {
        source_key: String,
        source_component_index: usize,
        old_line_index: usize,
        text: String,
    }

    fn line_counts(text: &str) -> BTreeMap<String, usize> {
        let mut counts = BTreeMap::new();
        for line in text.lines() {
            *counts.entry(line.trim().to_string()).or_default() += 1;
        }
        counts
    }

    fn component_regions(doc: &str) -> Option<Vec<DocumentRegion>> {
        Some(
            document_regions(doc)?
                .into_iter()
                .filter(|region| region.key.starts_with("component:"))
                .collect(),
        )
    }

    fn line_boundary(body: &str, old_body: &str, old_line_index: usize) -> usize {
        let body_lines = split_lines_inclusive(body);
        let old_lines = split_lines_inclusive(old_body);
        let starts = |lines: &[&str]| {
            let mut offsets = Vec::with_capacity(lines.len() + 1);
            let mut offset = 0;
            offsets.push(offset);
            for line in lines {
                offset += line.len();
                offsets.push(offset);
            }
            offsets
        };
        let body_starts = starts(&body_lines);

        if let Some(next) = old_lines.get(old_line_index)
            && let Some(index) = body_lines.iter().position(|line| line == next)
        {
            return body_starts[index];
        }
        if old_line_index > 0
            && let Some(previous) = old_lines.get(old_line_index - 1)
            && let Some(index) = body_lines.iter().rposition(|line| line == previous)
        {
            return body_starts[index + 1];
        }
        body_starts[old_line_index.min(body_lines.len())]
    }

    let before_regions = component_regions(intent_before)?;
    let after_regions = component_regions(intent_after)?;
    let repaired_regions = component_regions(repaired)?;
    let before_by_key: BTreeMap<&str, &DocumentRegion> = before_regions
        .iter()
        .map(|region| (region.key.as_str(), region))
        .collect();
    let repaired_by_key: BTreeMap<&str, &DocumentRegion> = repaired_regions
        .iter()
        .map(|region| (region.key.as_str(), region))
        .collect();

    let before_counts = line_counts(intent_before);
    let after_counts = line_counts(intent_after);
    let repaired_counts = line_counts(repaired);
    let mut deficits: BTreeMap<String, usize> = after_counts
        .into_iter()
        .filter_map(|(line, after_count)| {
            let inserted =
                after_count.saturating_sub(before_counts.get(&line).copied().unwrap_or(0));
            let missing =
                after_count.saturating_sub(repaired_counts.get(&line).copied().unwrap_or(0));
            let relocate = inserted.min(missing);
            (relocate > 0).then_some((line, relocate))
        })
        .collect();
    if deficits.is_empty() {
        return Some(repaired.to_string());
    }

    let mut insertions = Vec::new();
    for (source_component_index, after_region) in after_regions.iter().enumerate() {
        let after_body = &intent_after[after_region.start..after_region.end];
        let before_body = before_by_key
            .get(after_region.key.as_str())
            .map(|region| &intent_before[region.start..region.end])
            .unwrap_or("");
        let before_lines = split_lines_inclusive(before_body);
        let after_lines = split_lines_inclusive(after_body);
        for op in capture_diff_slices(Algorithm::Myers, &before_lines, &after_lines) {
            if op.tag() != DiffTag::Insert {
                continue;
            }
            for line in &after_lines[op.new_range()] {
                let key = line.trim().to_string();
                let Some(remaining) = deficits.get_mut(&key) else {
                    continue;
                };
                if *remaining == 0 {
                    continue;
                }
                *remaining -= 1;
                insertions.push(Insertion {
                    source_key: after_region.key.clone(),
                    source_component_index,
                    old_line_index: op.old_range().start,
                    text: (*line).to_string(),
                });
            }
        }
    }
    if deficits.values().any(|remaining| *remaining > 0) {
        return None;
    }

    let after_positions: BTreeMap<&str, usize> = after_regions
        .iter()
        .enumerate()
        .map(|(index, region)| (region.key.as_str(), index))
        .collect();
    let mut at_offset: BTreeMap<usize, String> = BTreeMap::new();
    for insertion in insertions {
        let (target, offset) =
            if let Some(target) = repaired_by_key.get(insertion.source_key.as_str()) {
                let body = &repaired[target.start..target.end];
                let old_body = before_by_key
                    .get(insertion.source_key.as_str())
                    .map(|region| &intent_before[region.start..region.end])
                    .unwrap_or("");
                (
                    *target,
                    target.start + line_boundary(body, old_body, insertion.old_line_index),
                )
            } else {
                let target = repaired_regions.iter().min_by_key(|candidate| {
                    let candidate_index = after_positions
                        .get(candidate.key.as_str())
                        .copied()
                        .unwrap_or(usize::MAX / 2);
                    (
                        candidate_index.abs_diff(insertion.source_component_index),
                        candidate_index > insertion.source_component_index,
                    )
                })?;
                let target_index = after_positions
                    .get(target.key.as_str())
                    .copied()
                    .unwrap_or(insertion.source_component_index);
                let offset = if target_index <= insertion.source_component_index {
                    target.end
                } else {
                    target.start
                };
                (target, offset)
            };
        debug_assert!(target.start <= offset && offset <= target.end);
        at_offset
            .entry(offset)
            .or_default()
            .push_str(&insertion.text);
    }

    let mut relocated = repaired.to_string();
    for (offset, text) in at_offset.into_iter().rev() {
        relocated.insert_str(offset, &text);
    }
    Some(relocated)
}

impl RelayHub {
    fn mint_lineage() -> String {
        uuid::Uuid::new_v4().to_string()
    }

    fn rotate_lineage(&mut self) {
        self.lineage = Self::mint_lineage();
        self.legacy_document_ops_allowed = false;
    }

    /// The canonical was just rebuilt from text: start a new history
    /// (`#deliverylineagestamp`, `#replicapositiondrift`). Rotates both the
    /// durable-frame lineage and the history lineage stamped on deliveries, and
    /// retires every current member, whose editor replica still holds the old
    /// history.
    fn begin_rebuilt_history(&mut self) {
        self.rotate_lineage();
        self.history_lineage = self.lineage.clone();
        self.retire_member_lineages();
    }

    /// Fence durable frames produced by a superseded incarnation of one logical
    /// editor replica without changing the canonical text/state.
    ///
    /// Editor integrations reconnect by opening a fresh native replica before
    /// retiring the old one.  The fresh replica receives the current lineage;
    /// rotating it at the replacement boundary makes every late durable frame
    /// from the prior incarnation terminally stale instead of union-merging it
    /// into the replacement canonical.
    pub fn fence_replica_generation(&mut self) {
        self.rotate_lineage();
    }

    /// Build the thread-safe reactive liveness core shared by every constructor:
    /// a `ThreadSafeContext`, an on-demand `client_id -> live` cell family, a membership
    /// epoch cell, and the derived live-member count slot.
    ///
    /// **Lifetime (`#lazilyscopeadopt`).** This core deliberately does *not* use
    /// lazily's `ctx.scope() -> TeardownScope`. The context is private to one
    /// `RelayHub` and is dropped with it, so hub disposal already tears the whole
    /// graph down; a scope would only re-express that ownership. And within one
    /// hub the graph is bounded: `mint_client_id` derives a client id
    /// deterministically from a **stable** editor identity, so connection churn
    /// re-materializes the same cells rather than minting new ones. Both bounds
    /// are asserted against lazily's edge introspection in
    /// `reconnect_churn_on_stable_identity_does_not_grow_the_liveness_edge_set`
    /// and `liveness_edge_set_is_bounded_by_distinct_identities_not_churn`. The
    /// remaining process-lifetime growth is one hub per document in
    /// `agent-doc-crdt-relay-io`'s `hub_registry`, which is a registry-eviction
    /// question, not a reactive-scope one.
    fn build_liveness_core() -> LivenessCore {
        // #stategraphjoin-allow: owned by the `RelayHub` and dropped with it, so hub
        // disposal already tears the whole graph down and a scope would only re-express
        // that ownership. Growth is bounded: `mint_client_id` derives client ids from a
        // STABLE editor identity, so connection churn re-materializes the same cells.
        // Both bounds are asserted against lazily's edge introspection in this module.
        let ctx = ThreadSafeContext::new();
        let membership_epoch = ctx.source(0u64);
        let delivery_epoch = ctx.source(0u64);
        let controller_projection_established = ctx.source(false);
        let retained_replica_reseed_pending = ctx.source(false);
        // Cells materialize on `register`; the factory value (`true` = live-on-register)
        // only applies before the explicit `set` in `set_live`.
        let liveness: ThreadSafeSourceMap<u64, bool> = ThreadSafeSourceMap::new(&ctx);
        let canonical_projection_required: ThreadSafeSourceMap<u64, bool> =
            ThreadSafeSourceMap::new(&ctx);
        let replica_updates_fenced: ThreadSafeSourceMap<u64, bool> = ThreadSafeSourceMap::new(&ctx);
        let delivery_subscription = DeliveryConvergenceSubscription::new(&ctx);
        let live_editor_count = {
            let liveness = liveness.clone();
            ctx.computed(move |ctx| {
                // Depend on the membership epoch so a newly-registered (not-yet-observed)
                // key forces a recompute that then picks it up in `present_keys`.
                let _ = ctx.get(&membership_epoch);
                liveness
                    .present_keys()
                    .into_iter()
                    .filter(|id| liveness.observe(ctx, id).unwrap_or(false))
                    .count()
            })
        };
        LivenessCore {
            ctx,
            liveness,
            canonical_projection_required,
            replica_updates_fenced,
            controller_projection_established,
            retained_replica_reseed_pending,
            membership_epoch,
            live_editor_count,
            delivery_epoch,
            delivery_subscription,
        }
    }

    /// Materialize (if needed) and set member `client_id`'s liveness cell. Never holds
    /// the family lock across the `ctx` write (the family releases its lock before
    /// touching `ctx`), so there is no lock-order cycle with the registry mutex.
    fn set_live(&self, client_id: u64, live: bool) {
        self.liveness.set(&self.ctx, client_id, live);
        // Liveness selects which members the convergence fold considers, so a
        // transition changes the answer even with no queue mutation.
        self.bump_delivery_epoch();
    }

    /// Advance the delivery-convergence input version (see [`Self::delivery_epoch`]).
    ///
    /// Called at every write that can change [`Self::delivery_converged`]: a member
    /// registering or leaving, a liveness transition, and each mutation of a member's
    /// `pending` queue. Missing a call here does not corrupt the fold — it only makes
    /// a consumer suppress a re-check it should have made — so the bumps are placed at
    /// the mutation sites themselves rather than inferred by a caller.
    fn bump_delivery_epoch(&self) {
        let epoch = self.ctx.get(&self.delivery_epoch);
        let next = epoch.wrapping_add(1);
        self.ctx.set(&self.delivery_epoch, next);
        self.delivery_subscription.publish(next);
    }

    /// Bump the membership epoch so `live_editor_count` recomputes and counts a
    /// newly-present key. Called on [`Self::register`] only (value-only transitions
    /// already dirty the derived count through the cell dependency).
    fn bump_membership_epoch(&self) {
        let epoch = self.ctx.get(&self.membership_epoch);
        self.ctx.set(&self.membership_epoch, epoch.wrapping_add(1));
        // The member set is an input to the convergence fold too.
        self.bump_delivery_epoch();
    }

    /// Reactive read of member `client_id`'s liveness (the single source of truth that
    /// replaced `Member.live`). Delta-routing / barrier sites read this instead of a
    /// per-member `live` field.
    fn is_live(&self, client_id: u64) -> bool {
        self.liveness
            .observe(&self.ctx, &client_id)
            .unwrap_or(false)
    }

    fn sync_live_document_projection(&self, old_document: &str, new_document: &str) {
        if let Some(projection) = &self.live_document_projection {
            projection
                .lock()
                .update_to(&self.ctx, old_document, new_document);
        }
    }

    fn reset_live_document_projection(&mut self, document: &str) {
        if let Some(projection) = &self.live_document_projection {
            *projection.lock() = LiveDocumentProjection::new(&self.ctx, document);
        }
    }

    /// Whether this hub owns the opt-in live per-node projection.
    pub fn live_document_projection_enabled(&self) -> bool {
        self.live_document_projection.is_some()
    }

    /// Memoized unresolved-prompt count for the whole live canonical document.
    ///
    /// `None` means the default-off cutover gate was not enabled for this hub.
    pub fn unresolved_prompt_count(&self) -> Option<usize> {
        self.unresolved_prompt_counts().map(|(total, _)| total)
    }

    /// Memoized unresolved-prompt count for one component occurrence.
    pub fn unresolved_prompt_count_for_component(
        &self,
        component: &str,
        occurrence: usize,
    ) -> Option<usize> {
        let node_id = format!("{component}:{occurrence}");
        self.live_document_projection
            .as_ref()
            .and_then(|projection| {
                projection
                    .lock()
                    .unresolved_prompts
                    .node_value(&self.ctx, &node_id)
            })
    }

    /// Read the whole-document and first queue-occurrence counts under one
    /// projection lock. A missing queue occurrence contributes zero.
    pub fn unresolved_prompt_counts(&self) -> Option<(usize, usize)> {
        self.live_document_projection.as_ref().map(|projection| {
            let projection = projection.lock();
            let total = projection.unresolved_prompts.value(&self.ctx);
            let queue = projection
                .unresolved_prompts
                .node_value(&self.ctx, &"queue:0".to_string())
                .unwrap_or(0);
            (total, queue)
        })
    }

    /// Create a hub whose canonical replica uses `canonical_id` as its CRDT peer
    /// peer id. `canonical_id` is reserved — no member may register with it.
    pub fn new(canonical_id: u64) -> Self {
        let LivenessCore {
            ctx,
            liveness,
            canonical_projection_required,
            replica_updates_fenced,
            controller_projection_established,
            retained_replica_reseed_pending,
            membership_epoch,
            live_editor_count,
            delivery_epoch,
            delivery_subscription,
        } = Self::build_liveness_core();
        let live_document_projection = cell_doc_tree_cutover_enabled()
            .then(|| Mutex::new(LiveDocumentProjection::new(&ctx, "")));
        // A new hub starts one history; both identities begin equal and only
        // diverge when a generation fence rotates `lineage` alone.
        let lineage = Self::mint_lineage();
        Self {
            canonical: ReplicaState::new(canonical_id),
            canonical_id,
            history_lineage: lineage.clone(),
            lineage,
            legacy_document_ops_allowed: true,
            members: HashMap::new(),
            awareness: AwarenessChannel::new(),
            last_committed_text: None,
            last_committed_state_vector: None,
            pending_rebootstrap: HashSet::new(),
            lineage_retired_members: HashSet::new(),
            compact_epoch_requested: false,
            automatic_history_compaction_requested: false,
            canonical_projection_required,
            replica_updates_fenced,
            live_document_projection,
            ctx,
            controller_projection_established,
            retained_replica_reseed_pending,
            component_structure_fenced: false,
            binary_write_attribution: BinaryWriteAttribution::default(),
            liveness,
            membership_epoch,
            live_editor_count,
            delivery_epoch,
            delivery_subscription,
        }
    }

    /// Create a hub whose canonical replica is already seeded from the current
    /// editor-visible document text. File-backed live sessions use this on first
    /// allocation so the first editor delta is never applied to an empty replica.
    pub fn from_text(canonical_id: u64, text: &str) -> Self {
        let mut hub = Self::new(canonical_id);
        hub.canonical = ReplicaState::from_text(canonical_id, text);
        hub.reset_live_document_projection(text);
        hub.last_committed_text = Some(text.to_string());
        hub.last_committed_state_vector = Some(hub.canonical.state_vector());
        hub
    }

    /// Seed `canonical_text` while leaving `disk_text` as the uncommitted baseline.
    ///
    /// [`Self::from_text`] records its seed as already committed. Using it for a
    /// cut that is not on disk lets the next cold start treat that cut as the
    /// baseline and replace it with disk (`#unsavedcanonicalcarry`). The committed
    /// frontier stays empty, so the hub is not evictable until a real save records
    /// one. Callers pass this only when the two texts differ.
    pub fn from_unsaved_text(canonical_id: u64, canonical_text: &str, disk_text: &str) -> Self {
        let mut hub = Self::from_text(canonical_id, canonical_text);
        hub.last_committed_text = Some(disk_text.to_string());
        hub.last_committed_state_vector = None;
        hub
    }

    /// Recover a hub from a durable disk **recovery projection** (plan phase 6):
    /// rebuild the in-memory canonical replica from the last durable snapshot on
    /// restart. At most one flush is lost; live editors re-sync their newer ops on
    /// reconnect. The projection is a recovery input, never authority.
    pub fn recover_from_projection(canonical_id: u64, projection: &[u8]) -> Result<Self> {
        Self::recover_from_projection_with_lineage(canonical_id, projection, None)
    }

    /// Recover a hub while preserving the lineage paired with the durable
    /// projection. When no matching metadata exists, mint a fresh lineage so
    /// obsolete durable deltas fail closed.
    pub fn recover_from_projection_with_lineage(
        canonical_id: u64,
        projection: &[u8],
        lineage: Option<&str>,
    ) -> Result<Self> {
        let canonical = ReplicaState::from_encoded(canonical_id, projection)?;
        // Seed the committed baseline from the recovered text so the very first
        // commit barrier after a restart can already detect an out-of-band disk
        // correction / compaction (`#staleinmem`) instead of waiting for a finalize
        // to record one.
        let recovered_text = canonical.text();
        let mut hub = Self::new(canonical_id);
        hub.canonical = canonical;
        hub.reset_live_document_projection(&recovered_text);
        if let Some(lineage) = lineage.filter(|value| !value.is_empty()) {
            hub.lineage = lineage.to_string();
            // `#deliverylineagestamp`: the projection's history is the one that
            // lineage named when it was persisted. If a generation fence rotated
            // the durable lineage since the last rebuild this differs from what
            // editors registered with, and they re-register (safe); otherwise
            // their registrations stay valid across the restart.
            hub.history_lineage = lineage.to_string();
        }
        hub.last_committed_text = Some(recovered_text);
        hub.last_committed_state_vector = Some(hub.canonical.state_vector());
        Ok(hub)
    }

    /// Recreate only the disposable relay around a controller-retained
    /// canonical target.
    pub fn from_retained_canonical_projection(
        canonical_id: u64,
        projection: &RetainedCanonicalProjection,
    ) -> Result<Self> {
        // A controller handoff already carries the committed text/frontier beside the encoded
        // CRDT. Re-entering through `recover_from_projection_with_lineage` would materialize the
        // entire ordered CRDT merely to overwrite that baseline below. Repeated editor
        // rebootstrap can make the retained history much larger than the visible document, so
        // that redundant materialization can pin a replacement controller at 100% CPU and block
        // the very RPC that is meant to complete the handoff.
        //
        // Decode the retained replica without rendering it on the default path. The opt-in
        // CellDocTree projection still needs the exact current canonical text, so its explicit
        // cutover pays that cost and keeps its incremental baseline correct.
        let canonical = ReplicaState::from_encoded_with_cached_text(
            canonical_id,
            &projection.state,
            &projection.current_text,
        )?;
        let mut hub = Self::new(canonical_id);
        hub.canonical = canonical;
        if let Some(lineage) = (!projection.lineage.is_empty()).then_some(&projection.lineage) {
            hub.lineage = lineage.clone();
        }
        if !projection.history_lineage.is_empty() {
            // The retained state is the same history, so deliveries from the
            // recreated relay stay acceptable to editors registered before it.
            hub.history_lineage = projection.history_lineage.clone();
        }
        hub.last_committed_text = projection.last_committed_text.clone();
        hub.last_committed_state_vector = projection.last_committed_state_vector.clone();
        hub.compact_epoch_requested = projection.compact_epoch_requested;
        hub.automatic_history_compaction_requested =
            projection.automatic_history_compaction_requested;
        hub.ctx.set(
            &hub.retained_replica_reseed_pending,
            projection.retained_replica_reseed_pending,
        );
        hub.component_structure_fenced = projection.component_structure_fenced;
        hub.binary_write_attribution = projection.binary_write_attribution.clone();
        if hub.live_document_projection_enabled() {
            let recovered_text = hub.canonical.text();
            hub.reset_live_document_projection(&recovered_text);
        }
        Ok(hub)
    }

    /// Snapshot the live controller target for a keyed Lazily cell. This is an
    /// in-memory reactive value, not a persistence or recovery-sidecar API.
    pub fn retained_canonical_projection(&self) -> RetainedCanonicalProjection {
        RetainedCanonicalProjection {
            state: self.canonical.encode_state(),
            current_text: self.canonical.text(),
            lineage: self.lineage.clone(),
            history_lineage: self.history_lineage.clone(),
            last_committed_text: self.last_committed_text.clone(),
            last_committed_state_vector: self.last_committed_state_vector.clone(),
            compact_epoch_requested: self.compact_epoch_requested,
            automatic_history_compaction_requested: self.automatic_history_compaction_requested,
            retained_replica_reseed_pending: self.retained_replica_reseed_pending(),
            component_structure_fenced: self.component_structure_fenced,
            binary_write_attribution: self.binary_write_attribution.clone(),
        }
    }

    pub fn lineage(&self) -> &str {
        &self.lineage
    }

    /// The CRDT history this hub's canonical extends (`#deliverylineagestamp`).
    /// See the `history_lineage` field.
    pub fn history_lineage(&self) -> &str {
        &self.history_lineage
    }

    /// The canonical (authoritative) converged text.
    pub fn canonical_text(&self) -> String {
        self.canonical.text()
    }

    /// The canonical text as the shared per-revision materialization.
    /// Every reader of one canonical revision gets the
    /// same buffer and the same memoized content hash, so serving N readers
    /// costs one projection rather than N copies and N hashes. Prefer this over
    /// [`Self::canonical_text`] on read paths.
    pub fn canonical_text_snapshot(&self) -> TextSnapshot {
        self.canonical.text_snapshot()
    }

    /// Identity of the canonical's current visible text.
    /// Unlike [`Self::canonical_state_vector`] it moves
    /// on every visible change — a tombstone delivered behind a later op from
    /// the same peer included — and it is unique within this process even
    /// across a canonical rebuilt from text.
    pub fn canonical_text_revision(&self) -> u64 {
        self.canonical.text_revision()
    }

    /// The canonical's text changes since its text revision `revision`, as
    /// sequential byte splices (`#incrementalreconcile`,
    /// [`ReplicaState::text_changes_since`]). `None` when its journal does
    /// not reach back that far, including a revision of a canonical this hub
    /// has since replaced; the first call starts the journal.
    pub fn canonical_text_changes_since(&self, revision: u64) -> Option<Vec<TextSplice>> {
        self.canonical.text_changes_since(revision)
    }

    /// Whole-document text builds the current canonical replica performed. See
    /// [`ReplicaState::text_materializations`].
    pub fn canonical_text_materializations(&self) -> u64 {
        self.canonical.text_materializations()
    }

    /// A compact revision token for the authoritative canonical replica.
    ///
    /// Unlike [`Self::canonical_text`], this does not materialize the document.
    /// Observation paths can compare the encoded CRDT state vector and fetch the
    /// full text only after the canonical frontier changes.
    pub fn canonical_state_vector(&self) -> Vec<u8> {
        self.canonical.state_vector()
    }

    /// Whether the canonical replica already contains every operation named by a
    /// retained editor frontier.
    ///
    /// A version vector can be decoded successfully while still being *ahead of*
    /// the canonical replica (for example after the controller rebuilt its CRDT
    /// history from a committed text projection). Treating that frontier as an
    /// incremental-bootstrap base would let the replacement editor relabel and
    /// replay the obsolete op history into the new lineage.
    pub fn canonical_covers_state_vector(&self, state_vector: &[u8]) -> Result<bool> {
        self.canonical.covers_state_vector(state_vector)
    }

    /// Encode only the canonical operations missing from `state_vector`.
    ///
    /// Registration normally needs a whole canonical bootstrap because a fresh
    /// editor replica has no prior state. A replacement editor/native generation
    /// can retain its local encoded state across the handoff, though, so sending
    /// its frontier lets the controller return only the missing suffix.
    pub fn canonical_diff(&self, state_vector: &[u8]) -> Result<Vec<u8>> {
        self.canonical.diff(state_vector)
    }

    /// A registered member's current text (for inspection / tests).
    pub fn member_text(&self, client_id: u64) -> Option<String> {
        self.members.get(&client_id).map(|m| m.replica.text())
    }

    /// The number of currently-live (connected) members — a reactive read of the
    /// derived `live_editor_count` slot, not a pull-scan over `members`.
    pub fn live_count(&self) -> usize {
        self.ctx.get(&self.live_editor_count)
    }

    /// Whether the process-global owner may drop this hub without losing live
    /// or uncommitted document state.
    ///
    /// An empty member set alone is insufficient: the canonical may still be
    /// ahead of the last disk commit. Re-contact can safely rebuild from disk
    /// only after that committed baseline exactly matches the canonical CRDT
    /// frontier. The frontier comparison avoids materializing large documents
    /// while the process-global relay registry is locked.
    pub fn is_safe_to_evict(&self) -> bool {
        self.members.is_empty()
            && self.pending_rebootstrap.is_empty()
            && self
                .last_committed_state_vector
                .as_ref()
                .is_some_and(|committed| self.canonical.state_vector() == *committed)
    }

    /// Whether `client_id` is registered (live or offline).
    pub fn is_registered(&self, client_id: u64) -> bool {
        self.members.contains_key(&client_id)
    }

    /// Validate that `client_id` may register: it must not collide with the
    /// canonical id or an already-registered member. Collision is a hard error
    /// (collision = corruption per the plan's unique-stable-client-id rule).
    pub fn validate_unique(&self, client_id: u64) -> Result<()> {
        if client_id == self.canonical_id {
            return Err(anyhow!(
                "client-id collision: {client_id} is the canonical replica id"
            ));
        }
        if self.members.contains_key(&client_id) {
            return Err(anyhow!(
                "client-id collision: replica {client_id} is already registered"
            ));
        }
        Ok(())
    }

    /// Register an editor replica with the hub, bootstrapping it from the
    /// canonical replica's encoded state so it starts converged (the single
    /// whole-state exchange on first contact; all later traffic is deltas).
    ///
    /// Errors on a client-id collision (canonical id or already-registered) —
    /// unique stable client-ids are required for deterministic op attribution.
    pub fn register(&mut self, client_id: u64) -> Result<()> {
        self.validate_unique(client_id)?;
        self.lineage_retired_members.remove(&client_id);
        let bootstrap = self.canonical.encode_state();
        let replica = ReplicaState::from_encoded(client_id, &bootstrap)?;
        let observed_replica = ReplicaState::from_encoded(client_id, &bootstrap)?;
        self.members.insert(
            client_id,
            Member {
                replica,
                observed_replica,
                retired_replica: None,
                generation: 0,
                last_ack_generation: 0,
                pending: VecDeque::new(),
                redeliveries_without_ack: 0,
                barrier_waits_without_progress: 0,
                nonconvergence_recovery_signaled: false,
                nonconvergence_recovery_retry: RecoveryRetryBackoff::default(),
            },
        );
        // Materialize this member's liveness cell (live-on-register) and bump the
        // membership epoch so the derived count observes the newly-present key.
        self.set_live(client_id, true);
        self.bump_membership_epoch();
        Ok(())
    }

    /// Fence a member whose first contact with this hub was an incremental
    /// update from a retained editor generation: its updates stay quarantined
    /// and it owes a canonical projection receipt.
    pub fn require_canonical_projection(&mut self, client_id: u64) {
        self.canonical_projection_required
            .set(&self.ctx, client_id, true);
        self.replica_updates_fenced.set(&self.ctx, client_id, true);
    }

    /// Whether incremental updates from `client_id` are quarantined
    /// (`#editorauth3`). See the `replica_updates_fenced` field.
    pub fn replica_updates_fenced(&self, client_id: u64) -> bool {
        self.replica_updates_fenced
            .observe(&self.ctx, &client_id)
            .unwrap_or(false)
    }

    fn clear_canonical_projection_obligation(&self, client_id: u64) {
        self.canonical_projection_required
            .set(&self.ctx, client_id, false);
        self.replica_updates_fenced.set(&self.ctx, client_id, false);
    }

    /// Fence each registered author of a quarantined durable document-op frame
    /// and queue the current canonical projection as its repair receipt.
    ///
    /// The CRDT operation ids are the causal evidence. Unknown or retired peers
    /// are ignored, so one stale frame cannot fence an unrelated live replica.
    pub fn fence_registered_document_op_origins(
        &mut self,
        origin_ids: impl IntoIterator<Item = u64>,
    ) -> Result<DocumentOpOriginFence> {
        let mut unique = HashSet::new();
        let mut result = DocumentOpOriginFence::default();
        for client_id in origin_ids {
            if !unique.insert(client_id) || !self.is_registered(client_id) {
                continue;
            }
            result.registered_origins += 1;
            self.require_canonical_projection(client_id);
            if self.ensure_canonical_projection_receipt(client_id)? {
                result.projections_queued += 1;
            }
        }
        Ok(result)
    }

    /// Whether this relay generation has projected the controller canonical.
    pub fn controller_projection_established(&self) -> bool {
        self.ctx.get(&self.controller_projection_established)
    }

    /// Publish that the current relay generation consumes the controller-owned
    /// canonical projection.
    pub fn establish_controller_projection(&self) {
        self.ctx.set(&self.controller_projection_established, true);
    }

    /// Fence the transient empty hub used to recover a retained native replica.
    /// The hub remains routable so the editor can publish its delta, but it is
    /// not a readable or committable canonical document yet.
    pub fn begin_retained_replica_reseed(&self) {
        self.ctx.set(&self.retained_replica_reseed_pending, true);
        self.bump_delivery_epoch();
    }

    pub fn retained_replica_reseed_pending(&self) -> bool {
        self.ctx.get(&self.retained_replica_reseed_pending)
    }

    /// `#installreattachambiguous`: a reseed hub takes the history of the
    /// retained replica that reseeds it. Its canonical holds no op yet, and the
    /// reseed publishes exactly that replica's ops into it, so the op-id
    /// namespace the canonical extends IS the replica's history. Minting a new
    /// history id here (what [`Self::new`] does) made every later registration
    /// from the same retained replica read as foreign
    /// (`crdt_replica_register_history_lineage_mismatch`), withholding the
    /// coverage proof, so an editor whose buffer still equalled its settled
    /// shadow held `ambiguous-retained-projection` after every `make install`.
    ///
    /// Refused (returns `false`) unless a reseed is pending and the canonical
    /// holds no operation: only an empty history can be renamed without
    /// changing what any op id means. The durable-frame [`Self::lineage`] is
    /// unchanged; it fences frames, not histories.
    pub fn adopt_retained_replica_history(&mut self, history_lineage: &str) -> bool {
        if history_lineage.is_empty()
            || !self.retained_replica_reseed_pending()
            || self.canonical.state_vector() != ReplicaState::new(self.canonical_id).state_vector()
        {
            return false;
        }
        self.history_lineage = history_lineage.to_string();
        true
    }

    fn complete_retained_replica_reseed(&self) {
        if !self.retained_replica_reseed_pending() {
            return;
        }
        // `#componentownclose`: a retained editor reseed transfers document
        // authority to the editor's buffer, and an empty fresh-controller hub
        // has no pre-update canonical for the live parse guard to restore.
        // A buffer whose component markers do not pair (an opener closed by a
        // sibling's close, or an opener with no close) must never become the
        // readable, committable, persistable canonical. Keep the fence up: the
        // hub keeps absorbing the editor's ops, so the reseed completes on the
        // first update after the operator repairs the markers.
        if self.retained_replica_reseed_structural_refusal().is_some() {
            return;
        }
        // `#emptycanonicaldeadlock`: an empty reseed holds no text, so it can
        // never be authority. Completing it would make the readable,
        // committable, persistable canonical the empty string while an editor
        // (whose buffer may hold the whole document) is attached. Keep the
        // fence up: the first update that carries text completes the reseed.
        if self.retained_replica_reseed_empty() {
            return;
        }
        self.ctx.set(&self.retained_replica_reseed_pending, false);
        self.bump_delivery_epoch();
    }

    /// `#emptycanonicaldeadlock`: a pending retained reseed whose text is still
    /// empty (a zero-length retained replica or a zero-byte bootstrap). It
    /// stays fenced: an empty canonical is never authority.
    pub fn retained_replica_reseed_empty(&self) -> bool {
        self.retained_replica_reseed_pending() && self.canonical.text().is_empty()
    }

    /// `#componentownclose`: why a pending retained reseed stays fenced, i.e.
    /// the component parse failure of the text the editor reseeded. `None`
    /// when no reseed is pending or the reseeded text pairs every marker.
    pub fn retained_replica_reseed_structural_refusal(&self) -> Option<String> {
        if !self.retained_replica_reseed_pending() {
            return None;
        }
        element::component_parse_failure(&self.canonical.text())
    }

    /// `#componentownclose` live fence: a live editor update removed a
    /// component marker and broke the pairing. Refuse adoption instead of
    /// restoring the last valid text over the operator's buffer: the canonical
    /// keeps the operator's ops (no revert, no push-back to the editor), and
    /// [`Self::component_structure_refusal`] keeps it out of current-text
    /// reads and the commit barrier until the markers pair again.
    pub fn fence_component_structure(&mut self) {
        if !self.component_structure_fenced {
            self.component_structure_fenced = true;
            self.bump_delivery_epoch();
        }
    }

    /// Whether the live component-structure fence is up (it may already be
    /// releasable; see [`Self::component_structure_refusal`]).
    pub fn component_structure_fenced(&self) -> bool {
        self.component_structure_fenced
    }

    /// The text of the last commit boundary this hub recorded, if any.
    pub fn last_committed_text(&self) -> Option<&str> {
        self.last_committed_text.as_deref()
    }

    /// `#componentownclose`: why the canonical is not adoptable right now.
    /// The live fence's parse failure first, else a pending retained reseed's.
    /// `None` when neither fence holds the canonical back.
    pub fn component_structure_refusal(&self) -> Option<String> {
        if self.component_structure_fenced
            && let Some(reason) = element::component_parse_failure(&self.canonical.text())
        {
            return Some(reason);
        }
        self.retained_replica_reseed_structural_refusal()
    }

    /// Drop the live fence once the canonical parses again: the operator's
    /// repair is adopted as ordinary current text on the op that made it.
    fn release_repaired_component_structure_fence(&mut self) {
        if self.component_structure_fenced
            && element::component_parse_failure(&self.canonical.text()).is_none()
        {
            self.component_structure_fenced = false;
            self.bump_delivery_epoch();
        }
    }

    /// Whether additive updates from `client_id` must remain quarantined until
    /// the retained controller target is visibly projected to that member.
    /// Whether `client_id` registered before the canonical history was last
    /// rebuilt, so its editor replica still holds a retired history and must
    /// re-register before it may receive another delta
    /// (`#replicapositiondrift`). See the `lineage_retired_members` field.
    pub fn member_lineage_retired(&self, client_id: u64) -> bool {
        self.lineage_retired_members.contains(&client_id)
    }

    /// A registration just installed a full bootstrap of the current canonical
    /// into `client_id`'s editor replica, replacing the retired history
    /// (`#replicapositiondrift`). Returns whether the member was retired.
    pub fn renew_member_lineage(&mut self, client_id: u64) -> bool {
        if let Some(member) = self.members.get_mut(&client_id) {
            member.retired_replica = None;
        }
        self.lineage_retired_members.remove(&client_id)
    }

    /// Mark every current member as holding the history a text rebuild just
    /// retired (`#replicapositiondrift`). Resetting a member's hub-side mirror
    /// does not reset the editor's own replica, so the mirror is kept as
    /// [`Member::retired_replica`]: the caller installs a fresh one. A member
    /// that was already retired keeps the mirror of the history its editor
    /// holds, not the one it never adopted.
    fn retire_member_lineages(&mut self) {
        for (&id, member) in &mut self.members {
            if self.lineage_retired_members.insert(id) {
                member.retired_replica = Some(std::mem::replace(
                    &mut member.replica,
                    ReplicaState::new(id),
                ));
            }
        }
    }

    /// Restate an update from a retired member in the current history
    /// (`#q-2ee6b28990cc`).
    ///
    /// A text rebuild (history compaction, Compact Exchange, a disk
    /// correction) gives every character a new op id. An editor that has not
    /// registered again keeps publishing against the old ids: merged as is,
    /// its deletions name characters the canonical no longer knows and only
    /// its insertions land, so rewriting a row leaves the old row behind.
    ///
    /// The retired mirror knows those ids. Applying the update there gives the
    /// text the operator changed and what it became, and that one change is
    /// rebased onto this member's mirror in the current history. The mirror
    /// also holds controller writes the editor has not acknowledged, so an
    /// editor that installs a replace delivery through its retired replica
    /// restates text the mirror already has and publishes nothing. An edit
    /// that overlaps text the rebuild changed has no clean merge: it is
    /// refused with [`RetiredHistoryEdit`], and so is every later update from
    /// that history, because it builds on the refused one. The pending replace
    /// delivery is dropped with it, since it would roll the operator's buffer
    /// back; the next pull asks the editor to register again instead.
    ///
    /// The restated edit is already on the mirror.
    fn restate_retired_update(&mut self, client_id: u64, update: &[u8]) -> Result<RestatedUpdate> {
        let member = self
            .members
            .get_mut(&client_id)
            .ok_or_else(|| anyhow!("replica {client_id} is not registered"))?;
        let current = &member.replica;
        let mirror_before = current.text();
        let restated = match member.retired_replica.as_ref() {
            Some(retired) => {
                let before = retired.text();
                retired.apply_update(update)?;
                let after = retired.text();
                if before == mirror_before {
                    // The rebuild kept the text: the operator's change applies
                    // as it is. Nothing to compare, so a row that reads like
                    // another one is never taken for it.
                    Some(single_splice(&before, &after))
                } else {
                    registration_rebase(&before, &after, &mirror_before).ok()
                }
            }
            None => None,
        };
        let Some(batch) = restated else {
            member.retired_replica = None;
            self.pending_rebootstrap.remove(&client_id);
            return Err(anyhow::Error::new(RetiredHistoryEdit { client_id }));
        };
        let frontier = current.state_vector();
        for edit in &batch.edits {
            current.apply_local_edit(
                u32::try_from(edit.offset_code_points)?,
                u32::try_from(edit.delete_code_points)?,
                &edit.insert,
            );
        }
        Ok(RestatedUpdate {
            update: current.diff(&frontier)?,
            mirror_before,
        })
    }

    pub fn awaits_canonical_projection(&self, client_id: u64) -> bool {
        self.canonical_projection_required
            .observe(&self.ctx, &client_id)
            .unwrap_or(false)
    }

    /// Deregister an editor replica: drop its hub-side mirror AND expire its
    /// ephemeral awareness/presence entry. The awareness channel never outlives a
    /// connection (it is not persisted and not committed).
    pub fn deregister(&mut self, client_id: u64) -> bool {
        self.awareness.remove(client_id);
        let removed = self.members.remove(&client_id).is_some();
        self.lineage_retired_members.remove(&client_id);
        if removed {
            self.pending_rebootstrap.remove(&client_id);
            self.clear_canonical_projection_obligation(client_id);
            // The cell stays present-but-false (deferral, not de-allocation) so it is
            // no longer counted; a later re-register flips the same cell back to true.
            self.set_live(client_id, false);
        }
        removed
    }

    /// Mark a member offline (disconnected) without losing its replica state. A
    /// disconnected member is skipped by broadcasts and the commit barrier and
    /// catches up via [`Self::reconnect`]. Its presence entry is expired (a
    /// disconnected cursor must not linger).
    pub fn disconnect(&mut self, client_id: u64) -> bool {
        self.awareness.remove(client_id);
        let existed = match self.members.get_mut(&client_id) {
            Some(m) => {
                m.pending.clear();
                m.clear_nonconvergence_streaks();
                true
            }
            None => false,
        };
        if existed {
            // `set_live` bumps the delivery epoch for both writes.
            self.set_live(client_id, false);
        }
        existed
    }

    /// Reconnect a member: a **bidirectional state-vector catch-up** that proves
    /// no data loss. The member's offline edits flow into the canonical replica
    /// and the updates it missed while offline flow back into it. After this the
    /// member and canonical have converged.
    pub fn reconnect(&mut self, client_id: u64) -> Result<()> {
        let before_text = self.canonical.text();
        let member = self
            .members
            .get_mut(&client_id)
            .ok_or_else(|| anyhow!("replica {client_id} is not registered"))?;
        member.pending.clear();
        member.clear_nonconvergence_streaks();
        // Pull the member's offline ops into canonical, then push back everything
        // the member missed. Both directions are state-vector deltas.
        let to_canonical = member.replica.diff(&self.canonical.state_vector())?;
        let to_member = self.canonical.diff(&member.replica.state_vector())?;
        self.canonical.apply_update(&to_canonical)?;
        member.replica.apply_update(&to_member)?;
        let after_text = self.canonical.text();
        self.sync_live_document_projection(&before_text, &after_text);
        // Mark live only after a successful bidirectional catch-up (the `member`
        // borrow above must end before touching the reactive `ctx`).
        self.set_live(client_id, true);
        Ok(())
    }

    /// Apply a local edit to member `client_id`'s replica ONLY (the editor typing
    /// into its own local-first replica). The op is **not** yet relayed to the
    /// canonical replica or to peers — this models the editor→supervisor direction
    /// so propagation lag (and the commit barrier's "un-propagated ops" case) is
    /// representable. Call [`Self::relay`] (or use [`Self::apply_local`]) to
    /// propagate, or let [`Self::commit_barrier`] flush it at a checkpoint.
    pub fn local_edit(
        &self,
        client_id: u64,
        offset: u32,
        delete_len: u32,
        insert: &str,
    ) -> Result<()> {
        let member = self
            .members
            .get(&client_id)
            .ok_or_else(|| anyhow!("replica {client_id} is not registered"))?;
        member.replica.apply_local_edit(offset, delete_len, insert);
        Ok(())
    }

    /// Put a generated queue id back after its list marker on the canonical
    /// replica. Returns whether the visible text changed. The corrective ops
    /// are ordinary local edits, so the next delta carries them.
    fn repair_generated_id_before_list_marker(&mut self) -> Result<bool> {
        let current = self.canonical.text();
        let repaired = agent_doc_element_queue::repair_generated_id_before_list_marker(&current);
        if repaired.as_ref() == current {
            return Ok(false);
        }
        for (offset, delete_len, text) in minimal_char_span_edits(&current, repaired.as_ref())? {
            self.canonical.apply_local_edit(offset, delete_len, &text);
        }
        Ok(true)
    }

    /// Relay member `client_id`'s pending local ops to the hub: pull everything
    /// the member holds that the canonical replica is missing INTO canonical, then
    /// build the fan-out packet of those new op(s) for every OTHER live member,
    /// **without delivering it** (the caller controls delivery timing / ordering —
    /// used to model fan-out lag and out-of-order delivery). Use [`Self::relay`]
    /// for the immediate-delivery live path.
    pub fn relay_capture(&mut self, client_id: u64) -> Result<BroadcastPacket> {
        let before_text = self.canonical.text();
        let member = self
            .members
            .get(&client_id)
            .ok_or_else(|| anyhow!("replica {client_id} is not registered"))?;
        // Canonical SV before integrating, so the packet carries exactly the new op(s).
        let before = self.canonical.state_vector();
        let into_canonical = member.replica.diff(&self.canonical.state_vector())?;
        self.canonical.apply_update(&into_canonical)?;
        let id_repaired = self.repair_generated_id_before_list_marker()?;
        let after_text = self.canonical.text();
        self.sync_live_document_projection(&before_text, &after_text);
        let update = self.canonical.diff(&before)?;
        let targets: Vec<u64> = self
            .members
            .keys()
            .copied()
            .filter(|id| (id_repaired || *id != client_id) && self.is_live(*id))
            .collect();
        let packet = BroadcastPacket {
            origin: client_id,
            update,
            targets,
            component_isolation_reconciled: false,
            component_isolation_refused_lossy: false,
            component_scope: ComponentScopeOutcome::NotRequested,
        };
        self.enqueue_delivery(&packet);
        Ok(packet)
    }

    /// Apply a raw encoded lazily `TextCrdt` delta from member `client_id` to that
    /// member's hub-side mirror, integrate the new op(s) into the canonical
    /// replica, and capture the fan-out packet of those op(s) for every OTHER
    /// live member **without delivering it** (the caller controls delivery — the
    /// live IPC path delivers into the hub-side mirrors so the next peer
    /// `ReplicaUpdate`/sync carries them, and returns the per-target deltas to
    /// the requester for socket fan-out).
    ///
    /// This is the IPC-delta analog of [`Self::relay_capture`]: where
    /// `relay_capture` works from a `local_edit` (offset/len) applied to the
    /// mirror, this accepts the encoded update the editor's FFI node produced
    /// (`agent_doc_replica_diff`) so the editor — not the hub — owns the local
    /// edit. Operation identities make apply idempotent and reorder-safe, so a
    /// duplicate or out-of-order update converges rather than corrupting.
    pub fn relay_update_capture(
        &mut self,
        client_id: u64,
        update: &[u8],
    ) -> Result<BroadcastPacket> {
        // `#q-2ee6b28990cc`: never merge op ids of a retired history.
        let restated = self
            .member_lineage_retired(client_id)
            .then(|| self.restate_retired_update(client_id, update))
            .transpose()?;
        let update = restated
            .as_ref()
            .map_or(update, |restated| restated.update.as_slice());
        let before_text = self.canonical.text();
        let member = self
            .members
            .get(&client_id)
            .ok_or_else(|| anyhow!("replica {client_id} is not registered"))?;
        let member_before_text = restated.as_ref().map_or_else(
            || member.replica.text(),
            |restated| restated.mirror_before.clone(),
        );
        let observed_before_text = member.observed_replica.text();
        // Apply the editor's encoded op to its hub-side mirror first.
        member.replica.apply_update(update)?;
        let member_after_text = member.replica.text();
        // The acknowledged mirror has intentionally not absorbed unacknowledged
        // outbound controller writes. Applying the editor's own delta here
        // reconstructs the actual before/after intent that produced this update.
        member.observed_replica.apply_update(update)?;
        let observed_after_text = member.observed_replica.text();
        // Then pull whatever the mirror now holds that canonical is missing.
        let before = self.canonical.state_vector();
        let into_canonical = member.replica.diff(&self.canonical.state_vector())?;
        self.canonical.apply_update(&into_canonical)?;
        let after_text = self.canonical.text();

        // `TextCrdt` retains character origins, not agent-doc component
        // identity. A member editing an older projection can therefore produce
        // a causally valid insertion that a raw union materializes on the far
        // side of a component marker after a concurrent broad replacement.
        // Reconstruct what that member actually intended before deciding whether
        // the union did that. Prefer the editor-acknowledged frontier; fall back
        // to the optimistic member mirror only when a causally incomplete update
        // cannot yet materialize against that frontier.
        let (intent_before_text, intent_after_text) = if observed_before_text != observed_after_text
        {
            (&observed_before_text, &observed_after_text)
        } else {
            (&member_before_text, &member_after_text)
        };
        // Plain-text documents have no component boundary to protect and must
        // retain native CRDT peer-union behavior. The semantic firewall is only
        // active once the canonical document actually contains component cells.
        let component_scoped = !project_document(&before_text).is_empty();
        let mut component_isolation_refused_lossy = false;
        let mut component_isolation_reconciled = false;
        if component_scoped
            && (intent_before_text != &before_text || intent_after_text != &after_text)
        {
            // `#reconcilesyntheticbase`: the trigger is positive evidence of
            // cross-component damage — a region that changed while the member's
            // own before/after buffers agree it was untouched, so the member's
            // characters demonstrably materialized outside the component it was
            // editing. It is no longer a disagreement with a merge taken over a
            // synthetic base; that arbiter reasoned over fabricated op identities
            // and its verdict could not authorize anything, let alone a repair
            // that rebootstrapped every replica.
            let damaged = cross_component_union_damage(
                &before_text,
                &after_text,
                intent_before_text,
                intent_after_text,
            );
            if !damaged.is_empty() {
                match component_scoped_region_restore(&after_text, &before_text, &damaged) {
                    Some(edits) if !edits.is_empty() => {
                        // `#queuelineclobber`: the repair must never drop text
                        // this member just inserted. Region-scoped restoration
                        // cannot reach the region the member edited, so this is a
                        // post-condition rather than a gamble — but it is checked
                        // on the prospective result, before any op reaches the
                        // canonical, so a refusal costs nothing.
                        let prospective = apply_region_restore(&after_text, &edits);
                        let lost = member_insertions_lost_by(
                            intent_before_text,
                            intent_after_text,
                            &prospective,
                        );
                        let repaired = if lost.is_empty() {
                            Some(prospective)
                        } else {
                            relocate_lost_member_insertions(
                                intent_before_text,
                                intent_after_text,
                                &prospective,
                            )
                            .filter(|relocated| {
                                member_insertions_lost_by(
                                    intent_before_text,
                                    intent_after_text,
                                    relocated,
                                )
                                .is_empty()
                            })
                        };
                        if let Some(repaired) = repaired {
                            for (offset, delete_len, text) in
                                minimal_char_span_edits(&after_text, &repaired)?
                            {
                                self.canonical.apply_local_edit(offset, delete_len, &text);
                            }
                            component_isolation_reconciled = true;
                            eprintln!(
                                "[crdt] component_isolation_regions_restored client_id={client_id} regions={damaged:?} relocated_lines={}",
                                lost.len(),
                            );
                        } else {
                            component_isolation_refused_lossy = true;
                            eprintln!(
                                "[crdt] component_isolation_restore_refused reason=member_insertion_would_be_lost client_id={client_id} regions={damaged:?} lost_lines={} first={:?}",
                                lost.len(),
                                lost.first()
                                    .map(|line| line.chars().take(120).collect::<String>()),
                            );
                        }
                    }
                    // The union no longer parses into regions, so no narrow
                    // repair can be expressed. Publish the raw union: the
                    // `agent-doc-crdt-relay-io` parse guard restores the
                    // pre-update canonical for exactly this case, and a
                    // whole-document rebuild here would cost every replica its
                    // unacknowledged typing to fix a structural break that guard
                    // already owns.
                    _ => {
                        component_isolation_refused_lossy = true;
                        eprintln!(
                            "[crdt] component_isolation_restore_refused reason=region_map_unavailable client_id={client_id} regions={damaged:?}"
                        );
                    }
                }
            }
        }
        // `#projectionprefixrace`: a controller lifecycle projection and an
        // operator insertion at the first work character are concurrent inserts
        // at one CRDT anchor. The union preserves both, but may order them as
        // `When 📥 work`. Repair only when the controller-before row, the
        // editor's observed before/after intent, and the union all prove that
        // exact displacement. The origin must receive the corrective delta too.
        let projection_union = self.canonical.text();
        if let Some(repaired) = agent_doc_merge::crdt::repair_displaced_attempt_projection(
            &before_text,
            &projection_union,
            intent_before_text,
            intent_after_text,
        ) {
            for (offset, delete_len, text) in minimal_char_span_edits(&projection_union, &repaired)?
            {
                self.canonical.apply_local_edit(offset, delete_len, &text);
            }
            component_isolation_reconciled = true;
            eprintln!("[crdt] displaced_attempt_projection_repaired client_id={client_id}");
        }
        let id_repaired = self.repair_generated_id_before_list_marker()?;
        if id_repaired {
            eprintln!("[crdt] generated_id_before_list_marker_repaired client_id={client_id}");
        }
        let published_text = self.canonical.text();
        self.sync_live_document_projection(&before_text, &published_text);
        let delta = self.canonical.diff(&before)?;
        // A restored region has to reach the ORIGIN editor too. Convergence is
        // deterministic, so the editor that produced the update will materialize
        // the same cross-component result as soon as it applies the canonical's
        // concurrent write; excluding it would leave the one buffer that can see
        // the damage uncorrected. Deltas are idempotent, so re-sending the
        // member's own ops back to it is a no-op.
        let targets: Vec<u64> = self
            .members
            .keys()
            .copied()
            .filter(|id| {
                (component_isolation_reconciled || id_repaired || *id != client_id)
                    && self.is_live(*id)
            })
            .collect();
        let packet = BroadcastPacket {
            origin: client_id,
            update: delta,
            targets,
            component_isolation_reconciled,
            component_isolation_refused_lossy,
            component_scope: ComponentScopeOutcome::NotRequested,
        };
        self.enqueue_delivery(&packet);
        // The retained native replica has now supplied a decodable causal
        // frontier. Only this content-bearing round trip can promote the
        // fresh controller's temporary empty hub to document authority.
        self.complete_retained_replica_reseed();
        self.release_repaired_component_structure_fence();
        Ok(packet)
    }

    /// Apply a raw encoded lazily `TextCrdt` delta from `client_id` and **immediately
    /// broadcast** the resulting delta to every other live member's hub-side
    /// mirror (the normal live IPC path). Returns the delivered packet so the
    /// caller can also relay the per-target delta out over the socket to the
    /// peers' FFI nodes.
    pub fn relay_update(&mut self, client_id: u64, update: &[u8]) -> Result<BroadcastPacket> {
        let packet = self.relay_update_capture(client_id, update)?;
        for target in &packet.targets {
            self.deliver(*target, &packet.update)?;
        }
        Ok(packet)
    }

    /// Fold a document-op **delta frame** straight into the canonical replica
    /// **without requiring a registered member** — the durable document-op
    /// replication path (`#docop-plane`, P2). `delta` is the same wire unit as
    /// [`Self::relay_update`]: a `serde_json` `Vec<lazily::TextOp>` (a
    /// `ReplicaState::diff` / `agent-doc-reliable-sync-io::document_op` frame body).
    ///
    /// This is the fix for the `live_editors == 0` freeze: [`Self::relay_update`]
    /// only reaches the canonical through a live registered member, so a connected
    /// plugin whose CRDT member registration lapsed (the phantom lease) could not
    /// feed the canonical and it went stale. A durably-replicated document-op frame
    /// lands here regardless of member state, so the canonical is never frozen while
    /// an editor is connected. Applying is idempotent + commutative (each `TextOp`
    /// carries its `OpId`), so a duplicate or out-of-order frame converges rather
    /// than corrupting. The resulting canonical delta is broadcast to every live
    /// member so connected editors also converge. Returns the broadcast packet;
    /// `packet.update` is the empty-delta encoding when the frame added nothing new.
    fn apply_document_op_delta_checked(&mut self, delta: &[u8]) -> Result<Option<BroadcastPacket>> {
        let before_text = self.canonical.text();
        let before = self.canonical.state_vector();
        let candidate_text = self.canonical.preview_update_text(delta)?;
        let target_text = if element::structural_corruption_reason(&before_text).is_none()
            && element::structural_corruption_reason(&candidate_text).is_some()
        {
            let repairs: Vec<String> = visible_insertion_runs(delta)?
                .into_iter()
                .filter_map(|insertion| {
                    element::repair_spliced_queue_close_marker(&candidate_text, &insertion)
                })
                .collect();
            let [repaired] = repairs.as_slice() else {
                return Ok(None);
            };
            repaired.clone()
        } else {
            candidate_text.clone()
        };

        self.canonical.apply_update(delta)?;
        if target_text != candidate_text {
            for (offset, delete_len, insert) in
                minimal_char_span_edits(&candidate_text, &target_text)?
            {
                self.canonical.apply_local_edit(offset, delete_len, &insert);
            }
        }
        let after_text = self.canonical.text();
        self.sync_live_document_projection(&before_text, &after_text);
        let out = self.canonical.diff(&before)?;
        let targets: Vec<u64> = self
            .members
            .keys()
            .copied()
            .filter(|id| self.is_live(*id))
            .collect();
        let packet = BroadcastPacket {
            origin: self.canonical_id,
            update: out,
            targets,
            component_isolation_reconciled: false,
            component_isolation_refused_lossy: false,
            component_scope: ComponentScopeOutcome::NotRequested,
        };
        self.enqueue_delivery(&packet);
        Ok(Some(packet))
    }

    pub fn apply_document_op_delta(&mut self, delta: &[u8]) -> Result<BroadcastPacket> {
        self.apply_document_op_delta_checked(delta)?.ok_or_else(|| {
            anyhow!("document-op delta would corrupt binary-owned component scaffolding")
        })
    }

    /// Apply a durable editor delta only when its lineage identifies the
    /// canonical history it was produced from. Mismatches are terminal
    /// quarantine outcomes rather than errors: retrying the same stale frame
    /// cannot make it safe and would wedge the reliable-sync ACK frontier.
    pub fn apply_document_op_delta_in_lineage(
        &mut self,
        lineage: Option<&str>,
        delta: &[u8],
    ) -> Result<DocumentOpDeltaOutcome> {
        match lineage {
            Some(lineage) if lineage != self.lineage => {
                return Ok(DocumentOpDeltaOutcome::StaleLineage);
            }
            None if !self.legacy_document_ops_allowed => {
                return Ok(DocumentOpDeltaOutcome::LegacyQuarantined);
            }
            _ => {}
        }
        let before_frontier = self.canonical.state_vector();
        let before = self.canonical.text();
        let Some(_) = self.apply_document_op_delta_checked(delta)? else {
            return Ok(DocumentOpDeltaOutcome::StructuralQuarantined);
        };
        // A fresh controller may deliberately start with an empty canonical and
        // wait for the retained native replica to reseed it. The editor publishes
        // that frontier through both the direct replica-update path and the
        // durable document-op plane. Accepting the lineage-fenced durable frame
        // must therefore promote the hub too; otherwise its delivery queue can be
        // fully converged while every current-text read remains `sync_pending`.
        // A stale/legacy frame or an accepted no-op is not promotion evidence.
        if lineage.is_some() && self.canonical.state_vector() != before_frontier {
            self.complete_retained_replica_reseed();
        }
        self.release_repaired_component_structure_fence();
        Ok(DocumentOpDeltaOutcome::Applied {
            changed: self.canonical.text() != before,
        })
    }

    /// The canonical replica's encoded state — the bootstrap snapshot a freshly
    /// registering editor needs on first contact (all later traffic is deltas).
    pub fn canonical_encoded_state(&self) -> Vec<u8> {
        self.canonical.encode_state()
    }

    /// Deliver an update to one target replica (idempotent + causal-buffered by
    /// the CRDT, so out-of-order delivery self-heals once missing ops arrive). A no-op
    /// if the target is gone.
    pub fn deliver(&self, target: u64, update: &[u8]) -> Result<()> {
        if let Some(member) = self.members.get(&target) {
            member.replica.apply_update(update)?;
        }
        Ok(())
    }

    /// Relay member `client_id`'s pending local ops and **immediately broadcast**
    /// them to every other live member (the normal live path). Returns the packet
    /// that was delivered.
    pub fn relay(&mut self, client_id: u64) -> Result<BroadcastPacket> {
        let packet = self.relay_capture(client_id)?;
        for target in &packet.targets {
            self.deliver(*target, &packet.update)?;
        }
        Ok(packet)
    }

    /// Apply a local edit and immediately relay + broadcast it (the normal live
    /// path = [`Self::local_edit`] + [`Self::relay`]). Returns the delivered packet.
    pub fn apply_local(
        &mut self,
        client_id: u64,
        offset: u32,
        delete_len: u32,
        insert: &str,
    ) -> Result<BroadcastPacket> {
        self.local_edit(client_id, offset, delete_len, insert)?;
        self.relay(client_id)
    }

    /// [`Self::apply_canonical_replace_scoped`] for a write agent-doc itself
    /// authored (a CP write from a binary command or controller projection),
    /// recorded as a binary-authored op (`#attachauthorattribution`).
    ///
    /// Only binary write paths may call this. Every other canonical change
    /// (editor relay updates, document-op deltas, disk rebuilds, reseeds,
    /// recovery roll-forwards) goes through its own path and is therefore
    /// unattributed by construction.
    pub fn apply_binary_authored_replace_scoped(
        &mut self,
        expected_current: &str,
        content: &str,
        scope: Option<&agent_doc_element::ComponentWriteScope>,
        source: &str,
    ) -> Result<BroadcastPacket> {
        let packet = self.apply_canonical_replace_scoped(expected_current, content, scope)?;
        let after = self.canonical.text();
        self.binary_write_attribution.record(
            &content_hash(expected_current),
            &content_hash(&after),
            source,
        );
        Ok(packet)
    }

    /// [`Self::apply_binary_authored_replace_scoped`] without a component scope.
    pub fn apply_binary_authored_replace(
        &mut self,
        expected_current: &str,
        content: &str,
        source: &str,
    ) -> Result<BroadcastPacket> {
        self.apply_binary_authored_replace_scoped(expected_current, content, None, source)
    }

    /// Attribute an idempotent binary-authored target that is already the
    /// canonical text.
    ///
    /// A retained binary write can be replayed into the canonical relay before
    /// its CP Effect runs (for example, by a retained editor/document-op
    /// frontier). The Effect then observes its exact target and performs no
    /// CRDT mutation, but its exact `expected_current -> content` derivation is
    /// still the proof a later editor attach needs to adopt that target without
    /// treating the expected cut as unmerged operator text.
    ///
    /// This method records no provenance unless `content` byte-matches the
    /// current canonical. Only binary-owned CP paths may call it, under the
    /// same authority and semantic guards as
    /// [`Self::apply_binary_authored_replace_scoped`].
    pub fn attest_binary_authored_target(
        &mut self,
        expected_current: &str,
        content: &str,
        source: &str,
    ) -> Result<bool> {
        if self.canonical.text() != content {
            anyhow::bail!("binary target attestation refused: target is not canonical");
        }
        let before_hash = content_hash(expected_current);
        let after_hash = content_hash(content);
        if before_hash == after_hash {
            return Ok(false);
        }
        self.binary_write_attribution
            .record(&before_hash, &after_hash, source);
        Ok(true)
    }

    /// The hub's binary-authored write run, for the durable copy.
    pub fn binary_write_attribution(&self) -> &BinaryWriteAttribution {
        &self.binary_write_attribution
    }

    /// Adopt a durable run into a hub with none of its own. A run this hub
    /// already holds is newer, and [`BinaryWriteAttribution::record`] and
    /// [`Self::binary_attributed_ancestors`] both refuse a tip that is not this
    /// canonical, so a stale record can only read as unattributed.
    pub fn seed_binary_write_attribution(&mut self, attribution: BinaryWriteAttribution) {
        if self.binary_write_attribution.tip().is_none() {
            self.binary_write_attribution = attribution;
        }
    }

    /// `#attachauthorattribution`: the canonical generations from which only
    /// recorded binary-authored writes lead to the current canonical, newest
    /// first. A registering editor whose buffer is one of them holds no text
    /// the canonical lacks except what agent-doc's own writes replaced, so
    /// adopting canonical over it loses nothing the operator authored.
    pub fn binary_attributed_ancestors(&self) -> Vec<BinaryAttributedAncestor> {
        let canonical_hash = content_hash(&self.canonical.text());
        self.binary_write_attribution.ancestors_of(&canonical_hash)
    }

    /// Apply a CP-authored document target to the canonical replica using the
    /// minimal changed span, then queue the resulting CRDT delta for every live
    /// editor replica.
    ///
    /// This is the controller→editor direction of the relay. The caller supplies
    /// the `expected_current` text it merged against; if the canonical text has
    /// moved since then, the write is refused so newer editor-buffer changes are
    /// not overwritten by a stale response.
    pub fn apply_canonical_replace(
        &mut self,
        expected_current: &str,
        content: &str,
    ) -> Result<BroadcastPacket> {
        self.apply_canonical_replace_scoped(expected_current, content, None)
    }

    /// [`Self::apply_canonical_replace`] for a CP write that declared which
    /// components it mutates (`#cpwritecomponentscoped`).
    ///
    /// With a scope, the changed regions are not rediscovered from a
    /// whole-document diff: only the scoped component bodies are diffed, so the
    /// write is structurally incapable of emitting an edit for any other
    /// component. A target whose text moved outside its own scope is refused.
    /// When the scope cannot be resolved against both documents — the write is
    /// creating or removing a component rather than editing one — this falls
    /// back to the unscoped path and reports
    /// [`ComponentScopeOutcome::Unresolvable`] so the caller can log it.
    pub fn apply_canonical_replace_scoped(
        &mut self,
        expected_current: &str,
        content: &str,
        scope: Option<&agent_doc_element::ComponentWriteScope>,
    ) -> Result<BroadcastPacket> {
        let current = self.canonical.text();
        if current != expected_current {
            return Err(anyhow!(
                "canonical text changed before CP relay write: expected_len={} current_len={}",
                expected_current.len(),
                current.len()
            ));
        }
        let content_repaired =
            agent_doc_element_queue::repair_generated_id_before_list_marker(content);
        let content = content_repaired.as_ref();
        let before = self.canonical.state_vector();
        let (component_scope, edits) = match scope {
            None => (
                ComponentScopeOutcome::NotRequested,
                minimal_char_span_edits(&current, content)?,
            ),
            Some(scope) => match component_scoped_char_span_edits(&current, content, scope)? {
                Some(edits) => (ComponentScopeOutcome::Enforced, edits),
                None => (
                    ComponentScopeOutcome::Unresolvable,
                    minimal_char_span_edits(&current, content)?,
                ),
            },
        };
        // `#exchangetypingrevert`: one span per changed region, highest offset
        // first, so an untouched component between two changed ones is never
        // tombstoned and a concurrent member insertion inside it survives.
        for (offset, delete_len, insert) in edits {
            self.canonical.apply_local_edit(offset, delete_len, &insert);
        }
        self.sync_live_document_projection(&current, content);
        let update = self.canonical.diff(&before)?;
        let mut targets: Vec<u64> = self
            .members
            .keys()
            .copied()
            .filter(|id| self.is_live(*id))
            .collect();
        targets.sort_unstable();
        let packet = BroadcastPacket {
            origin: self.canonical_id,
            update,
            targets,
            component_isolation_reconciled: false,
            component_isolation_refused_lossy: false,
            component_scope,
        };
        self.enqueue_delivery(&packet);
        for target in &packet.targets {
            self.deliver(*target, &packet.update)?;
        }
        Ok(packet)
    }

    fn enqueue_delivery(&mut self, packet: &BroadcastPacket) {
        if packet.update.is_empty() {
            return;
        }
        let expected_content_hash = content_hash(&self.canonical.text());
        let history_lineage = self.history_lineage.clone();
        for target in &packet.targets {
            let Some(member) = self.members.get_mut(target) else {
                continue;
            };
            member.generation += 1;
            let generation = member.generation;
            // `#pullnoackdeadlock`: only a member that was CAUGHT UP earns a
            // fresh budget. Clearing the streak on every enqueue let a replica
            // that never ACKs anything re-earn the full budget per write, so the
            // barrier was re-imposed for ~25s on each new write instead of
            // staying released — observed 2026-08-09 immediately after 0.35.217,
            // where the same client re-armed at `redeliveries=0` on generation 7
            // while `last_ack_generation` had been stuck at 5.
            if member.pending.is_empty() {
                member.clear_nonconvergence_streaks();
            }
            member.pending.push_back(PendingReplicaUpdate {
                patch_id: format!("crdt:{}:{}:{}", packet.origin, target, generation),
                origin: packet.origin,
                target: *target,
                generation,
                expected_content_hash: expected_content_hash.clone(),
                update: packet.update.clone(),
                history_lineage: history_lineage.clone(),
            });
        }
        // Queueing work for any live member un-converges delivery.
        self.bump_delivery_epoch();
    }

    /// Keep an exact canonical projection visibly unsettled across an editor
    /// replica replacement.
    ///
    /// A newly registered member is already bootstrapped from canonical, so it
    /// does not need another semantic edit. It still needs a hash-qualified
    /// receipt before a controller-authored write may be treated as visible in
    /// the restarted editor. Queueing the canonical encoded state is an
    /// idempotent CRDT update and gives the replacement identity a normal
    /// delivery token that it can ACK after projecting the bootstrap.
    pub fn ensure_canonical_projection_receipt(&mut self, client_id: u64) -> Result<bool> {
        if !self.members.contains_key(&client_id) {
            return Err(anyhow!("replica {client_id} is not registered"));
        }
        // `#editorauth3`: a receipt obligation, not an update fence. Callers
        // that cannot prove the member's lineage fence explicitly through
        // [`Self::require_canonical_projection`].
        self.canonical_projection_required
            .set(&self.ctx, client_id, true);
        let expected_content_hash = content_hash(&self.canonical.text());
        let canonical_state = self.canonical.encode_state();
        let canonical_id = self.canonical_id;
        let history_lineage = self.history_lineage.clone();
        let member = self
            .members
            .get_mut(&client_id)
            .expect("membership checked before canonical projection receipt");
        if member
            .pending
            .back()
            .is_some_and(|update| update.expected_content_hash == expected_content_hash)
        {
            return Ok(false);
        }
        member.generation += 1;
        let generation = member.generation;
        // `#pullnoackdeadlock`: same rule as the fan-out enqueue — only a
        // caught-up member earns a fresh budget.
        if member.pending.is_empty() {
            member.clear_nonconvergence_streaks();
        }
        member.pending.push_back(PendingReplicaUpdate {
            patch_id: format!("crdt-bootstrap:{canonical_id}:{client_id}:{generation}"),
            origin: canonical_id,
            target: client_id,
            generation,
            expected_content_hash,
            update: canonical_state,
            history_lineage,
        });
        self.bump_delivery_epoch();
        Ok(true)
    }

    /// Pull pending supervisor-to-editor updates for `client_id`. Updates remain in
    /// the queue until [`Self::ack_delivery`] confirms the editor applied them.
    pub fn pending_updates(&mut self, client_id: u64) -> Result<Vec<PendingReplicaUpdate>> {
        let member = self
            .members
            .get_mut(&client_id)
            .ok_or_else(|| anyhow!("replica {client_id} is not registered"))?;
        // `#pullnoackdeadlock`: a pull that hands out the same unacked head again
        // is the observable that bounds the barrier. Counting redeliveries — not
        // stamping a clock — keeps this a pure function of the delivery stream,
        // the same shape `#idlerevisionreactive` settled on.
        if !member.pending.is_empty() {
            member.redeliveries_without_ack = member.redeliveries_without_ack.saturating_add(1);
            // `#pullthenstallbarrier`: serving the same bytes is process
            // liveness, not delivery progress. Keep the independent expired-wait
            // streak so a slow/backed-off pull loop cannot erase the evidence on
            // every retry and hold closeout forever. ACK/projection and fresh
            // obligations still clear both streaks through
            // `clear_nonconvergence_streaks`.
        }
        Ok(member.pending.iter().cloned().collect())
    }

    /// `#pullnoackdeadlock`: whether this member still holds the delivery barrier.
    ///
    /// A member with nothing pending has converged. A member whose pending head
    /// has been redelivered past [`MAX_REDELIVERIES_WITHOUT_ACK`] without its ACK
    /// ever advancing is **not converging** and must stop blocking everyone else.
    ///
    /// The update stays queued either way — this only removes the replica from
    /// the barrier, exactly as an offline member already is, so a recovered
    /// editor still receives it.
    ///
    /// `#silentreplicabarrier`: a member that has not even *pulled* across
    /// [`MAX_BARRIER_WAITS_WITHOUT_PROGRESS`] expired convergence waits is not
    /// converging either, and is released on the same terms.
    fn member_holds_delivery_barrier(member: &Member) -> bool {
        !member.pending.is_empty()
            && member.redeliveries_without_ack <= MAX_REDELIVERIES_WITHOUT_ACK
            && member.barrier_waits_without_progress <= MAX_BARRIER_WAITS_WITHOUT_PROGRESS
    }

    /// Charge one expired delivery-convergence wait against every live member
    /// still holding the barrier, and return the ids this charge released.
    ///
    /// `#silentreplicabarrier`: the caller is the bounded await on the
    /// delivery-convergence cell, which returns early on any delivery-epoch
    /// change. Reaching its deadline therefore *is* the observation that the
    /// barrier did not move, which makes this a function of the delivery stream
    /// rather than a wall clock — the same shape `#pullnoackdeadlock` settled on.
    pub fn charge_barrier_wait_without_progress(&mut self) -> Vec<u64> {
        let live_holders: Vec<u64> = self
            .members
            .iter()
            .filter(|(id, member)| {
                self.is_live(**id) && Self::member_holds_delivery_barrier(member)
            })
            .map(|(id, _)| *id)
            .collect();
        let mut released = Vec::new();
        for id in live_holders {
            let Some(member) = self.members.get_mut(&id) else {
                continue;
            };
            member.barrier_waits_without_progress =
                member.barrier_waits_without_progress.saturating_add(1);
            if !Self::member_holds_delivery_barrier(member) {
                released.push(id);
            }
        }
        if !released.is_empty() {
            // Releasing the last holder converges delivery, so waiters must wake.
            self.bump_delivery_epoch();
            released.sort_unstable();
        }
        released
    }

    /// Replicas that are live but have stopped converging (`#pullnoackdeadlock`,
    /// `#silentreplicabarrier`).
    pub fn nonconverging_replicas(&self) -> Vec<u64> {
        let mut ids: Vec<u64> = self
            .members
            .iter()
            .filter(|(id, member)| {
                self.is_live(**id)
                    && !member.pending.is_empty()
                    && !Self::member_holds_delivery_barrier(member)
            })
            .map(|(id, _)| *id)
            .collect();
        ids.sort_unstable();
        ids
    }

    /// Claim the one-shot recovery notification for a live replica whose
    /// pending delivery no longer holds the convergence barrier.
    ///
    /// `#pullthenstallbarrier`: barrier release restores availability, but it is
    /// not a visible-state receipt. Whichever observer proves non-convergence —
    /// a repeated pull or an expired bounded wait — must ask the editor to
    /// rebuild so retained closeout can still earn projection and native-save
    /// proof.
    pub fn claim_nonconverging_recovery(&mut self, client_id: u64) -> Result<bool> {
        let live = self.is_live(client_id);
        let member = self
            .members
            .get_mut(&client_id)
            .ok_or_else(|| anyhow!("replica {client_id} is not registered"))?;
        let recovery_required =
            live && !member.pending.is_empty() && !Self::member_holds_delivery_barrier(member);
        if !recovery_required || member.nonconvergence_recovery_signaled {
            return Ok(false);
        }
        if !member.nonconvergence_recovery_retry.ready() {
            return Ok(false);
        }
        member.nonconvergence_recovery_signaled = true;
        Ok(true)
    }

    /// Re-arm a claimed recovery whose signal never reached the endpoint
    /// (`#netadv3` F10).
    ///
    /// [`Self::claim_nonconverging_recovery`] latches on the CLAIM, before the
    /// send. When the send then yields a retryable disposition (no live
    /// registration, a generation mismatch, a delivery failure) or an error,
    /// nothing was learned about the endpoint, and the latch used to stay set
    /// until an ACK that a refusing replica never sends: the refusal the drop
    /// edge needs was never asked for again, and the replica vetoed the
    /// visible-delivery receipt forever. This clears the latch behind an
    /// observation backoff, so a later pull or expired wait re-sends it.
    ///
    /// Returns `false` when the member is gone, no longer needs recovery, or
    /// was never claimed: an ACK or a fresh obligation already reset it.
    pub fn rearm_nonconverging_recovery(&mut self, client_id: u64) -> bool {
        let live = self.is_live(client_id);
        let Some(member) = self.members.get_mut(&client_id) else {
            return false;
        };
        let recovery_required =
            live && !member.pending.is_empty() && !Self::member_holds_delivery_barrier(member);
        if !recovery_required || !member.nonconvergence_recovery_signaled {
            return false;
        }
        member.nonconvergence_recovery_signaled = false;
        member.nonconvergence_recovery_retry.rearm();
        true
    }

    /// Drop a live replica from the delivery cut after its endpoint ANSWERED
    /// and definitively refused to serve this document.
    ///
    /// `#refusedreceiptveto`: barrier release restores availability but leaves
    /// `pending` untouched, so [`Self::visible_delivery_projected`] stays false.
    /// Nothing decrements the streaks (only an ACK or a fresh obligation on an
    /// empty queue does), nothing drains `pending` (only an ACK does), and the
    /// one-shot [`Self::claim_nonconverging_recovery`] does not retry. So a
    /// replica whose endpoint refuses the rebuild vetoes the visible-delivery
    /// receipt forever: the native-save gate never opens, disk never receives
    /// the canonical cut, the retained write never settles, and preflight
    /// refuses every later cycle. Observed 2026-09-28 on
    /// `tasks/agent-doc/agent-doc-bugs.md` — 38 minutes of `replica_pull` at
    /// ~4/s against a frozen authority hash after one
    /// `reregister=definitively_refused_by_all:1`.
    ///
    /// A definitive refusal is proof the endpoint no longer serves this
    /// document — the same proof `formal/tla/EditorReplicaStrand.tla` uses to
    /// demote a stale attachment latch on the read side.
    /// `formal/tla/VisibleDeliveryReceipt.tla` checks the write-side dual, and
    /// its wedge configuration proves this edge is what removes the deadlock.
    ///
    /// This is [`Self::disconnect`], not [`Self::deregister`]: the member's own
    /// replica state survives, so a genuine reconnect still performs the
    /// bidirectional state-vector catch-up. Nothing authoritative is lost — the
    /// pending queue holds updates flowing canonical → member, which is content
    /// the member is MISSING, never content only it holds.
    ///
    /// Refuses a member that still holds the barrier: a replica inside its
    /// budget is still converging and must never be preempted, exactly as the
    /// read side consults a refusal only after the retry budget is spent.
    ///
    /// `#retainedprojectionclobber`: never a quarantined member. Its refusal is
    /// the editor protecting operator text this canonical lacks; dropping it
    /// would turn that text invisible to every convergence reader. It stays in
    /// the cut until it rolls its buffer forward onto canonical or the
    /// retained-persistence path reports the terminal state to the operator.
    pub fn drop_definitively_refused_replica(&mut self, client_id: u64) -> bool {
        let Some(member) = self.members.get(&client_id) else {
            return false;
        };
        if !self.is_live(client_id)
            || member.pending.is_empty()
            || Self::member_holds_delivery_barrier(member)
            || self.member_quarantined_awaiting_projection(client_id, member)
        {
            return false;
        }
        self.disconnect(client_id)
    }

    /// ACK one delivered update. Returns `Ok(false)` when the ACK is stale or
    /// unknown; this is non-fatal because editors may retry idempotent deliveries.
    pub fn ack_delivery(
        &mut self,
        client_id: u64,
        patch_id: &str,
        generation: u64,
    ) -> Result<bool> {
        self.ack_delivery_with_content_hash(client_id, patch_id, generation, None)
    }

    /// ACK one delivery only after the editor proves its applied visible text.
    ///
    /// `None` retains wire compatibility with older editor plugins during an
    /// install handoff. Current plugins send a hash; a mismatch keeps the update
    /// pending and schedules a replace-capable rebootstrap instead of allowing a
    /// divergent unsaved editor buffer to race a disk materialization.
    pub fn ack_delivery_with_content_hash(
        &mut self,
        client_id: u64,
        patch_id: &str,
        generation: u64,
        applied_content_hash: Option<&str>,
    ) -> Result<bool> {
        // The shared per-revision snapshot memoizes its hash, so every receipt
        // for one canonical revision copies and hashes the text at most once.
        let canonical_snapshot = self.canonical.text_snapshot();
        let canonical_content_hash = canonical_snapshot.content_hash();
        let member = self
            .members
            .get_mut(&client_id)
            .ok_or_else(|| anyhow!("replica {client_id} is not registered"))?;
        let Some(pos) = member
            .pending
            .iter()
            .position(|update| update.patch_id == patch_id && update.generation == generation)
        else {
            // A cumulative ACK may already have drained this exact or an older
            // generation. Plugins still ACK every item returned by one pull,
            // so those remaining receipts must be idempotent.
            return Ok(generation <= member.last_ack_generation);
        };
        if let Some(applied_content_hash) = applied_content_hash {
            // A coalescing editor may apply several queued generations as one
            // visible target. Its final hash is a cumulative receipt: matching a
            // later pending target proves every older delivery through that
            // target is represented, so advance the whole prefix atomically.
            let matched_pos = member
                .pending
                .iter()
                .rposition(|update| update.expected_content_hash == applied_content_hash)
                .or_else(|| {
                    // A peer may apply this remote delivery after making a
                    // concurrent local edit. Its visible text is then causally
                    // ahead of the delivery's historical target, so no pending
                    // generation has that exact hash. Matching the relay's
                    // current canonical hash is still an exact convergence
                    // proof and cumulatively ACKs every queued remote delivery.
                    (applied_content_hash == canonical_content_hash)
                        .then(|| member.pending.len().saturating_sub(1))
                });
            let Some(matched_pos) = matched_pos else {
                self.pending_rebootstrap.insert(client_id);
                return Ok(false);
            };
            if matched_pos < pos {
                self.pending_rebootstrap.insert(client_id);
                return Ok(false);
            }
            let acknowledged_projection = member
                .pending
                .range(..=matched_pos)
                .any(|update| update.patch_id.starts_with("crdt-bootstrap:"));
            let acknowledged_generation = member.pending[matched_pos].generation;
            member.pending.drain(..=matched_pos);
            member.last_ack_generation = member.last_ack_generation.max(acknowledged_generation);
            // `#pullnoackdeadlock`: forward progress clears the redelivery streak.
            member.clear_nonconvergence_streaks();
            self.pending_rebootstrap.remove(&client_id);
            if acknowledged_projection {
                self.clear_canonical_projection_obligation(client_id);
            }
            // Draining an ACKed run can be the write that converges delivery.
            self.bump_delivery_epoch();
            return Ok(true);
        }
        let acknowledged_projection = member
            .pending
            .remove(pos)
            .is_some_and(|update| update.patch_id.starts_with("crdt-bootstrap:"));
        member.last_ack_generation = member.last_ack_generation.max(generation);
        member.clear_nonconvergence_streaks();
        if acknowledged_projection {
            self.clear_canonical_projection_obligation(client_id);
        }
        self.bump_delivery_epoch();
        Ok(true)
    }

    /// Project one editor's complete visible document observation into its
    /// delivery frontier.
    ///
    /// Unlike the legacy per-update ACK protocol, the editor does not retain
    /// transport tokens or replay receipts. Its ordinary full-buffer state
    /// observation is a Source. Matching a queued target (or the causally newer
    /// controller canonical) proves the whole represented prefix and advances
    /// the delivery projection cumulatively.
    pub fn observe_delivery_projection(
        &mut self,
        client_id: u64,
        visible_content_hash: &str,
    ) -> Result<bool> {
        // The shared per-revision snapshot memoizes its hash, so every receipt
        // for one canonical revision copies and hashes the text at most once.
        let canonical_snapshot = self.canonical.text_snapshot();
        let canonical_content_hash = canonical_snapshot.content_hash();
        let member = self
            .members
            .get_mut(&client_id)
            .ok_or_else(|| anyhow!("replica {client_id} is not registered"))?;
        if member.pending.is_empty() {
            let projected = visible_content_hash == canonical_content_hash;
            if projected {
                member.catch_up_observed_replica(client_id)?;
                self.settle_requested_epoch_compaction()?;
            }
            return Ok(projected);
        }
        let matched_pos = member
            .pending
            .iter()
            .rposition(|update| update.expected_content_hash == visible_content_hash)
            .or_else(|| {
                (visible_content_hash == canonical_content_hash)
                    .then(|| member.pending.len().saturating_sub(1))
            });
        let Some(matched_pos) = matched_pos else {
            self.pending_rebootstrap.insert(client_id);
            return Ok(false);
        };
        let acknowledged_projection = member
            .pending
            .range(..=matched_pos)
            .any(|update| update.patch_id.starts_with("crdt-bootstrap:"));
        let projected_generation = member.pending[matched_pos].generation;
        let acknowledged_updates: Vec<Vec<u8>> = member
            .pending
            .range(..=matched_pos)
            .map(|pending| pending.update.clone())
            .collect();
        for update in acknowledged_updates {
            member.observed_replica.apply_update(&update)?;
        }
        member.pending.drain(..=matched_pos);
        member.last_ack_generation = member.last_ack_generation.max(projected_generation);
        member.clear_nonconvergence_streaks();
        self.pending_rebootstrap.remove(&client_id);
        if acknowledged_projection {
            self.clear_canonical_projection_obligation(client_id);
        }
        self.bump_delivery_epoch();
        self.settle_requested_epoch_compaction()?;
        Ok(true)
    }

    /// `#lazily-hot-path` Theme A — convergence together with the version of the
    /// inputs it was folded from.
    ///
    /// Consumers that today re-run an expensive check on a timer (compact's
    /// commit-observe and CRDT-merge retries) can instead hold the previous witness
    /// and skip the work while `version` is unchanged: equal versions mean no member,
    /// queue, or liveness write has happened, so re-folding cannot yield a new answer.
    pub fn delivery_convergence_witness(&self) -> DeliveryConvergenceWitness {
        DeliveryConvergenceWitness {
            version: self.ctx.get(&self.delivery_epoch),
            converged: self.delivery_converged(),
        }
    }

    /// Clone the blocking adapter for the delivery-convergence cell.
    ///
    /// The clone is independent of the hub mutex, so a waiter never holds the
    /// hub while the editor/controller path publishes the transition it needs.
    pub fn delivery_convergence_subscription(&self) -> DeliveryConvergenceSubscription {
        self.delivery_subscription.clone()
    }

    /// True when every currently-live editor has ACKed all queued fan-out updates.
    /// Disconnected editors are excluded from this live convergence cut.
    ///
    /// `#retainedprojectionclobber`: a live member whose updates are
    /// quarantined ([`Self::replica_updates_fenced`]) while it still owes the
    /// canonical projection never counts as converged, whatever its
    /// non-convergence budget says. Its buffer holds text this canonical has
    /// refused, so releasing it for availability would report
    /// `delivery_converged=true` for a cut that silently lacks operator text.
    /// On 2026-10-27 `tasks/software/lazily.md` reported exactly that for an
    /// hour while the editor's typing was quarantined, and the closeout
    /// committed the canonical without it.
    pub fn delivery_converged(&self) -> bool {
        self.members
            .iter()
            .filter(|(id, _)| self.is_live(**id))
            .all(|(id, member)| {
                !Self::member_holds_delivery_barrier(member)
                    && !self.member_quarantined_awaiting_projection(*id, member)
            })
    }

    /// `#retainedprojectionclobber`: a live member whose incremental updates
    /// are quarantined and which has not yet received the canonical projection
    /// that would release them.
    fn member_quarantined_awaiting_projection(&self, client_id: u64, member: &Member) -> bool {
        !member.pending.is_empty() && self.replica_updates_fenced(client_id)
    }

    /// `#retainedprojectionclobber`: live members whose updates are quarantined
    /// while they still owe the canonical projection, sorted. Every reader that
    /// reports a converged/undiverged cut consults this.
    pub fn quarantined_live_replicas(&self) -> Vec<u64> {
        let mut ids: Vec<u64> = self
            .members
            .iter()
            .filter(|(id, member)| {
                self.is_live(**id) && self.member_quarantined_awaiting_projection(**id, member)
            })
            .map(|(id, _)| *id)
            .collect();
        ids.sort_unstable();
        ids
    }

    /// True only when every currently-live editor has visibly projected every
    /// queued canonical update.
    ///
    /// This is deliberately stricter than [`Self::delivery_converged`]. The
    /// latter is an admission/liveness policy: after a bounded non-convergence
    /// budget it stops one broken replica from blocking unrelated work. That
    /// availability release is not a receipt and must never authorize a native
    /// save or retained closeout.
    pub fn visible_delivery_projected(&self) -> bool {
        self.members
            .iter()
            .filter(|(id, _)| self.is_live(**id))
            .all(|(_, member)| member.pending.is_empty())
    }

    pub fn delivery_snapshot(&self) -> Vec<ReplicaDeliverySnapshot> {
        let mut snapshot = self
            .members
            .iter()
            .map(|(client_id, member)| ReplicaDeliverySnapshot {
                client_id: *client_id,
                live: self.is_live(*client_id),
                pending_updates: member.pending.len(),
                current_generation: member.generation,
                last_ack_generation: member.last_ack_generation,
                redeliveries_without_ack: member.redeliveries_without_ack,
                holds_delivery_barrier: Self::member_holds_delivery_barrier(member),
            })
            .collect::<Vec<_>>();
        snapshot.sort_by_key(|entry| entry.client_id);
        snapshot
    }

    /// The currently-live member replicas (the consistent-cut set for the commit
    /// barrier — offline members are excluded so a slow editor cannot deadlock).
    fn live_editors(&self) -> Vec<&ReplicaState> {
        self.members
            .iter()
            .filter(|(id, _)| self.is_live(**id))
            .map(|(_, m)| &m.replica)
            .collect()
    }

    /// Drive the **commit barrier**: flush every CURRENTLY-LIVE editor's ops into
    /// the canonical replica and confirm a consistent cut. Offline / disconnected
    /// members are excluded — the barrier is a checkpoint of the live replicas,
    /// never a global lock that blocks on a slow editor. After `Ok(true)` a
    /// snapshot of the canonical replica ([`Self::projection_bytes`]) is safe to
    /// write to git.
    pub fn commit_barrier(&self) -> Result<bool> {
        if self.retained_replica_reseed_pending() {
            return Ok(false);
        }
        // The barrier runs on every controller
        // current-text read. It used to copy the whole canonical twice per read
        // to feed the live projection, even with that projection disabled and
        // the flush a no-op. Shared snapshots cost a reference count, and an
        // unchanged revision skips the projection update outright.
        let before = self
            .live_document_projection
            .is_some()
            .then(|| self.canonical.text_snapshot());
        let settled = flush_to_commit_barrier(&self.canonical, &self.live_editors())?;
        if let Some(before) = before
            && before.revision() != self.canonical.text_revision()
        {
            let after = self.canonical.text_snapshot();
            self.sync_live_document_projection(&before, &after);
        }
        // `#componentownclose`: a canonical whose markers a live edit broke is
        // never a committable cut, however settled the replicas are.
        if self.component_structure_fenced
            && element::component_parse_failure(&self.canonical.text_snapshot()).is_some()
        {
            return Ok(false);
        }
        Ok(settled)
    }

    /// Whether the canonical replica is already a consistent cut of the live
    /// editors (no flush) — the non-mutating barrier probe.
    pub fn commit_barrier_ready(&self) -> Result<bool> {
        if self.retained_replica_reseed_pending() {
            return Ok(false);
        }
        if self.component_structure_fenced
            && element::component_parse_failure(&self.canonical.text_snapshot()).is_some()
        {
            return Ok(false);
        }
        commit_barrier_ready(&self.canonical, &self.live_editors())
    }

    /// The commit barrier gated by CRDT authority. Under
    /// [`CrdtAuthority::MultiReplica`] it runs the live-replica barrier; under
    /// [`CrdtAuthority::GitAuthoritative`] there are no live editor replicas to
    /// flush (git is the source of truth) so it is trivially satisfied and the
    /// canonical replica is left untouched.
    pub fn commit_barrier_under_authority(&self, authority: CrdtAuthority) -> Result<bool> {
        if authority.editor_attached() {
            self.commit_barrier()
        } else {
            Ok(true)
        }
    }

    // --- Awareness / presence (ephemeral; not document CRDT) -----------------

    /// Set this hub's view of a client's local awareness (cursor / selection).
    /// Ephemeral: not part of the document CRDT, never persisted, never committed.
    pub fn set_awareness(&mut self, client_id: u64, state: AwarenessState) {
        self.awareness.set_local(client_id, state);
    }

    /// A snapshot of all live presence states (the awareness broadcast payload).
    pub fn awareness_snapshot(&self) -> Vec<(u64, AwarenessState)> {
        self.awareness.broadcast()
    }

    /// Read-only access to the awareness channel.
    pub fn awareness(&self) -> &AwarenessChannel {
        &self.awareness
    }

    // --- Disk demotion (plan phase 6) ----------------------------------------

    /// The write-through durable **recovery projection** bytes for the canonical
    /// replica — what the supervisor flushes to the durable CRDT projection.
    /// This is a projection of the live authority, NOT the coordination medium:
    /// it exists only so a restart can recover ([`Self::recover_from_projection`]).
    pub fn projection_bytes(&self) -> Vec<u8> {
        self.canonical.encode_state()
    }

    /// Reconcile a (possibly stale) disk projection against the live canonical
    /// replica, enforcing **in-memory-wins** (plan phase 6). Applying a stale disk
    /// projection to the live replica is idempotent — the disk holds a subset of
    /// the ops the live replica already has — so the live text is never regressed.
    /// Returns whether the canonical text changed (true only if the disk held ops
    /// the live replica had genuinely lost, e.g. a crash gap).
    pub fn reconcile_disk_projection(&self, projection: &[u8]) -> Result<bool> {
        let before = self.canonical.text();
        self.canonical.apply_update(projection)?;
        let after = self.canonical.text();
        self.sync_live_document_projection(&before, &after);
        Ok(after != before)
    }

    // --- Out-of-band baseline reconcile (`#staleinmem`) -----------------------

    /// Record the document text this hub just committed to disk, so a later
    /// out-of-band disk correction is detectable at the next commit barrier
    /// ([`Self::reconcile_canonical_against_baseline`]). Called after a successful
    /// git commit. This is the in-memory-wins path's only notion of "what we last
    /// authored on disk".
    pub fn record_committed_baseline(&mut self, committed: &str) {
        self.last_committed_state_vector =
            (self.canonical.text() == committed).then(|| self.canonical.state_vector());
        self.last_committed_text = Some(committed.to_string());
    }

    /// Reconcile the canonical replica against the current on-disk baseline,
    /// rebuilding it when the document was corrected **out of band** since this
    /// hub last committed (`#staleinmem`).
    ///
    /// The disk-demotion contract ([`Self::reconcile_disk_projection`]) is
    /// *additive*: it can only fold in ops the live replica lost (a crash gap), so
    /// a correction that *removes* content — a `git checkout HEAD` /
    /// `reset --from-current` recovery that drops a corrupt response block — can
    /// never displace the stale canonical ops. The stale canonical then re-commits
    /// the discarded content on every cycle ("`git checkout HEAD` won't hold"), and
    /// only a supervisor restart (which clears the process-global hub registry)
    /// recovers it. This is the live-session analogue of orchestration's
    /// headless `snapshot::crdt_merge_base_state` projection-mismatch rebuild.
    ///
    /// Rebuild fires only when ALL hold:
    /// - a commit baseline has been recorded (we have something to compare), AND
    /// - `on_disk` differs from that recorded baseline (the document changed since
    ///   our last commit and we did not author it — a hub-authored change advances
    ///   `last_committed_text`), AND
    /// - `on_disk` differs from the canonical's current text (the canonical does
    ///   not already reflect the correction).
    ///
    /// On rebuild the canonical replica is reseeded from `on_disk` and every member
    /// mirror is reseeded from it, so a stale editor mirror cannot re-introduce the
    /// discarded ops at the next flush. Returns whether a rebuild happened.
    pub fn reconcile_canonical_against_baseline(&mut self, on_disk: &str) -> Result<bool> {
        Ok(self
            .reconcile_canonical_against_baseline_keeping_prior(on_disk)?
            .is_some())
    }

    /// [`Self::reconcile_canonical_against_baseline`], returning the canonical
    /// text the rebuild replaced (`None` when nothing was rebuilt), so a caller
    /// can judge the adopted disk text against the last valid revision
    /// (`#componentownclose`) without a second materialization.
    pub fn reconcile_canonical_against_baseline_keeping_prior(
        &mut self,
        on_disk: &str,
    ) -> Result<Option<String>> {
        let last = match self.last_committed_text.as_deref() {
            Some(t) => t.to_string(),
            // No baseline yet (a hub allocated mid-session before any commit was
            // recorded). Adopt the current disk as the baseline WITHOUT rebuilding,
            // so a later out-of-band correction / compaction is detectable — this
            // is the seam that makes the guard engage even when a compact lands
            // before this document's first finalize.
            None => {
                self.last_committed_text = Some(on_disk.to_string());
                self.last_committed_state_vector = None;
                return Ok(None);
            }
        };
        if on_disk == last {
            // Disk is unchanged since our last commit → nothing out of band.
            return Ok(None);
        }
        if on_disk == self.canonical.text() {
            // The canonical already agrees with the corrected disk; no rebuild
            // needed, just advance the recorded baseline so we do not re-detect it.
            self.last_committed_text = Some(on_disk.to_string());
            self.last_committed_state_vector = Some(self.canonical.state_vector());
            return Ok(None);
        }
        // Out-of-band correction: rebuild the canonical from the corrected baseline.
        let before_text = self.canonical.text();
        let fresh = ReplicaState::new(self.canonical_id);
        if !on_disk.is_empty() {
            fresh.apply_local_edit(0, 0, on_disk);
        }
        let bootstrap = fresh.encode_state();
        self.canonical = fresh;
        self.sync_live_document_projection(&before_text, on_disk);
        self.begin_rebuilt_history();
        let ids: Vec<u64> = self.members.keys().copied().collect();
        for id in ids {
            let replica = ReplicaState::from_encoded(id, &bootstrap)?;
            let observed_replica = ReplicaState::from_encoded(id, &bootstrap)?;
            if let Some(member) = self.members.get_mut(&id) {
                member.replica = replica;
                member.observed_replica = observed_replica;
            }
        }
        self.last_committed_text = Some(on_disk.to_string());
        self.last_committed_state_vector = Some(self.canonical.state_vector());
        // `#componentownclose`: an out-of-band disk repair (e.g. the
        // diagnostic's `git show HEAD:` restore) is adopted like an editor
        // repair, so a canonical that parses again drops the fence.
        self.release_repaired_component_structure_fence();
        Ok(Some(before_text))
    }

    /// Force the canonical (and every member replica) to `text`, unconditionally,
    /// and record it as the committed baseline.
    ///
    /// Unlike [`Self::reconcile_canonical_against_baseline`] this does NOT depend on
    /// a prior `last_committed_text` baseline and never defers: the caller asserts
    /// `text` is the authoritative document content. The single caller is the
    /// authoritative-compaction commit (`#jb-compact-commit-stale-relay-canonical`),
    /// which already archived the `### Re:` turns the compaction dropped. Adopting
    /// the compacted content into the lazily canonical is what makes a subsequent
    /// same-process read (`try_resolve_current_document_content` during the commit)
    /// resolve the compacted content instead of the frozen pre-compact canonical a
    /// phantom stale lease (`live_editors == 0` yet the reactive open-docs
    /// projection still reports the editor open) would otherwise keep serving.
    ///
    /// Returns whether the canonical changed. Live members are flagged for a
    /// replace-capable re-bootstrap because a compaction deletion cannot be
    /// expressed as an additive delta.
    pub fn adopt_authoritative_text(&mut self, text: &str) -> Result<bool> {
        let before_text = self.canonical.text();
        if before_text == text {
            self.last_committed_text = Some(text.to_string());
            self.last_committed_state_vector = Some(self.canonical.state_vector());
            return Ok(false);
        }
        self.rebuild_authoritative_epoch(&before_text, text)?;
        Ok(true)
    }

    /// Fence a stable canonical snapshot into a fresh CRDT lineage.
    ///
    /// Compact Exchange calls this only after every live replica has proved the
    /// same visible content hash. Unlike [`Self::adopt_authoritative_text`], an
    /// equal text value is the reason to rebuild: the fresh snapshot discards
    /// pre-compaction insert/delete history, rotates the lineage so older durable
    /// deltas are quarantined, and queues every live member for replace-capable
    /// re-bootstrap.
    ///
    /// The committed baseline does not move: rewriting the history of a text
    /// does not save it. An automatic compaction runs over unsaved editor text,
    /// and recording that as committed let the hub be evicted as clean and
    /// reseeded from the older disk revision (`#q-2ee6b28990cc`).
    pub fn compact_authoritative_epoch(&mut self, expected_text: &str) -> Result<()> {
        let before_text = self.canonical.text();
        if before_text != expected_text {
            return Err(anyhow!(
                "cannot compact CRDT epoch across a moving canonical (expected {} bytes, found {} bytes)",
                expected_text.len(),
                before_text.len(),
            ));
        }
        self.rebuild_component_isolated_epoch(&before_text, expected_text)?;
        self.compact_epoch_requested = false;
        self.automatic_history_compaction_requested = false;
        Ok(())
    }

    /// Rotate an oversized, fully visible CRDT history into a fresh epoch.
    ///
    /// A queued delivery means at least one live editor has not proved the
    /// current text. The oversized observation is retained on the same epoch
    /// fence used by Compact Exchange, and the final matching visible projection
    /// settles it without requiring another editor update (#345).
    pub fn compact_oversized_history(&mut self) -> Result<Option<AutomaticHistoryCompaction>> {
        let text_bytes = self.canonical.text_snapshot().as_str().len();
        let limit_bytes = automatic_history_compaction_limit(text_bytes);
        self.compact_oversized_history_with_limit(limit_bytes)
    }

    fn compact_oversized_history_with_limit(
        &mut self,
        limit_bytes: usize,
    ) -> Result<Option<AutomaticHistoryCompaction>> {
        // A history well under the budget answers from
        // the replica's scaled size sample instead of a full encode per update.
        if !self.canonical.encoded_state_len_exceeds(limit_bytes) {
            return Ok(None);
        }
        let text = self.canonical.text();
        let text_bytes = text.len();
        let before_bytes = self.canonical.encoded_state_len();
        if before_bytes <= limit_bytes {
            return Ok(None);
        }
        self.compact_epoch_requested = true;
        self.automatic_history_compaction_requested = true;
        if !self.visible_delivery_projected() {
            return Ok(None);
        }
        self.compact_authoritative_epoch(&text)?;
        Ok(Some(AutomaticHistoryCompaction {
            before_bytes,
            after_bytes: self.canonical.encoded_state_len(),
            text_bytes,
            limit_bytes,
        }))
    }

    /// Retain or immediately settle a Compact Exchange epoch fence.
    ///
    /// Returns `true` when the lineage was rebuilt now. If a live member still
    /// owes a visible projection, the request stays in the retained canonical
    /// projection and the final matching observation settles it.
    ///
    /// The caller has proved that the disk holds the current canonical text, so
    /// that text is the committed baseline. Text typed before a retained
    /// request settles is not (`#q-2ee6b28990cc`).
    pub fn request_authoritative_epoch_compaction(&mut self) -> Result<bool> {
        self.last_committed_text = Some(self.canonical.text());
        self.last_committed_state_vector = Some(self.canonical.state_vector());
        self.compact_epoch_requested = true;
        self.settle_requested_epoch_compaction()
    }

    pub fn compact_epoch_requested(&self) -> bool {
        self.compact_epoch_requested
    }

    pub fn automatic_history_compaction_requested(&self) -> bool {
        self.automatic_history_compaction_requested
    }

    fn settle_requested_epoch_compaction(&mut self) -> Result<bool> {
        if !self.compact_epoch_requested || !self.visible_delivery_projected() {
            return Ok(false);
        }
        let text = self.canonical.text();
        self.compact_authoritative_epoch(&text)?;
        Ok(true)
    }

    fn rebuild_authoritative_epoch(&mut self, before_text: &str, text: &str) -> Result<()> {
        self.rebuild_component_isolated_epoch(before_text, text)?;
        self.last_committed_text = Some(text.to_string());
        self.last_committed_state_vector = Some(self.canonical.state_vector());
        Ok(())
    }

    /// Replace the additive whole-text lineage with a component-isolated visible
    /// result without claiming that result has already crossed the commit
    /// boundary. Every old-lineage delivery is discarded and each live editor is
    /// queued for the existing replace-capable re-bootstrap path.
    fn rebuild_component_isolated_epoch(&mut self, before_text: &str, text: &str) -> Result<()> {
        let fresh = ReplicaState::new(self.canonical_id);
        if !text.is_empty() {
            fresh.apply_local_edit(0, 0, text);
        }
        let bootstrap = fresh.encode_state();
        self.canonical = fresh;
        self.sync_live_document_projection(before_text, text);
        self.begin_rebuilt_history();
        let ids: Vec<u64> = self.members.keys().copied().collect();
        for id in ids {
            let replica = ReplicaState::from_encoded(id, &bootstrap)?;
            let observed_replica = ReplicaState::from_encoded(id, &bootstrap)?;
            if let Some(member) = self.members.get_mut(&id) {
                member.replica = replica;
                member.observed_replica = observed_replica;
                member.pending.clear();
                member.last_ack_generation = member.generation;
                member.clear_nonconvergence_streaks();
            }
        }
        let live: Vec<u64> = self
            .members
            .keys()
            .copied()
            .filter(|id| self.is_live(*id))
            .collect();
        self.pending_rebootstrap.extend(live);
        self.last_committed_state_vector = self
            .last_committed_text
            .as_ref()
            .filter(|committed| committed.as_str() == text)
            .map(|_| self.canonical.state_vector());
        self.bump_delivery_epoch();
        Ok(())
    }

    /// Route a settled out-of-band disk change into the hub — the CP-replica
    /// entry point the controller watcher calls when the document file changed on
    /// disk (a `git` operation, an external editor, another process). Composes the
    /// existing in-memory-wins reconcile primitives and reports how the change
    /// relates to the live canonical replica so the caller knows what still needs
    /// to reach the editor buffers.
    ///
    /// - Canonical already reflects the disk text → [`DiskChangeOutcome::AlreadyReconciled`]
    ///   (goal 5: the editor already has it, reconcile is a no-op).
    /// - Out-of-band correction the additive delta cannot express → the canonical
    ///   is rebuilt from disk and [`DiskChangeOutcome::RebuiltFromDisk`] reports how
    ///   many live editors still need a replace-capable re-bootstrap (Phase D2).
    /// - No commit baseline yet → [`DiskChangeOutcome::BaselineDeferred`].
    ///
    /// Idempotent: applying the same disk text twice yields `AlreadyReconciled` the
    /// second time (the first rebuild made canonical agree with disk).
    pub fn apply_disk_change(&mut self, on_disk: &str) -> Result<DiskChangeOutcome> {
        if self.canonical_text() == on_disk {
            return Ok(DiskChangeOutcome::AlreadyReconciled);
        }
        let rebuilt = self.reconcile_canonical_against_baseline(on_disk)?;
        if rebuilt {
            // D2: an additive delta cannot express the out-of-band removal, so flag
            // every live editor for a replace-capable re-bootstrap of its buffer.
            let live: Vec<u64> = self
                .members
                .keys()
                .copied()
                .filter(|id| self.is_live(*id))
                .collect();
            self.pending_rebootstrap.extend(live);
            Ok(DiskChangeOutcome::RebuiltFromDisk {
                live_members: self.live_count(),
            })
        } else if self.canonical_text() == on_disk {
            Ok(DiskChangeOutcome::AlreadyReconciled)
        } else {
            Ok(DiskChangeOutcome::BaselineDeferred)
        }
    }

    /// Live editors that need a replace-capable re-bootstrap after an out-of-band
    /// deletion (D2). Sorted for deterministic delivery order.
    pub fn pending_rebootstrap_members(&self) -> Vec<u64> {
        let mut ids: Vec<u64> = self.pending_rebootstrap.iter().copied().collect();
        ids.sort_unstable();
        ids
    }

    /// The corrected canonical text an editor flagged by
    /// [`Self::pending_rebootstrap_members`] must REPLACE its buffer with (not
    /// CRDT-merge — the whole point of D2 is that the deletion is not expressible
    /// as an additive delta).
    pub fn rebootstrap_text(&self) -> String {
        self.canonical.text()
    }

    /// Clear the re-bootstrap flag for `client_id` once its editor has applied the
    /// replace. Returns whether a flag was pending.
    pub fn clear_rebootstrap(&mut self, client_id: u64) -> bool {
        self.pending_rebootstrap.remove(&client_id)
    }

    /// The text this hub last recorded as committed to disk (test introspection).
    #[cfg(test)]
    pub fn last_committed_text_for_test(&self) -> Option<&str> {
        self.last_committed_text.as_deref()
    }
}

/// One replica's ephemeral presence: cursor / selection / a display name. NONE of
/// this is part of the document CRDT — it is never persisted to the recovery state and never
/// committed to git.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AwarenessState {
    /// Caret offset (UTF-16 / char offset, convention is the binding's), if any.
    pub cursor: Option<u32>,
    /// Selection range `(anchor, head)`, if any.
    pub selection: Option<(u32, u32)>,
    /// Display name / user label, if any.
    pub user: Option<String>,
}

/// The ephemeral awareness/presence channel — a SEPARATE in-memory structure from
/// the document CRDT (the Yjs "awareness" protocol shape). Presence is keyed by
/// client-id, broadcast to peers, and **expired on deregister**. It is explicitly
/// not persisted and not committed.
#[derive(Default)]
pub struct AwarenessChannel {
    /// lazily's explicitly-ephemeral, last-writer-per-peer compute core. The
    /// channel drives eviction from editor membership and is therefore never
    /// eligible for the durable document outbox.
    presence: EphemeralMapCore<u64, AwarenessState>,
}

impl AwarenessChannel {
    /// A fresh empty channel.
    pub fn new() -> Self {
        Self {
            presence: EphemeralMapCore::new(),
        }
    }

    /// Set the local awareness for `client_id` (overwrites any prior state).
    pub fn set_local(&mut self, client_id: u64, state: AwarenessState) {
        self.presence.set(client_id, state, 0, u64::MAX);
    }

    /// The current presence for `client_id`, if any.
    pub fn get(&self, client_id: u64) -> Option<AwarenessState> {
        self.presence.get(&client_id, 0)
    }

    /// A deterministic (client-id-ordered) snapshot of all presence — the payload
    /// a hub broadcasts to peers.
    pub fn broadcast(&self) -> Vec<(u64, AwarenessState)> {
        self.presence.present(0).into_iter().collect()
    }

    /// Expire / remove a client's presence (called on deregister / disconnect).
    pub fn remove(&mut self, client_id: u64) -> bool {
        let existed = self.presence.get(&client_id, 0).is_some();
        self.presence.evict(&client_id);
        existed
    }

    /// The number of clients with live presence.
    pub fn len(&self) -> usize {
        self.presence.present(0).len()
    }

    /// Whether any presence is tracked.
    pub fn is_empty(&self) -> bool {
        self.presence.present(0).is_empty()
    }
}

/// Deterministically mint a stable, unique-by-construction CRDT peer id from a
/// stable string identity (an editor process identity, e.g. `"intellij:<pid>"`).
///
/// The same identity always yields the same id (stable across reconnects); two
/// distinct identities collide only on a hash collision in the legacy 53-bit
/// compatibility space. The mask preserves already-persisted peer identities. Callers must still
/// [`RelayHub::validate_unique`] before registering (collision = corruption per
/// the plan, surfaced as a hard error rather than silently shared state).
pub fn mint_client_id(identity: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    // Domain-separate from accidental raw-u64 reuse.
    "agent-doc-replica\0".hash(&mut hasher);
    identity.hash(&mut hasher);
    identity.len().hash(&mut hasher);
    // Preserve the legacy 53-bit peer-id space so persisted identities stay stable.
    const CLIENT_ID_MASK: u64 = (1u64 << 53) - 1;
    hasher.finish() & CLIENT_ID_MASK
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_doc_merge::crdt_sync::ReplicaState;

    /// Ceiling for the observed-mirror catch-up and encode cache: a steady
    /// stream of editor updates, each followed by the editor's visible
    /// projection and the controller's per-RPC state probes, costs at most one
    /// full-state encode and no whole-graph text projection per edit. Before,
    /// every projection rebuilt the observed mirror from a full encode/decode
    /// and the next update re-projected that fresh graph.
    #[test]
    fn steady_editor_updates_pay_one_encode_and_no_full_projection_per_edit() {
        use agent_doc_merge::crdt_sync::{
            encode_state_misses_on_this_thread as encodes,
            text_projection_misses_on_this_thread as projections,
        };
        let text: String = (0..2_000)
            .map(|line| format!("- [ ] queue item {line}: keep the controller heap bounded\n"))
            .collect();
        let mut hub = RelayHub::from_text(1, &text);
        hub.register(2).unwrap();
        let editor = ReplicaState::from_encoded(2, &hub.canonical_encoded_state()).unwrap();
        let edit = |round: usize| {
            let frontier = editor.state_vector();
            let end = u32::try_from(editor.text().chars().count()).unwrap();
            editor.apply_local_edit(end, 0, &format!("edit {round}\n"));
            editor.diff(&frontier).unwrap()
        };
        // Warm-up: the first update after registration may build indexes.
        let update = edit(0);
        hub.relay_update(2, &update).unwrap();
        assert!(
            hub.observe_delivery_projection(2, &content_hash(&editor.text()))
                .unwrap()
        );

        let rounds = 12;
        let (encodes_before, projections_before) = (encodes(), projections());
        for round in 1..=rounds {
            let update = edit(round);
            hub.relay_update(2, &update).unwrap();
            assert!(
                hub.observe_delivery_projection(2, &content_hash(&editor.text()))
                    .unwrap()
            );
            // The readers a controller replica RPC runs on the same graph.
            let _ = hub.retained_canonical_projection();
            let _ = hub.compact_oversized_history().unwrap();
            let _ = hub.canonical_encoded_state();
        }
        assert_eq!(
            projections() - projections_before,
            0,
            "no whole-graph text projection per edit"
        );
        assert!(
            encodes() - encodes_before <= u64::try_from(rounds).unwrap(),
            "at most one full encode per edit, got {}",
            encodes() - encodes_before
        );
        assert_eq!(hub.canonical_text(), editor.text());
        let member = hub.members.get(&2).unwrap();
        assert_eq!(member.observed_replica.text(), editor.text());
        assert_eq!(
            member.observed_replica.state_vector(),
            member.replica.state_vector()
        );
    }

    static CELL_DOC_TREE_ENV_LOCK: Mutex<()> = Mutex::new(());

    /// Document shared by the `#reconcilesyntheticbase` region tests.
    const REGION_DOC: &str = concat!(
        "<!-- agent:exchange -->\n",
        "Prompt.\n",
        "<!-- /agent:exchange -->\n",
        "<!-- agent:queue -->\n",
        "- do [#a]\n",
        "<!-- /agent:queue -->\n",
    );

    #[test]
    fn document_regions_key_component_bodies_and_the_framing_runs_between_them() {
        let regions = document_regions(REGION_DOC).expect("component document");
        let keys: Vec<&str> = regions.iter().map(|r| r.key.as_str()).collect();
        assert_eq!(
            keys,
            vec![
                "frame:head",
                "component:exchange:0",
                "frame:component:exchange:0",
                "component:queue:0",
                "frame:component:queue:0",
            ],
            "a body region per component, and a framing run keyed by the component it follows"
        );
        let texts = region_texts(REGION_DOC).expect("component document");
        assert_eq!(texts["component:exchange:0"], "Prompt.\n");
        assert_eq!(texts["component:queue:0"], "- do [#a]\n");
        // The markers themselves live in the framing runs, so text that lands
        // between two components is attributed to a region of its own rather
        // than silently folded into a neighbouring body.
        assert_eq!(
            texts["frame:component:exchange:0"],
            "<!-- /agent:exchange -->\n<!-- agent:queue -->\n"
        );
        // Regions tile the document exactly: every byte is attributed once.
        let mut cursor = 0usize;
        for region in &regions {
            assert_eq!(region.start, cursor, "regions must be contiguous");
            cursor = region.end;
        }
        assert_eq!(cursor, REGION_DOC.len(), "regions must cover the document");
        assert!(document_regions("plain prose, no components\n").is_some());
        assert!(
            document_regions("<!-- agent:queue -->\nunclosed\n").is_none(),
            "an unparseable document has no comparable regions"
        );
    }

    #[test]
    fn cross_component_union_damage_reports_a_member_op_that_materialized_outside_its_component() {
        // The positive evidence the firewall exists to find: the member typed
        // `typed` inside its own projection, and the union materialized those
        // characters in the framing run between two components instead.
        let canonical_before = REGION_DOC;
        let union_after = concat!(
            "<!-- agent:exchange -->\n",
            "Prompt.\n",
            "<!-- /agent:exchange -->\n",
            "typed\n",
            "<!-- agent:queue -->\n",
            "- do [#a]\n",
            "<!-- /agent:queue -->\n",
        );
        let intent_after = concat!(
            "<!-- agent:exchange -->\n",
            "Prompt.\n",
            "<!-- /agent:exchange -->\n",
            "<!-- agent:queue -->\n",
            "- do [#a]\n",
            "typed\n",
            "<!-- /agent:queue -->\n",
        );
        assert_eq!(
            cross_component_union_damage(
                canonical_before,
                union_after,
                canonical_before,
                intent_after
            ),
            vec!["frame:component:exchange:0".to_string()],
            "a framing run the member never edited changed, so the member's ops landed there"
        );
    }

    #[test]
    fn cross_component_union_damage_ignores_the_region_the_member_was_editing() {
        // `#reconcilesyntheticbase`: an intra-component disagreement is native
        // single-component CRDT convergence. Reporting it as damage is what let a
        // merge heuristic authorize a repair that reset every replica.
        let canonical_before = REGION_DOC;
        let union_after = concat!(
            "<!-- agent:exchange -->\n",
            "Prompt.\n",
            "<!-- /agent:exchange -->\n",
            "<!-- agent:queue -->\n",
            "- do [#a]\n",
            "- do [#typed]\n",
            "<!-- /agent:queue -->\n",
        );
        assert!(
            cross_component_union_damage(
                canonical_before,
                union_after,
                canonical_before,
                union_after
            )
            .is_empty(),
            "the member edited queue, so a queue change is not cross-component damage"
        );
    }

    #[test]
    fn keyed_queue_reorder_does_not_hide_a_cross_queue_duplicate_insertion() {
        const MEMBER_BEFORE: &str = concat!(
            "<!-- agent:run id=main -->\n",
            "- do [#sampletask]\n",
            "<!-- /agent:run -->\n",
            "<!-- agent:run id=reviews -->\n",
            "- do [#sampletask]\n",
            "<!-- /agent:run -->\n",
        );
        const MEMBER_AFTER: &str = concat!(
            "<!-- agent:run id=main -->\n",
            "- do [#sampletask]\n",
            "  - %% hold %%\n",
            "<!-- /agent:run -->\n",
            "<!-- agent:run id=reviews -->\n",
            "- do [#sampletask]\n",
            "<!-- /agent:run -->\n",
        );
        const CANONICAL_BEFORE: &str = concat!(
            "<!-- agent:run id=reviews -->\n",
            "- do [#sampletask]\n",
            "<!-- /agent:run -->\n",
            "<!-- agent:run id=main -->\n",
            "- do [#sampletask]\n",
            "<!-- /agent:run -->\n",
        );
        const UNION_AFTER: &str = concat!(
            "<!-- agent:run id=reviews -->\n",
            "- do [#sampletask]\n",
            "  - %% hold %%\n",
            "<!-- /agent:run -->\n",
            "<!-- agent:run id=main -->\n",
            "- do [#sampletask]\n",
            "<!-- /agent:run -->\n",
        );
        const DESIRED: &str = concat!(
            "<!-- agent:run id=reviews -->\n",
            "- do [#sampletask]\n",
            "<!-- /agent:run -->\n",
            "<!-- agent:run id=main -->\n",
            "- do [#sampletask]\n",
            "  - %% hold %%\n",
            "<!-- /agent:run -->\n",
        );

        let damaged = cross_component_union_damage(
            CANONICAL_BEFORE,
            UNION_AFTER,
            MEMBER_BEFORE,
            MEMBER_AFTER,
        );
        assert_eq!(
            damaged,
            vec!["component:queue:id=reviews".to_string()],
            "the hold edit belongs to main; the copy materialized in reviews is damage even after the queues reorder",
        );
        let edits = component_scoped_region_restore(UNION_AFTER, CANONICAL_BEFORE, &damaged)
            .expect("keyed regions remain comparable after reordering");
        let restored = apply_region_restore(UNION_AFTER, &edits);
        let relocated = relocate_lost_member_insertions(MEMBER_BEFORE, MEMBER_AFTER, &restored)
            .expect("the operator insertion relocates into its keyed source queue");
        assert_eq!(
            relocated, DESIRED,
            "repair must keep one hold child under main and remove the cross-queue duplicate",
        );
    }

    #[test]
    fn cross_component_union_damage_is_silent_when_regions_are_not_comparable() {
        // An unprovable suspicion must not authorize a repair. A member editing a
        // projection whose framing no longer exists yields no comparable key, and
        // structural breakage that reaches the canonical is owned by the
        // `agent-doc-crdt-relay-io` parse guard, not by a whole-document rebuild.
        // The canonical grew a `status` component the member has never seen, and
        // it is the only region that changed.
        let canonical_before = concat!(
            "<!-- agent:exchange -->\n",
            "Prompt.\n",
            "<!-- /agent:exchange -->\n",
            "<!-- agent:queue -->\n",
            "- do [#a]\n",
            "<!-- /agent:queue -->\n",
            "<!-- agent:status -->\n",
            "idle\n",
            "<!-- /agent:status -->\n",
        );
        let union_after = canonical_before.replace("idle\n", "busy\n");
        assert!(
            cross_component_union_damage(canonical_before, &union_after, REGION_DOC, REGION_DOC)
                .is_empty(),
            "`component:status:0` has no counterpart in the member projection"
        );
        assert!(
            cross_component_union_damage(
                "<!-- agent:queue -->\nunclosed\n",
                &union_after,
                REGION_DOC,
                REGION_DOC
            )
            .is_empty(),
            "an unparseable side yields no regions and therefore no verdict"
        );
    }

    #[test]
    fn component_scoped_region_restore_touches_only_the_damaged_region() {
        let union_after = concat!(
            "<!-- agent:exchange -->\n",
            "Prompt. typed\n",
            "<!-- /agent:exchange -->\n",
            "leaked\n",
            "<!-- agent:queue -->\n",
            "- do [#a]\n",
            "<!-- /agent:queue -->\n",
        );
        let damaged = vec!["frame:component:exchange:0".to_string()];
        let edits = component_scoped_region_restore(union_after, REGION_DOC, &damaged)
            .expect("both sides parse");
        assert_eq!(edits.len(), 1);
        let repaired = apply_region_restore(union_after, &edits);
        assert_eq!(
            repaired,
            concat!(
                "<!-- agent:exchange -->\n",
                "Prompt. typed\n",
                "<!-- /agent:exchange -->\n",
                "<!-- agent:queue -->\n",
                "- do [#a]\n",
                "<!-- /agent:queue -->\n",
            ),
            "the leaked framing run is restored and the member's own edit is untouched"
        );
        // Descending order is the caller's contract: each span addresses the
        // pre-edit text, so a lower offset must never be applied first.
        let two = component_scoped_region_restore(
            union_after,
            REGION_DOC,
            &[
                "component:exchange:0".to_string(),
                "frame:component:exchange:0".to_string(),
            ],
        )
        .expect("both sides parse");
        assert_eq!(two.len(), 2);
        assert!(
            two.windows(2).all(|pair| pair[0].0 > pair[1].0),
            "edits must be ordered by descending offset, got {two:?}"
        );
        assert!(
            component_scoped_region_restore(
                union_after,
                REGION_DOC,
                &["component:absent:0".into()]
            )
            .is_some_and(|edits| edits.is_empty()),
            "an unknown region names nothing to restore"
        );
    }

    #[test]
    fn a_synthetic_base_merge_disagreement_alone_no_longer_resets_every_replica() {
        // `#reconcilesyntheticbase`, and the reproduction the previous
        // investigation could not find. The old trigger was `isolated !=
        // after_text`, where `isolated` came from `merge_by_component` over a
        // SYNTHETIC `CrdtDoc::from_text(intent_before)` base — an arbiter the code
        // itself said "cannot be trusted". Every shape below makes that arbiter
        // disagree with the native union, and in four of them the disagreement was
        // deletion-shaped, so the `#queuelineclobber` net saw no lost insertion and
        // the reconcile ran: `rebuild_component_isolated_epoch` rebuilt the
        // canonical AND rebootstrapped every member replica, discarding whatever
        // each editor had typed but not yet acknowledged. Not one of these shapes
        // carries any cross-component evidence — they are all ordinary
        // intra-component convergence.
        use agent_doc_merge::crdt::{CrdtDoc, merge_by_component};

        const BASE: &str = concat!(
            "<!-- agent:exchange -->\n",
            "Prompt.\n",
            "<!-- /agent:exchange -->\n",
            "<!-- agent:notes -->\n",
            "alpha\n",
            "<!-- /agent:notes -->\n",
            "<!-- agent:queue -->\n",
            "- do [#a]\n",
            "<!-- /agent:queue -->\n",
        );
        const REPLACE_EXCHANGE: &str = concat!(
            "<!-- agent:exchange -->\n",
            "Response.\n",
            "<!-- /agent:exchange -->\n",
            "<!-- agent:notes -->\n",
            "alpha\n",
            "<!-- /agent:notes -->\n",
            "<!-- agent:queue -->\n",
            "- do [#a]\n",
            "<!-- /agent:queue -->\n",
        );
        const REPLACE_ALL: &str = concat!(
            "<!-- agent:exchange -->\n",
            "Response.\n",
            "<!-- /agent:exchange -->\n",
            "<!-- agent:notes -->\n",
            "beta\n",
            "<!-- /agent:notes -->\n",
            "<!-- agent:queue -->\n",
            "- do [#b]\n",
            "<!-- /agent:queue -->\n",
        );
        const GENERATION_ONE: &str = concat!(
            "<!-- agent:exchange -->\n",
            "Prompt.\nOne.\n",
            "<!-- /agent:exchange -->\n",
            "<!-- agent:notes -->\n",
            "alpha\n",
            "<!-- /agent:notes -->\n",
            "<!-- agent:queue -->\n",
            "- do [#a]\n",
            "<!-- /agent:queue -->\n",
        );
        const GENERATION_TWO: &str = concat!(
            "<!-- agent:exchange -->\n",
            "Prompt.\nOne.\nTwo.\n",
            "<!-- /agent:exchange -->\n",
            "<!-- agent:notes -->\n",
            "gamma\n",
            "<!-- /agent:notes -->\n",
            "<!-- agent:queue -->\n",
            "- ~~do [#a]~~\n",
            "<!-- /agent:queue -->\n",
        );

        // (label, canonical writes in order, member edit, whether the old
        // `#queuelineclobber` net would have let the rebuild run)
        struct Shape {
            label: &'static str,
            writes: &'static [&'static str],
            anchor: &'static str,
            at_end_of_anchor: bool,
            delete_chars: u32,
            insert: &'static str,
            old_rebuild: bool,
        }
        let shapes = [
            Shape {
                label: "replace-exchange-body / member deletes that body",
                writes: &[REPLACE_EXCHANGE],
                anchor: "Prompt.\n",
                at_end_of_anchor: false,
                delete_chars: 8,
                insert: "",
                old_rebuild: true,
            },
            Shape {
                label: "replace-every-body / member deletes notes",
                writes: &[REPLACE_ALL],
                anchor: "alpha\n",
                at_end_of_anchor: false,
                delete_chars: 6,
                insert: "",
                old_rebuild: true,
            },
            Shape {
                label: "replace-every-body / member deletes exchange",
                writes: &[REPLACE_ALL],
                anchor: "Prompt.\n",
                at_end_of_anchor: false,
                delete_chars: 8,
                insert: "",
                old_rebuild: true,
            },
            Shape {
                label: "two generations stale / member deletes notes",
                writes: &[GENERATION_ONE, GENERATION_TWO],
                anchor: "alpha\n",
                at_end_of_anchor: false,
                delete_chars: 6,
                insert: "",
                old_rebuild: true,
            },
            Shape {
                label: "two generations stale / member types at the exchange tail",
                writes: &[GENERATION_ONE, GENERATION_TWO],
                anchor: "<!-- /agent:exchange -->",
                at_end_of_anchor: false,
                delete_chars: 0,
                insert: "typed\n",
                old_rebuild: false,
            },
            Shape {
                label: "two generations stale / member types after the prompt",
                writes: &[GENERATION_ONE, GENERATION_TWO],
                anchor: "Prompt.\n",
                at_end_of_anchor: true,
                delete_chars: 0,
                insert: "typed\n",
                old_rebuild: false,
            },
        ];

        for shape in &shapes {
            let label = shape.label;
            let mut hub = RelayHub::from_text(1, BASE);
            hub.register(2).unwrap();
            hub.register(3).unwrap();
            let editor = ReplicaState::from_encoded(2, &hub.canonical_encoded_state()).unwrap();
            let frontier = editor.state_vector();
            let anchor_at = BASE.find(shape.anchor).unwrap();
            let at = if shape.at_end_of_anchor {
                anchor_at + shape.anchor.len()
            } else {
                anchor_at
            };
            editor.apply_local_edit(
                BASE[..at].chars().count() as u32,
                shape.delete_chars,
                shape.insert,
            );
            let intent_after = editor.text();
            let update = editor.diff(&frontier).unwrap();

            let mut previous = BASE;
            for write in shape.writes {
                hub.apply_canonical_replace(previous, write).unwrap();
                previous = write;
            }
            let before_text = hub.canonical_text();
            let packet = hub.relay_update(2, &update).unwrap();
            let after_text = hub.canonical_text();

            // The old trigger fires on every one of these shapes.
            let base_state = CrdtDoc::from_text(BASE).encode_state();
            let isolated =
                merge_by_component(Some(&base_state), &before_text, &intent_after).unwrap();
            assert_ne!(
                isolated, after_text,
                "{label}: this shape must still make the synthetic-base arbiter disagree, \
                 otherwise it no longer covers the regression"
            );
            assert_eq!(
                member_insertions_lost_by(BASE, &intent_after, &isolated).is_empty(),
                shape.old_rebuild,
                "{label}: the recorded pre-fix outcome must still be the one this shape produces"
            );

            // And none of it is cross-component damage, so nothing is repaired and
            // no replica is reset.
            assert!(
                cross_component_union_damage(&before_text, &after_text, BASE, &intent_after)
                    .is_empty(),
                "{label}: an intra-component disagreement is not cross-component damage"
            );
            assert!(
                !packet.component_isolation_reconciled,
                "{label}: a merge disagreement alone must not authorize a repair"
            );
            assert!(
                !packet.component_isolation_refused_lossy,
                "{label}: nothing was refused because nothing was attempted"
            );
            assert!(
                hub.pending_rebootstrap_members().is_empty(),
                "{label}: no replica may be rebootstrapped"
            );
            if !shape.insert.is_empty() {
                assert!(
                    after_text.contains("typed"),
                    "{label}: the member's just-typed text must survive; canonical was:\n{after_text}"
                );
            }
        }
    }

    #[test]
    fn a_member_insertion_that_lands_outside_every_component_is_relocated_not_deleted() {
        // End-to-end cover for the detector's positive path. The controller removes
        // the `notes` component while the operator is typing inside it, so every
        // character around the operator's caret is tombstoned and the insertion
        // materializes in the framing run between `exchange` and `queue` — a
        // member character on the far side of a component marker, which is the
        // damage the firewall exists to see.
        //
        // `#isolationrelocate`: the narrow repair restores that framing run and
        // relocates the member's line into the nearest surviving component. The
        // deleted `notes` component sat between `exchange` and `queue`; a tie
        // deliberately chooses the preceding component so prose cannot become a
        // queue directive.
        const BASE: &str = concat!(
            "<!-- agent:exchange -->\n",
            "Prompt.\n",
            "<!-- /agent:exchange -->\n",
            "<!-- agent:notes -->\n",
            "alpha\n",
            "<!-- /agent:notes -->\n",
            "<!-- agent:queue -->\n",
            "- do [#a]\n",
            "<!-- /agent:queue -->\n",
        );
        const NOTES_REMOVED: &str = concat!(
            "<!-- agent:exchange -->\n",
            "Prompt.\n",
            "<!-- /agent:exchange -->\n",
            "<!-- agent:queue -->\n",
            "- do [#a]\n",
            "<!-- /agent:queue -->\n",
        );

        let mut hub = RelayHub::from_text(1, BASE);
        hub.register(2).unwrap();
        hub.register(3).unwrap();
        let editor = ReplicaState::from_encoded(2, &hub.canonical_encoded_state()).unwrap();
        let frontier = editor.state_vector();
        let caret = BASE.find("alpha\n").unwrap();
        editor.apply_local_edit(BASE[..caret].chars().count() as u32, 0, "typed\n");
        let update = editor.diff(&frontier).unwrap();

        hub.apply_canonical_replace(BASE, NOTES_REMOVED).unwrap();
        let packet = hub.relay_update(2, &update).unwrap();
        let after_text = hub.canonical_text();

        assert!(
            after_text.contains("typed"),
            "the operator's just-typed line must survive; canonical was:\n{after_text}"
        );
        assert!(
            packet.component_isolation_reconciled,
            "the framing repair and insertion relocation must be published together"
        );
        assert!(!packet.component_isolation_refused_lossy);
        let regions = region_texts(&after_text).unwrap();
        assert_eq!(
            regions["component:exchange:0"], "Prompt.\ntyped\n",
            "the deleted component's member text moves inside the nearest surviving component"
        );
        assert_eq!(
            regions["frame:component:exchange:0"],
            "<!-- /agent:exchange -->\n<!-- agent:queue -->\n",
            "the framing run itself is restored"
        );
        assert!(
            hub.pending_rebootstrap_members().is_empty(),
            "and no replica is reset to publish a raw union"
        );
    }

    #[test]
    fn lost_member_insertion_keeps_its_position_in_a_surviving_component() {
        const BEFORE: &str = concat!(
            "<!-- agent:notes -->\n",
            "alpha\n",
            "omega\n",
            "<!-- /agent:notes -->\n",
        );
        const AFTER: &str = concat!(
            "<!-- agent:notes -->\n",
            "alpha\n",
            "typed\n",
            "omega\n",
            "<!-- /agent:notes -->\n",
        );
        const REPAIRED: &str = concat!(
            "<!-- agent:notes -->\n",
            "cp-prefix\n",
            "alpha\n",
            "omega\n",
            "<!-- /agent:notes -->\n",
        );

        let relocated = relocate_lost_member_insertions(BEFORE, AFTER, REPAIRED).unwrap();
        assert_eq!(
            region_texts(&relocated).unwrap()["component:notes:0"],
            "cp-prefix\nalpha\ntyped\nomega\n"
        );
        assert!(member_insertions_lost_by(BEFORE, AFTER, &relocated).is_empty());
    }

    /// `#cpwritecomponentscoped` fixture: three components, so a scope can name
    /// one and leave an untouched neighbour on each side of it.
    const SCOPED_BASE: &str = concat!(
        "<!-- agent:exchange -->\n",
        "Prompt.\n",
        "<!-- /agent:exchange -->\n",
        "<!-- agent:notes -->\n",
        "alpha\n",
        "<!-- /agent:notes -->\n",
        "<!-- agent:queue -->\n",
        "- do [#a]\n",
        "<!-- /agent:queue -->\n",
    );

    fn queue_scope() -> agent_doc_element::ComponentWriteScope {
        agent_doc_element::ComponentWriteScope::new([agent_doc_element::ScopedComponent::new(
            "queue", 0,
        )])
    }

    #[test]
    fn a_scoped_cp_write_applies_only_inside_its_declared_component() {
        let target = SCOPED_BASE.replace("- do [#a]\n", "- do [#a]\n- do [#b]\n");
        let mut hub = RelayHub::from_text(1, SCOPED_BASE);
        let scope = queue_scope();

        let packet = hub
            .apply_canonical_replace_scoped(SCOPED_BASE, &target, Some(&scope))
            .unwrap();

        assert_eq!(packet.component_scope, ComponentScopeOutcome::Enforced);
        assert_eq!(hub.canonical_text(), target);
    }

    #[test]
    fn a_scoped_cp_write_that_would_touch_another_component_is_refused() {
        // The CP declared `queue` but its target image also rewrote `notes`.
        // Without the scope this publishes, and the only thing standing between
        // the stray rewrite and every replica is a diff noticing afterwards.
        let target = SCOPED_BASE
            .replace("- do [#a]\n", "- do [#a]\n- do [#b]\n")
            .replace("alpha\n", "clobbered\n");
        let mut hub = RelayHub::from_text(1, SCOPED_BASE);
        let scope = queue_scope();

        let err = hub
            .apply_canonical_replace_scoped(SCOPED_BASE, &target, Some(&scope))
            .expect_err("a write outside its declared scope must be refused");

        assert!(
            err.to_string()
                .contains("outside its declared component scope"),
            "unexpected refusal: {err}"
        );
        assert_eq!(
            hub.canonical_text(),
            SCOPED_BASE,
            "a refused scoped write must leave canonical untouched"
        );
    }

    #[test]
    fn an_unscoped_cp_write_still_publishes_a_cross_component_target() {
        // The same target, with no scope declared: this is the pre-
        // `#cpwritecomponentscoped` behaviour, and it is what makes the scope
        // worth carrying rather than a redundant assertion.
        let target = SCOPED_BASE
            .replace("- do [#a]\n", "- do [#a]\n- do [#b]\n")
            .replace("alpha\n", "clobbered\n");
        let mut hub = RelayHub::from_text(1, SCOPED_BASE);

        let packet = hub.apply_canonical_replace(SCOPED_BASE, &target).unwrap();

        assert_eq!(packet.component_scope, ComponentScopeOutcome::NotRequested);
        assert_eq!(hub.canonical_text(), target);
    }

    #[test]
    fn a_scope_naming_an_absent_component_falls_back_instead_of_refusing() {
        // A write that materializes a component cannot be bounded by a scope
        // resolved against both documents; it must still land.
        let target = SCOPED_BASE.replace(
            "<!-- agent:queue -->\n",
            "<!-- agent:review -->\n<!-- /agent:review -->\n<!-- agent:queue -->\n",
        );
        let mut hub = RelayHub::from_text(1, SCOPED_BASE);
        let scope =
            agent_doc_element::ComponentWriteScope::new([agent_doc_element::ScopedComponent::new(
                "review", 0,
            )]);

        let packet = hub
            .apply_canonical_replace_scoped(SCOPED_BASE, &target, Some(&scope))
            .unwrap();

        assert_eq!(packet.component_scope, ComponentScopeOutcome::Unresolvable);
        assert_eq!(hub.canonical_text(), target);
    }

    #[test]
    fn scoped_edits_carry_document_offsets_inside_the_scoped_body_only() {
        let target = SCOPED_BASE.replace("- do [#a]\n", "- do [#a]\n- do [#b]\n");
        let scope = queue_scope();

        let edits = component_scoped_char_span_edits(SCOPED_BASE, &target, &scope)
            .unwrap()
            .expect("scope resolves against both documents");

        assert!(!edits.is_empty(), "the queue body did change");
        let body_start = SCOPED_BASE.find("- do [#a]\n").unwrap();
        let body_end = SCOPED_BASE.find("<!-- /agent:queue -->").unwrap();
        let first = char_offset_of(SCOPED_BASE, body_start) as u32;
        let last = char_offset_of(SCOPED_BASE, body_end) as u32;
        for (offset, delete_len, _) in &edits {
            assert!(
                *offset >= first && offset + delete_len <= last,
                "edit ({offset}, {delete_len}) escaped the queue body [{first}, {last})"
            );
        }
    }

    #[test]
    fn lifecycle_projection_edits_only_the_corresponding_repeated_row_prefixes() {
        const WORK: &str =
            "follow up on an action item from a modeling paper review and record the result";
        let before = format!(
            "- {WORK}: inspect the model.\n- {WORK}: inspect the model carefully.\n- operator draft beside the repeated rows.\n"
        );
        let after = format!(
            "- 🟡 [#worker-a#1] {WORK}: inspect the model.\n- 🚧 [#worker-b#2] {WORK}: inspect the model carefully.\n- operator draft beside the repeated rows.\n"
        );

        let edits = lifecycle_marker_only_char_span_edits(&before, &after)
            .unwrap()
            .expect("only binary lifecycle prefixes changed");

        let first_payload = char_offset_of(&before, before.find(WORK).unwrap()) as u32;
        let second_row_byte = before.find(&format!("\n- {WORK}: inspect")).unwrap() + 1;
        let second_row = char_offset_of(&before, second_row_byte) as u32;
        let second_payload = second_row + 2;
        for (offset, delete_len, _) in &edits {
            let end = offset + delete_len;
            assert!(
                (*offset <= first_payload && end <= first_payload)
                    || (*offset >= second_row && end <= second_payload),
                "lifecycle edit ({offset}, {delete_len}) reached a prompt payload or sibling row: \
                 {edits:?}"
            );
        }

        let mut rebuilt = before.clone();
        for (offset, delete_len, insert) in edits {
            let start = rebuilt
                .char_indices()
                .nth(offset as usize)
                .map_or(rebuilt.len(), |(byte, _)| byte);
            let end = rebuilt
                .char_indices()
                .nth((offset + delete_len) as usize)
                .map_or(rebuilt.len(), |(byte, _)| byte);
            rebuilt.replace_range(start..end, &insert);
        }
        assert_eq!(rebuilt, after);
    }

    #[test]
    fn concurrent_operator_text_survives_a_repeated_row_lifecycle_projection_once() {
        const WORK: &str =
            "follow up on an action item from a modeling paper review and record the result";
        let base = format!(
            "<!-- agent:queue -->\n- {WORK}: inspect the model.\n- {WORK}: inspect the model carefully.\n- operator draft beside the repeated rows.\n<!-- /agent:queue -->\n"
        );
        let projected = format!(
            "<!-- agent:queue -->\n- 🟡 [#worker-a#1] {WORK}: inspect the model.\n- 🚧 [#worker-b#2] {WORK}: inspect the model carefully.\n- operator draft beside the repeated rows.\n<!-- /agent:queue -->\n"
        );
        let mut hub = RelayHub::from_text(1, &base);
        hub.register(2).unwrap();
        let editor = ReplicaState::from_encoded(2, &hub.canonical_encoded_state()).unwrap();
        let editor_frontier = editor.state_vector();

        let scope = queue_scope();
        hub.apply_canonical_replace_scoped(&base, &projected, Some(&scope))
            .unwrap();

        let caret = base.find(" carefully.\n").unwrap() + " carefully.".len();
        editor.apply_local_edit(
            char_offset_of(&base, caret) as u32,
            0,
            " operator amendment",
        );
        let update = editor.diff(&editor_frontier).unwrap();
        hub.relay_update(2, &update).unwrap();

        let canonical = hub.canonical_text();
        assert_eq!(
            canonical.matches("operator amendment").count(),
            1,
            "{canonical}"
        );
        assert_eq!(canonical.matches("[#worker-a#1]").count(), 1, "{canonical}");
        assert_eq!(canonical.matches("[#worker-b#2]").count(), 1, "{canonical}");
        assert_eq!(
            canonical.matches("operator draft beside").count(),
            1,
            "{canonical}"
        );
        assert_eq!(canonical.matches(WORK).count(), 2, "{canonical}");
    }

    #[test]
    fn an_empty_scope_refuses_every_change() {
        let target = SCOPED_BASE.replace("- do [#a]\n", "- do [#a]\n- do [#b]\n");
        let mut hub = RelayHub::from_text(1, SCOPED_BASE);
        let scope = agent_doc_element::ComponentWriteScope::default();

        let err = hub
            .apply_canonical_replace_scoped(SCOPED_BASE, &target, Some(&scope))
            .expect_err("a write that declared no component may change none");

        assert!(
            err.to_string()
                .contains("outside its declared component scope"),
            "unexpected refusal: {err}"
        );
        assert_eq!(hub.canonical_text(), SCOPED_BASE);
    }

    /// #264 fixture: `agent:salient-response` nested inside `agent:exchange`.
    const NESTED_SCOPED_BASE: &str = concat!(
        "<!-- agent:exchange -->\n",
        "Prompt.\n",
        "<!-- agent:salient-response -->\n",
        "Salient.\n",
        "<!-- /agent:salient-response -->\n",
        "Response.\n",
        "<!-- /agent:exchange -->\n",
        "<!-- agent:queue -->\n",
        "- do [#a]\n",
        "<!-- /agent:queue -->\n",
    );

    #[test]
    fn a_scope_naming_a_parent_and_its_nested_child_applies_each_edit_once() {
        // Overlapping scoped bodies used to panic in `text_outside_bodies`, and
        // diffing both bodies would have emitted the child's edit twice.
        let target = NESTED_SCOPED_BASE.replace("Salient.\n", "Salient, revised.\n");
        let mut hub = RelayHub::from_text(1, NESTED_SCOPED_BASE);
        let scope = agent_doc_element::ComponentWriteScope::new([
            agent_doc_element::ScopedComponent::new("exchange", 0),
            agent_doc_element::ScopedComponent::new("salient-response", 0),
        ]);

        let packet = hub
            .apply_canonical_replace_scoped(NESTED_SCOPED_BASE, &target, Some(&scope))
            .unwrap();

        assert_eq!(packet.component_scope, ComponentScopeOutcome::Enforced);
        assert_eq!(hub.canonical_text(), target);
    }

    #[test]
    fn a_derived_scope_over_a_nested_component_edit_is_enforced() {
        let target = NESTED_SCOPED_BASE.replace("Salient.\n", "Salient, revised.\n");
        let scope = agent_doc_element::component_scope::changed_component_scope(
            NESTED_SCOPED_BASE,
            &target,
        )
        .expect("a nested body edit is expressible as a scope");
        let mut hub = RelayHub::from_text(1, NESTED_SCOPED_BASE);

        let packet = hub
            .apply_canonical_replace_scoped(NESTED_SCOPED_BASE, &target, Some(&scope))
            .unwrap();

        assert_eq!(packet.component_scope, ComponentScopeOutcome::Enforced);
        assert_eq!(hub.canonical_text(), target);
    }

    #[test]
    fn a_child_only_scope_refuses_a_parent_edit_outside_the_child() {
        let target = NESTED_SCOPED_BASE.replace("Response.\n", "Response, revised.\n");
        let mut hub = RelayHub::from_text(1, NESTED_SCOPED_BASE);
        let scope =
            agent_doc_element::ComponentWriteScope::new([agent_doc_element::ScopedComponent::new(
                "salient-response",
                0,
            )]);

        let err = hub
            .apply_canonical_replace_scoped(NESTED_SCOPED_BASE, &target, Some(&scope))
            .expect_err("the parent text outside the child is outside the scope");

        assert!(
            err.to_string()
                .contains("outside its declared component scope"),
            "unexpected refusal: {err}"
        );
        assert_eq!(hub.canonical_text(), NESTED_SCOPED_BASE);
    }

    #[test]
    fn live_document_projection_is_default_off_and_tracks_opt_in_canonical_deltas() {
        let _guard = CELL_DOC_TREE_ENV_LOCK.lock();
        let previous = std::env::var_os(CELL_DOC_TREE_CUTOVER_ENV);
        // SAFETY: the process-global mutation is serialized by
        // `CELL_DOC_TREE_ENV_LOCK` and restored before the test returns.
        unsafe { std::env::remove_var(CELL_DOC_TREE_CUTOVER_ENV) };

        let document = "\
<!-- agent:queue -->
- do [#alpha] first
- do [#beta] second
<!-- /agent:queue -->
<!-- agent:backlog -->
- [#later] later
<!-- /agent:backlog -->
";
        let off = RelayHub::from_text(1, document);
        assert!(!off.live_document_projection_enabled());
        assert_eq!(off.unresolved_prompt_count(), None);

        // SAFETY: serialized and restored as above.
        unsafe { std::env::set_var(CELL_DOC_TREE_CUTOVER_ENV, "true") };
        let mut hub = RelayHub::from_text(2, document);
        assert!(hub.live_document_projection_enabled());
        assert_eq!(hub.unresolved_prompt_count(), Some(3));
        assert_eq!(
            hub.unresolved_prompt_count_for_component("queue", 0),
            Some(2)
        );

        let resolved = document.replace("- do [#alpha] first\n", "- ~~do [#alpha] first~~\n");
        hub.apply_canonical_replace(document, &resolved).unwrap();
        assert_eq!(hub.unresolved_prompt_count(), Some(2));
        assert_eq!(
            hub.unresolved_prompt_count_for_component("backlog", 0),
            Some(1)
        );

        let grown = resolved.replace(
            "- do [#beta] second\n",
            "- do [#beta] second\n- do [#gamma] third\n",
        );
        hub.apply_canonical_replace(&resolved, &grown).unwrap();
        assert_eq!(hub.unresolved_prompt_count(), Some(3));
        assert_eq!(
            hub.unresolved_prompt_count_for_component("queue", 0),
            Some(2)
        );

        match previous {
            Some(value) => {
                // SAFETY: serialized and restored as above.
                unsafe { std::env::set_var(CELL_DOC_TREE_CUTOVER_ENV, value) };
            }
            None => {
                // SAFETY: serialized and restored as above.
                unsafe { std::env::remove_var(CELL_DOC_TREE_CUTOVER_ENV) };
            }
        }
    }

    #[test]
    fn fan_out_reaches_every_other_live_replica() {
        let mut hub = RelayHub::new(1);
        hub.register(2).unwrap();
        hub.register(3).unwrap();
        hub.register(4).unwrap();

        // An edit from replica 2 reaches 3 and 4 (and the canonical replica).
        hub.apply_local(2, 0, 0, "hello").unwrap();
        assert_eq!(hub.canonical_text(), "hello");
        assert_eq!(hub.member_text(2).unwrap(), "hello");
        assert_eq!(hub.member_text(3).unwrap(), "hello");
        assert_eq!(hub.member_text(4).unwrap(), "hello");
    }

    #[test]
    fn canonical_state_vector_is_a_stable_lazy_revision_key() {
        let mut hub = RelayHub::new(1);
        hub.register(2).unwrap();
        let before = hub.canonical_state_vector();

        hub.apply_local(2, 0, 0, "hello").unwrap();

        let after = hub.canonical_state_vector();
        assert_ne!(before, after);
        assert_eq!(after, hub.canonical_state_vector());
    }

    #[test]
    fn canonical_frontier_rejects_a_retained_replica_that_is_ahead() {
        let hub = RelayHub::from_text(1, "canonical");
        let retained = ReplicaState::from_encoded(2, &hub.canonical_encoded_state()).unwrap();
        assert!(
            hub.canonical_covers_state_vector(&retained.state_vector())
                .unwrap()
        );

        retained.apply_local_edit("canonical".len() as u32, 0, " stale suffix");

        assert!(
            !hub.canonical_covers_state_vector(&retained.state_vector())
                .unwrap(),
            "a decodable but ahead retained frontier must not be used as an incremental base"
        );
    }

    #[test]
    fn relay_update_fans_a_raw_encoded_update_to_every_other_live_replica() {
        // The IPC-delta path: an editor's FFI node produces an encoded update; the
        // hub applies it to that member's mirror, integrates canonical, and fans
        // the delta out to the other live replicas — the editor owns its local
        // edit, the hub owns convergence + fan-out.
        let mut hub = RelayHub::new(1);
        hub.register(2).unwrap();
        hub.register(3).unwrap();

        // Replica 2's FFI node makes a local edit and encodes the delta it owes a
        // peer that knows the (empty) shared base. We model that with a detached
        // ReplicaState mirroring client 2.
        let editor2 = ReplicaState::from_encoded(2, &hub.canonical_encoded_state()).unwrap();
        editor2.apply_local_edit(0, 0, "hello-ipc");
        let update = editor2.diff(&ReplicaState::new(99).state_vector()).unwrap();

        let packet = hub.relay_update(2, &update).unwrap();
        assert_eq!(packet.origin, 2);
        assert_eq!(packet.targets, vec![3]);
        assert_eq!(hub.canonical_text(), "hello-ipc");
        assert_eq!(hub.member_text(2).unwrap(), "hello-ipc");
        assert_eq!(
            hub.member_text(3).unwrap(),
            "hello-ipc",
            "the raw-update fan-out reached the other live replica's mirror"
        );
    }

    #[test]
    fn member_insertions_lost_by_flags_only_text_the_member_just_added() {
        // Direct cover for the `#queuelineclobber` safety post-condition. A line
        // the member added since their own pre-edit buffer has been observed by
        // nobody else, so nothing can legitimately have deleted it — if the
        // reconciled text lacks it, the reconcile is dropping operator bytes.
        let before = "- head\n- shared\n";
        let after = "- head\n- shared\n- do [#operatortyped]\n";

        assert_eq!(
            member_insertions_lost_by(before, after, "- head\n- shared\n"),
            vec!["- do [#operatortyped]".to_string()],
            "a dropped member insertion must be reported"
        );
        assert!(
            member_insertions_lost_by(before, after, after).is_empty(),
            "a preserved insertion is not a loss"
        );
        assert!(
            member_insertions_lost_by(before, after, "  - do [#operatortyped]  \n").is_empty(),
            "re-indentation inside the isolation merge is not a loss"
        );
        assert!(
            member_insertions_lost_by(before, before, "").is_empty(),
            "a member that inserted nothing can lose nothing"
        );
        // Multiset, so one surviving copy cannot mask a duplicated insertion: two
        // copies were inserted, only one survived.
        assert_eq!(
            member_insertions_lost_by("- x\n", "- x\n- x\n- x\n", "- x\n"),
            vec!["- x".to_string()],
        );
        assert!(
            member_insertions_lost_by("- x\n", "- x\n- x\n- x\n", "- x\n- x\n- x\n").is_empty(),
            "both inserted copies surviving is not a loss"
        );
        // A line the CANONICAL already held independently only makes the check
        // more permissive — it must never be reported as a member loss.
        assert!(member_insertions_lost_by("", "- shared\n", "- shared\n- shared\n").is_empty(),);
        // `#reconcilesyntheticbase`: two holes the net used to fall through.
        // Comparing survivors against the inserted DELTA rather than the
        // member's post-edit count read `1 < 1` for a duplicate of a line the
        // document already held, so duplicating a queue line and watching the
        // copy vanish was not a "loss".
        assert_eq!(
            member_insertions_lost_by("- x\n", "- x\n- x\n", "- x\n"),
            vec!["- x".to_string()],
            "a dropped duplicate of an existing line is still a dropped insertion"
        );
        // And a blank line the member typed is operator-authored text; skipping
        // blank lines entirely meant a whitespace-only insertion could never be
        // reported.
        assert_eq!(
            member_insertions_lost_by("a\n", "a\n\n", "a\n"),
            vec![String::new()],
            "a dropped blank line the member typed is a loss"
        );
        assert!(
            member_insertions_lost_by("a\n", "a\n\n", "a\n\n").is_empty(),
            "a preserved blank line is not a loss"
        );
    }

    #[test]
    fn operator_queue_insertion_converges_with_a_concurrent_agent_queue_rewrite() {
        // Characterization test for the shape reported on 2026-09-11 (queue items
        // and exchange typing vanishing while the operator typed): the operator
        // appends a queue line on a one-generation-stale projection while the agent
        // concurrently REPLACES a different line in that same component, which is
        // what puts the merge on the guarded, deletion-bearing path.
        //
        // This documents that the component-isolation merge converges CORRECTLY
        // here. Seven such shapes were probed against `merge_by_component` —
        // append-vs-replace, in-place-edit-vs-replace, exchange-typing-vs-append,
        // append-vs-delete, in-place-edit-vs-body-rewrite, and both
        // canonical-only-line-vs-stale-editor variants — and every one preserved
        // the operator text. So this test is NOT a proof of the
        // `member_insertions_lost_by` guard (that guard has no reproduction yet;
        // it is a fail-safe). It is the record that the isolation merge was ruled
        // out, so the next investigation starts at the rebootstrap / canonical
        // projection delivered to the editor instead of re-walking this merge.
        let base = concat!(
            "<!-- agent:exchange -->\n",
            "Prompt.\n",
            "<!-- /agent:exchange -->\n",
            "<!-- agent:queue -->\n",
            "- Fix docs.md turn not closing properly.\n",
            "<!-- /agent:queue -->\n",
        );
        let agent_write = concat!(
            "<!-- agent:exchange -->\n",
            "Prompt.\n\n### Re: prompt — opus-5\n\nComplete response.\n",
            "<!-- /agent:exchange -->\n",
            "<!-- agent:queue -->\n",
            "- do [#fixdocsturn]\n",
            "<!-- /agent:queue -->\n",
        );

        let mut hub = RelayHub::from_text(1, base);
        hub.register(2).unwrap();
        hub.register(3).unwrap();
        let editor = ReplicaState::from_encoded(2, &hub.canonical_encoded_state()).unwrap();
        let editor_frontier = editor.state_vector();

        hub.apply_canonical_replace(base, agent_write).unwrap();

        let operator_line = "- do [#retainedresumewakeflake]\n";
        let insert_at = base.find("<!-- /agent:queue -->").unwrap();
        editor.apply_local_edit(base[..insert_at].chars().count() as u32, 0, operator_line);
        let update = editor.diff(&editor_frontier).unwrap();

        hub.relay_update(2, &update).unwrap();

        let canonical = hub.canonical_text();
        assert!(
            canonical.contains("- do [#retainedresumewakeflake]"),
            "the operator's just-typed queue line must survive the reconcile; \
             canonical was:\n{canonical}"
        );
        assert!(
            canonical.contains("Complete response."),
            "and the concurrent agent response must survive too; canonical was:\n{canonical}"
        );
    }

    #[test]
    fn concurrent_first_word_keeps_pending_projection_at_the_queue_prefix() {
        let work = "agent-doc uses subagents for blocked harness actions.";
        let base = format!("<!-- agent:run id=\"main\" -->\n- {work}\n<!-- /agent:run -->\n");
        let projected =
            format!("<!-- agent:run id=\"main\" -->\n- 📥 {work}\n<!-- /agent:run -->\n");
        let expected =
            format!("<!-- agent:run id=\"main\" -->\n- 📥 When {work}\n<!-- /agent:run -->\n");

        let mut hub = RelayHub::from_text(1, &base);
        hub.register(2).unwrap();
        let editor = ReplicaState::from_encoded(2, &hub.canonical_encoded_state()).unwrap();
        let editor_frontier = editor.state_vector();
        hub.apply_canonical_replace(&base, &projected).unwrap();

        let insertion = base.find(work).expect("work row");
        editor.apply_local_edit(base[..insertion].chars().count() as u32, 0, "When ");
        let update = editor.diff(&editor_frontier).unwrap();
        let packet = hub.relay_update(2, &update).unwrap();

        assert!(packet.component_isolation_reconciled);
        assert_eq!(hub.canonical_text(), expected);
        assert_eq!(
            hub.member_text(2),
            Some(expected),
            "the origin editor receives the corrective projection delta",
        );
        assert!(!hub.canonical_text().contains("When 📥"));
    }

    #[test]
    fn a_two_region_write_leaves_the_component_between_them_untouched() {
        // Direct cover for the `#exchangetypingrevert` mechanism, independent of
        // any CRDT: the spans a two-region CP write produces must not span the
        // component that sits between those regions. A single prefix/suffix peel
        // reported ONE span of 63 characters covering all of `exchange` and both
        // of its markers; those are the characters that get tombstoned, and an
        // operator insertion among them is what lands cross-component.
        let current = concat!(
            "<!-- agent:status -->\n",
            "old status line\n",
            "<!-- /agent:status -->\n",
            "<!-- agent:exchange -->\n",
            "Paragraph one.\n",
            "<!-- /agent:exchange -->\n",
            "<!-- agent:queue -->\n",
            "- do [#a]\n",
            "<!-- /agent:queue -->\n",
        );
        let content = current
            .replace("old status line", "new status line")
            .replace("- do [#a]", "- ~~do [#a]~~");

        let edits = minimal_char_span_edits(current, &content).unwrap();
        assert_eq!(edits.len(), 2, "one span per changed region, got {edits:?}");
        for (offset, delete_len, _) in &edits {
            let span = *offset as usize..(*offset + *delete_len) as usize;
            let deleted: String = current.chars().take(span.end).skip(span.start).collect();
            assert!(
                !deleted.contains("agent:exchange") && !deleted.contains("Paragraph one."),
                "an untouched component must never be inside a tombstoned span; \
                 span {span:?} deleted {deleted:?}"
            );
        }
        // Descending offset order is the caller's contract: each span addresses
        // the pre-edit text, so a lower offset must never be applied first.
        assert!(
            edits.windows(2).all(|pair| pair[0].0 > pair[1].0),
            "spans must be ordered by descending offset, got {edits:?}"
        );
    }

    #[test]
    fn a_whole_document_cp_write_stays_linear_on_a_realistic_session_document() {
        // The live sighting was a 60KB / ~800-line document. Myers is O(N*D), so
        // the head/tail peel is what keeps a whole-document image cheap; without
        // it a full rewrite would hand Myers the entire file.
        let mut base = String::new();
        for component in ["status", "exchange", "backlog", "queue"] {
            base.push_str(&format!("<!-- agent:{component} -->\n"));
            for line in 0..200 {
                base.push_str(&format!(
                    "{component} line {line} with some realistic prose\n"
                ));
            }
            base.push_str(&format!("<!-- /agent:{component} -->\n"));
        }
        let two_region = base
            .replace("status line 0 ", "status line 0 REWRITTEN ")
            .replace("queue line 199 ", "queue line 199 STRUCK ");

        let started = std::time::Instant::now();
        let edits = minimal_char_span_edits(&base, &two_region).unwrap();
        let elapsed = started.elapsed();

        assert_eq!(edits.len(), 2, "got {edits:?}");
        let touched: usize = edits
            .iter()
            .map(|(_, delete_len, _)| *delete_len as usize)
            .sum();
        assert!(
            touched < 60,
            "a two-word change in a {}-char document must touch a handful of characters, not {touched}",
            base.chars().count()
        );
        // `#citimingflake`: the algorithmic property -- a two-word edit must not
        // rewrite the document -- is already pinned by `touched < 60` above, which
        // is machine-independent. This bound only needs to catch a pathological
        // whole-document recompute, so it must not double as a speed benchmark on
        // a shared runner.
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "whole-document span computation took {elapsed:?}"
        );
    }

    #[test]
    fn split_spans_reproduce_the_target_text_exactly() {
        // Splitting the edit must stay a faithful replacement, including the
        // cases line-granularity makes easy to get wrong: no trailing newline,
        // pure insert, pure delete, and multi-byte characters ahead of the span.
        for (current, content) in [
            ("a\nb\nc\n", "a\nB\nc\n"),
            ("a\nb\nc", "a\nb\nc\nd"),
            ("a\nb\nc\n", "a\nc\n"),
            ("a\nb\n", "a\nb\nc\nd\n"),
            ("", "fresh\n"),
            ("gone\n", ""),
            ("— em\nkeep\n— dash\n", "— EM\nkeep\n— DASH\n"),
            ("one line no newline", "one line no newlines"),
        ] {
            let mut chars: Vec<char> = current.chars().collect();
            for (offset, delete_len, insert) in minimal_char_span_edits(current, content).unwrap() {
                let at = offset as usize;
                chars.splice(at..at + delete_len as usize, insert.chars());
            }
            assert_eq!(
                chars.into_iter().collect::<String>(),
                content,
                "replaying the spans of {current:?} -> {content:?} must reproduce the target"
            );
        }
    }

    #[test]
    fn a_multikilobyte_row_rewrite_is_one_replacement_span() {
        let filler = "k".repeat(3_000);
        let current_row = format!("- keep {filler}");
        let content_row = format!("- keep {}CHANGED", "k".repeat(2_992));
        let current = format!("before\n{current_row}\nafter\n");
        let content = format!("before\n{content_row}\nafter\n");
        let edits = minimal_char_span_edits(&current, &content).unwrap();
        assert_eq!(edits.len(), 1, "got {edits:?}");
        let (_, delete_len, insert) = &edits[0];
        assert!(
            *delete_len > 2048,
            "a multi-kilobyte row is the whole row, not a character peel; delete_len={delete_len}"
        );
        assert_eq!(insert.as_str(), format!("{content_row}\n"));
        let mut chars: Vec<char> = current.chars().collect();
        for (offset, delete_len, insert) in &edits {
            let at = *offset as usize;
            chars.splice(at..at + *delete_len as usize, insert.chars());
        }
        assert_eq!(chars.into_iter().collect::<String>(), content);
    }

    #[test]
    fn a_bugs_sized_two_region_write_stays_on_component_spans() {
        let mut base = String::new();
        let mut line_no = 0usize;
        for component in ["status", "exchange", "backlog", "queue"] {
            base.push_str(&format!("<!-- agent:{component} -->\n"));
            for _ in 0..900 {
                line_no += 1;
                base.push_str(&format!(
                    "{component} line {line_no} unique prose for the session document\n"
                ));
            }
            base.push_str(&format!("<!-- /agent:{component} -->\n"));
        }
        assert!(
            base.len() > 64 * 1024,
            "fixture must exceed the line-Myers bound, got {}",
            base.len()
        );
        let status_line = base
            .lines()
            .find(|line| line.starts_with("status line "))
            .unwrap()
            .to_string();
        let queue_line = base
            .lines()
            .rev()
            .find(|line| line.starts_with("queue line "))
            .unwrap()
            .to_string();
        let edited = base
            .replace(&status_line, &format!("{status_line} REWRITTEN"))
            .replace(&queue_line, &format!("{queue_line} STRUCK"));
        let started = std::time::Instant::now();
        let edits = minimal_char_span_edits(&base, &edited).unwrap();
        let elapsed = started.elapsed();
        assert_eq!(edits.len(), 2, "got {edits:?}");
        let touched: usize = edits
            .iter()
            .map(|(_, delete_len, _)| *delete_len as usize)
            .sum();
        assert!(
            touched < 200,
            "two small edits in a {}-byte document touched {touched} characters",
            base.len()
        );
        for (offset, delete_len, _) in &edits {
            let span = *offset as usize..(*offset + *delete_len) as usize;
            let deleted: String = base.chars().take(span.end).skip(span.start).collect();
            assert!(
                !deleted.contains("exchange line"),
                "the untouched exchange must stay out of the tombstone; deleted {deleted:?}"
            );
        }
        let mut chars: Vec<char> = base.chars().collect();
        for (offset, delete_len, insert) in &edits {
            let at = *offset as usize;
            chars.splice(at..at + *delete_len as usize, insert.chars());
        }
        assert_eq!(chars.into_iter().collect::<String>(), edited);
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "span computation took {elapsed:?}"
        );
    }

    #[test]
    fn a_two_region_cp_write_must_not_tombstone_the_untouched_component_between_them() {
        // `#exchangetypingrevert`. `queue_maintenance` rewrites the whole
        // document: it strikes a queue line AND rewrites status, two disjoint
        // regions with `exchange` sitting between them. A single-span edit
        // covers everything from the first differing char to the last — so every character of the
        // untouched exchange, and both of its component markers, is tombstoned
        // and re-inserted. An operator insertion made concurrently inside that
        // span is then anchored among tombstones, and the raw union materializes
        // it on the far side of a component marker.
        let base = concat!(
            "<!-- agent:status -->\n",
            "old status line\n",
            "<!-- /agent:status -->\n",
            "<!-- agent:exchange -->\n",
            "Paragraph one.\n",
            "<!-- /agent:exchange -->\n",
            "<!-- agent:queue -->\n",
            "- do [#a]\n",
            "<!-- /agent:queue -->\n",
        );
        let cp_write = concat!(
            "<!-- agent:status -->\n",
            "new status line\n",
            "<!-- /agent:status -->\n",
            "<!-- agent:exchange -->\n",
            "Paragraph one.\n",
            "<!-- /agent:exchange -->\n",
            "<!-- agent:queue -->\n",
            "- ~~do [#a]~~\n",
            "<!-- /agent:queue -->\n",
        );

        let mut hub = RelayHub::from_text(1, base);
        hub.register(2).unwrap();
        let editor = ReplicaState::from_encoded(2, &hub.canonical_encoded_state()).unwrap();
        let editor_frontier = editor.state_vector();

        // The operator types inside `exchange` from the pre-write projection, at
        // the same moment the CP publishes its two-region write.
        let caret = base.find("Paragraph one.").unwrap() + "Paragraph one.".len();
        editor.apply_local_edit(base[..caret].chars().count() as u32, 0, " typed");
        let update = editor.diff(&editor_frontier).unwrap();

        hub.apply_canonical_replace(base, cp_write).unwrap();
        let packet = hub.relay_update(2, &update).unwrap();

        let canonical = hub.canonical_text();
        assert!(
            canonical.contains("Paragraph one. typed"),
            "the operator's just-typed exchange text must survive a CP write that \
             did not touch exchange at all; canonical was:\n{canonical}"
        );
        assert!(
            !packet.component_isolation_reconciled,
            "a CP write that left exchange byte-identical must not force a \
             cross-component isolation reconcile; canonical was:\n{canonical}"
        );
    }

    #[test]
    fn notes_delete_cannot_splice_a_concurrent_exchange_response() {
        let base = concat!(
            "<!-- agent:exchange -->\n",
            "Prompt.\n",
            "<!-- /agent:exchange -->\n",
            "<!-- agent:notes -->\n",
            "scratch\n",
            "<!-- /agent:notes -->\n",
            "<!-- agent:queue -->\n",
            "- do [#old]\n",
            "<!-- /agent:queue -->\n",
        );
        let agent_write = concat!(
            "<!-- agent:exchange -->\n",
            "Prompt.\n\n### Re: prompt — codex\n\nComplete response.\n",
            "<!-- /agent:exchange -->\n",
            "<!-- agent:notes -->\n",
            "scratch\n",
            "<!-- /agent:notes -->\n",
            "<!-- agent:queue -->\n",
            "- do [#old]\n",
            "- do [#next]\n",
            "<!-- /agent:queue -->\n",
        );
        let expected = concat!(
            "<!-- agent:exchange -->\n",
            "Prompt.\n\n### Re: prompt — codex\n\nComplete response.\n",
            "<!-- /agent:exchange -->\n",
            "<!-- agent:notes -->\n",
            "<!-- /agent:notes -->\n",
            "<!-- agent:queue -->\n",
            "- do [#old]\n",
            "- do [#next]\n",
            "<!-- /agent:queue -->\n",
        );

        let mut hub = RelayHub::from_text(1, base);
        hub.register(2).unwrap();
        hub.register(3).unwrap();
        let editor = ReplicaState::from_encoded(2, &hub.canonical_encoded_state()).unwrap();
        let editor_frontier = editor.state_vector();

        // The CP write spans exchange through queue, while the editor still sees
        // the prior projection and deletes only notes.
        hub.apply_canonical_replace(base, agent_write).unwrap();
        let scratch = base.find("scratch\n").unwrap();
        editor.apply_local_edit(
            base[..scratch].chars().count() as u32,
            "scratch\n".chars().count() as u32,
            "",
        );
        let update = editor.diff(&editor_frontier).unwrap();

        let packet = hub.relay_update(2, &update).unwrap();

        let canonical = hub.canonical_text();
        assert_eq!(canonical, expected);
        let notes = canonical
            .split("<!-- agent:notes -->")
            .nth(1)
            .and_then(|body| body.split("<!-- /agent:notes -->").next())
            .unwrap();
        assert!(!notes.contains("Complete response."));
        // `#exchangetypingrevert` strengthened this guarantee rather than
        // relaxing it. The CP write above changes `exchange` and `queue` but
        // leaves `notes` byte-identical, so `minimal_char_span_edits` no longer
        // tombstones `notes` on its way from one region to the other — the
        // concurrent delete merges natively and there is nothing cross-component
        // left to splice. The reconcile is a repair, and it repairs by
        // rebootstrapping the canonical AND every member replica, which is what
        // an operator sees as their own text reverting. Never needing it is the
        // stronger outcome, so this asserts it did not run.
        assert!(
            !packet.component_isolation_reconciled,
            "the splice must be prevented at the write, not repaired after it"
        );
        assert!(
            hub.pending_rebootstrap_members().is_empty(),
            "no member may be rebootstrapped when nothing was spliced"
        );
    }

    #[test]
    fn replacement_rotates_lineage_and_quarantines_stale_durable_deltas() {
        let mut hub = RelayHub::from_text(1, "clean\n");
        let old_lineage = hub.lineage().to_string();
        let stale_editor = ReplicaState::from_encoded(2, &hub.canonical_encoded_state()).unwrap();
        let stale_frontier = stale_editor.state_vector();
        stale_editor.apply_local_edit(6, 0, "resurrected\n");
        let stale_delta = stale_editor.diff(&stale_frontier).unwrap();

        hub.adopt_authoritative_text("rebuilt\n").unwrap();
        assert_ne!(hub.lineage(), old_lineage);
        assert_eq!(
            hub.apply_document_op_delta_in_lineage(Some(&old_lineage), &stale_delta)
                .unwrap(),
            DocumentOpDeltaOutcome::StaleLineage
        );
        assert_eq!(hub.canonical_text(), "rebuilt\n");
        assert_eq!(
            hub.apply_document_op_delta_in_lineage(None, &stale_delta)
                .unwrap(),
            DocumentOpDeltaOutcome::LegacyQuarantined
        );
        assert_eq!(hub.canonical_text(), "rebuilt\n");

        let current_lineage = hub.lineage().to_string();
        let current_editor = ReplicaState::from_encoded(3, &hub.canonical_encoded_state()).unwrap();
        let current_frontier = current_editor.state_vector();
        current_editor.apply_local_edit(8, 0, "current\n");
        let current_delta = current_editor.diff(&current_frontier).unwrap();
        assert_eq!(
            hub.apply_document_op_delta_in_lineage(Some(&current_lineage), &current_delta)
                .unwrap(),
            DocumentOpDeltaOutcome::Applied { changed: true }
        );
        assert_eq!(hub.canonical_text(), "rebuilt\ncurrent\n");
    }

    #[test]
    fn compact_epoch_discards_history_and_fences_same_text_stale_deltas() {
        let mut hub = RelayHub::from_text(1, "keep\n");
        hub.register(2).unwrap();

        let editor = ReplicaState::from_encoded(2, &hub.canonical_encoded_state()).unwrap();
        for _ in 0..64 {
            let frontier = editor.state_vector();
            editor.apply_local_edit(5, 0, "discard");
            hub.relay_update(2, &editor.diff(&frontier).unwrap())
                .unwrap();

            let frontier = editor.state_vector();
            editor.apply_local_edit(5, 7, "");
            hub.relay_update(2, &editor.diff(&frontier).unwrap())
                .unwrap();
        }
        assert_eq!(hub.canonical_text(), "keep\n");

        let old_lineage = hub.lineage().to_string();
        let old_state_len = hub.canonical_encoded_state().len();
        let stale_frontier = editor.state_vector();
        editor.apply_local_edit(5, 0, "stale\n");
        let stale_delta = editor.diff(&stale_frontier).unwrap();

        hub.compact_authoritative_epoch("keep\n").unwrap();

        assert_ne!(hub.lineage(), old_lineage);
        assert!(
            hub.canonical_encoded_state().len() < old_state_len,
            "the fresh epoch must discard accumulated insert/delete history"
        );
        assert_eq!(hub.canonical_text(), "keep\n");
        assert_eq!(hub.pending_rebootstrap_members(), vec![2]);
        assert_eq!(
            hub.apply_document_op_delta_in_lineage(Some(&old_lineage), &stale_delta)
                .unwrap(),
            DocumentOpDeltaOutcome::StaleLineage,
        );
        assert_eq!(hub.canonical_text(), "keep\n");
    }

    /// `#replicapositiondrift`: a text rebuild resets each member's hub-side
    /// mirror, but never the editor's own replica, so every member registered
    /// before it stays retired until it registers again; a member registered
    /// after it, a projection of the same text, or a consumed replace delivery
    /// does not change that.
    #[test]
    fn a_text_rebuild_retires_every_member_registered_before_it() {
        let mut hub = RelayHub::from_text(1, "- do [#a]\n");
        hub.register(2).unwrap();
        hub.register(3).unwrap();
        assert!(!hub.member_lineage_retired(2));

        hub.compact_authoritative_epoch("- do [#a]\n").unwrap();
        hub.register(4).unwrap();
        assert!(hub.member_lineage_retired(2));
        assert!(hub.member_lineage_retired(3));
        assert!(
            !hub.member_lineage_retired(4),
            "registered into the fresh epoch"
        );

        assert!(
            hub.clear_rebootstrap(2),
            "the replace delivery was consumed"
        );
        hub.observe_delivery_projection(2, &content_hash("- do [#a]\n"))
            .unwrap();
        assert!(
            hub.member_lineage_retired(2),
            "a replace or an equal visible text proves the buffer, not the replica history"
        );

        assert!(hub.renew_member_lineage(2), "a full re-register renews it");
        assert!(!hub.member_lineage_retired(2));
        assert!(hub.deregister(3));
        assert!(!hub.member_lineage_retired(3));

        hub.adopt_authoritative_text("- ~~do [#a]~~\n").unwrap();
        assert!(hub.member_lineage_retired(2), "every rebuild retires again");
        assert!(hub.member_lineage_retired(4));

        hub.register(5).unwrap();
        assert!(
            hub.reconcile_canonical_against_baseline("- reverted on disk\n")
                .unwrap(),
            "an out-of-band disk correction rebuilds the canonical from text"
        );
        assert!(hub.member_lineage_retired(5));
    }

    #[test]
    fn compact_epoch_request_settles_on_final_visible_projection() {
        let mut hub = RelayHub::from_text(1, "keep\n");
        hub.register(2).unwrap();
        hub.register(3).unwrap();
        let editor = ReplicaState::from_encoded(2, &hub.canonical_encoded_state()).unwrap();
        let frontier = editor.state_vector();
        editor.apply_local_edit(5, 0, "next\n");
        hub.relay_update_capture(2, &editor.diff(&frontier).unwrap())
            .unwrap();
        let prior_lineage = hub.lineage().to_string();

        assert!(
            !hub.request_authoritative_epoch_compaction().unwrap(),
            "the queued peer delivery must retain the fence request"
        );
        assert!(hub.compact_epoch_requested());
        assert_eq!(hub.lineage(), prior_lineage);

        assert!(
            hub.observe_delivery_projection(3, &content_hash("keep\nnext\n"))
                .unwrap()
        );

        assert!(!hub.compact_epoch_requested());
        assert_ne!(hub.lineage(), prior_lineage);
        assert_eq!(hub.canonical_text(), "keep\nnext\n");
        assert_eq!(hub.pending_rebootstrap_members(), vec![2, 3]);
    }

    #[test]
    fn automatic_history_compaction_bounds_visible_single_replica_churn() {
        let mut hub = RelayHub::from_text(1, "keep\n");
        hub.register(2).unwrap();
        let editor = ReplicaState::from_encoded(2, &hub.canonical_encoded_state()).unwrap();
        for _ in 0..64 {
            let frontier = editor.state_vector();
            editor.apply_local_edit(5, 0, "discard");
            hub.relay_update(2, &editor.diff(&frontier).unwrap())
                .unwrap();
            let frontier = editor.state_vector();
            editor.apply_local_edit(5, 7, "");
            hub.relay_update(2, &editor.diff(&frontier).unwrap())
                .unwrap();
        }
        let prior_lineage = hub.lineage().to_string();
        let before_bytes = hub.canonical_encoded_state().len();

        let compacted = hub
            .compact_oversized_history_with_limit(1)
            .unwrap()
            .expect("the oversized visible history should compact");

        assert_eq!(hub.canonical_text(), "keep\n");
        assert_ne!(hub.lineage(), prior_lineage);
        assert_eq!(compacted.before_bytes, before_bytes);
        assert!(compacted.after_bytes < compacted.before_bytes);
        assert_eq!(hub.pending_rebootstrap_members(), vec![2]);
    }

    /// Replace the first `old` in the editor's own replica and return the
    /// update it publishes.
    fn editor_rewrite(editor: &ReplicaState, old: &str, new: &str) -> Vec<u8> {
        let text = editor.text();
        let at = text[..text.find(old).unwrap()].chars().count();
        let frontier = editor.state_vector();
        editor.apply_local_edit(
            u32::try_from(at).unwrap(),
            u32::try_from(old.chars().count()).unwrap(),
            new,
        );
        editor.diff(&frontier).unwrap()
    }

    /// `#q-2ee6b28990cc`: the editor keeps typing in the history a
    /// compaction just retired. Each rewrite of the row replaces it, across
    /// several compactions, and a separate row that reads like an earlier
    /// rewrite is not touched.
    #[test]
    fn row_rewrites_across_history_compactions_leave_one_row() {
        let mut hub = RelayHub::from_text(1, "- before\n- rewrite 04\n- tail\n");
        hub.register(2).unwrap();
        hub.register(3).unwrap();
        let editor = ReplicaState::from_encoded(2, &hub.canonical_encoded_state()).unwrap();
        let mut row = "- before\n".to_string();
        for index in 1..=18 {
            let next = format!("- rewrite {index:02}\n");
            // The first occurrence is always the rewritten row.
            let update = editor_rewrite(&editor, &row, &next);
            hub.relay_update(2, &update).unwrap();
            row = next;
            assert_eq!(hub.canonical_text(), editor.text(), "rewrite {index}");
            if matches!(index, 4 | 9 | 15) {
                let text = hub.canonical_text();
                hub.compact_authoritative_epoch(&text).unwrap();
            }
        }
        assert_eq!(hub.canonical_text(), "- rewrite 18\n- rewrite 04\n- tail\n");
        assert_eq!(hub.member_text(3).unwrap(), hub.canonical_text());
        assert!(
            hub.member_lineage_retired(2),
            "an accepted edit does not renew the editor's history"
        );
        // The editor re-registers and keeps typing in the current history.
        hub.reconnect(2).unwrap();
        assert!(hub.renew_member_lineage(2));
        let editor = ReplicaState::from_encoded(2, &hub.canonical_encoded_state()).unwrap();
        hub.relay_update(2, &editor_rewrite(&editor, "rewrite 18", "last"))
            .unwrap();
        assert_eq!(hub.canonical_text(), "- last\n- rewrite 04\n- tail\n");
    }

    /// `#q-2ee6b28990cc`: compacting the history of unsaved text does
    /// not save it. The hub keeps the disk revision as its baseline, so it is
    /// not evicted as clean when the editor re-registers, and the unchanged
    /// disk is not taken for a correction.
    #[test]
    fn automatic_compaction_of_unsaved_text_keeps_the_committed_baseline() {
        let mut hub = RelayHub::from_text(1, "- saved\n");
        hub.record_committed_baseline("- saved\n");
        hub.register(2).unwrap();
        let editor = ReplicaState::from_encoded(2, &hub.canonical_encoded_state()).unwrap();
        // As long as the saved row: a fresh history numbers its characters from
        // the start, so equal lengths must not read as equal texts.
        hub.relay_update(2, &editor_rewrite(&editor, "saved", "typed"))
            .unwrap();
        hub.compact_oversized_history_with_limit(1)
            .unwrap()
            .expect("the visible history should compact");
        assert_eq!(hub.last_committed_text_for_test(), Some("- saved\n"));
        assert!(
            !hub.reconcile_canonical_against_baseline("- saved\n")
                .unwrap()
        );
        hub.clear_rebootstrap(2);
        hub.deregister(2);
        assert!(!hub.is_safe_to_evict(), "the only copy of unsaved text");
        assert_eq!(hub.canonical_text(), "- typed\n");
    }

    /// `#q-2ee6b28990cc`: rows an operator adds after a compaction are
    /// separate rows, however similar.
    #[test]
    fn similar_rows_typed_after_a_compaction_stay_separate() {
        let mut hub = RelayHub::from_text(1, "- same\n");
        hub.register(2).unwrap();
        let editor = ReplicaState::from_encoded(2, &hub.canonical_encoded_state()).unwrap();
        hub.compact_authoritative_epoch("- same\n").unwrap();
        for _ in 0..2 {
            hub.relay_update(2, &editor_rewrite(&editor, "- same\n", "- same\n- same\n"))
                .unwrap();
        }
        assert_eq!(hub.canonical_text(), "- same\n- same\n- same\n");
    }

    /// `#q-2ee6b28990cc`: a controller write made after the rebuild, which
    /// the retired editor cannot have seen, survives the editor's next edit,
    /// and so does the changed text of the rebuild itself.
    #[test]
    fn a_retired_edit_merges_with_text_the_editor_has_not_seen() {
        let mut hub = RelayHub::from_text(1, "- alpha\n- beta\n- gamma\n");
        hub.register(2).unwrap();
        let editor = ReplicaState::from_encoded(2, &hub.canonical_encoded_state()).unwrap();
        hub.adopt_authoritative_text("- alpha\n- beta\n- GAMMA\n")
            .unwrap();
        hub.apply_canonical_replace(
            "- alpha\n- beta\n- GAMMA\n",
            "- alpha\n- beta\n- GAMMA\n- agent\n",
        )
        .unwrap();
        hub.relay_update(2, &editor_rewrite(&editor, "- alpha\n", "- ALPHA\n"))
            .unwrap();
        assert_eq!(hub.canonical_text(), "- ALPHA\n- beta\n- GAMMA\n- agent\n");
    }

    /// `#q-2ee6b28990cc`: an editor that shows the replace delivery
    /// through its retired replica restates canonical text, which must not land
    /// a second time.
    #[test]
    fn a_replace_installed_in_a_retired_replica_publishes_nothing() {
        let mut hub = RelayHub::from_text(1, "- alpha\n");
        hub.register(2).unwrap();
        let editor = ReplicaState::from_encoded(2, &hub.canonical_encoded_state()).unwrap();
        hub.compact_authoritative_epoch("- alpha\n").unwrap();
        let written = "- alpha\n- agent\n";
        hub.apply_canonical_replace("- alpha\n", written).unwrap();
        hub.relay_update(2, &editor_rewrite(&editor, "- alpha\n", written))
            .unwrap();
        assert_eq!(hub.canonical_text(), written);
        hub.relay_update(2, &editor_rewrite(&editor, "- agent\n", "- typed\n"))
            .unwrap();
        assert_eq!(hub.canonical_text(), "- alpha\n- typed\n");
    }

    /// `#q-2ee6b28990cc`: when the rebuild changed the very text the
    /// operator edits, no clean merge exists. The update is refused, the
    /// canonical stays, no later update from that history is taken without
    /// the refused one, and no replace delivery may roll the buffer back.
    #[test]
    fn an_edit_of_rebuilt_text_is_refused_until_the_editor_registers_again() {
        let mut hub = RelayHub::from_text(1, "- alpha\n- beta\n");
        hub.register(2).unwrap();
        let editor = ReplicaState::from_encoded(2, &hub.canonical_encoded_state()).unwrap();
        hub.adopt_authoritative_text("- rebuilt\n- beta\n").unwrap();
        for (old, new) in [("- alpha\n", "- typed\n"), ("- beta\n", "- BETA\n")] {
            let error = hub
                .relay_update(2, &editor_rewrite(&editor, old, new))
                .unwrap_err();
            assert!(error.is::<RetiredHistoryEdit>(), "{error:#}");
        }
        assert_eq!(hub.canonical_text(), "- rebuilt\n- beta\n");
        assert!(hub.member_lineage_retired(2));
        assert!(hub.pending_rebootstrap_members().is_empty());
    }

    /// `#q-2ee6b28990cc`: the out-of-band disk rebuild retires histories
    /// the same way.
    #[test]
    fn a_rewrite_after_a_disk_rebuild_replaces_the_row() {
        let mut hub = RelayHub::from_text(1, "- row\n- tail\n");
        hub.record_committed_baseline("- row\n- tail\n");
        hub.register(2).unwrap();
        let editor = ReplicaState::from_encoded(2, &hub.canonical_encoded_state()).unwrap();
        assert!(
            hub.reconcile_canonical_against_baseline("- row\n- fixed\n")
                .unwrap()
        );
        hub.relay_update(2, &editor_rewrite(&editor, "- row\n", "- one\n"))
            .unwrap();
        hub.relay_update(2, &editor_rewrite(&editor, "- one\n", "- two\n"))
            .unwrap();
        assert_eq!(hub.canonical_text(), "- two\n- fixed\n");
    }

    #[test]
    fn automatic_history_compaction_waits_for_visible_peer_delivery() {
        let mut hub = RelayHub::from_text(1, "keep\n");
        hub.register(2).unwrap();
        hub.register(3).unwrap();
        let editor = ReplicaState::from_encoded(2, &hub.canonical_encoded_state()).unwrap();
        let frontier = editor.state_vector();
        editor.apply_local_edit(5, 0, "next\n");
        hub.relay_update(2, &editor.diff(&frontier).unwrap())
            .unwrap();
        let prior_lineage = hub.lineage().to_string();

        assert_eq!(hub.compact_oversized_history_with_limit(1).unwrap(), None);
        assert_eq!(hub.lineage(), prior_lineage);
        assert!(hub.compact_epoch_requested());
        assert!(hub.automatic_history_compaction_requested());

        assert!(
            hub.observe_delivery_projection(3, &content_hash("keep\nnext\n"))
                .unwrap()
        );

        assert_ne!(hub.lineage(), prior_lineage);
        assert_eq!(hub.canonical_text(), "keep\nnext\n");
        assert!(!hub.compact_epoch_requested());
        assert!(!hub.automatic_history_compaction_requested());
        assert_eq!(hub.pending_rebootstrap_members(), vec![2, 3]);
    }

    #[test]
    fn apply_document_op_delta_feeds_canonical_with_no_live_editors() {
        // The `live_editors == 0` freeze fix (`#docop-plane`, P2): a durably-replicated
        // document-op delta feeds the canonical even though NO editor member is
        // registered — the phantom-lease case where the member `relay_update` path is
        // dead and the canonical used to go stale (the `#sy71`-class resurrection).
        let mut hub = RelayHub::from_text(1, "hello\n");
        assert_eq!(
            hub.live_count(),
            0,
            "no members registered — the phantom-lease case"
        );

        // A connected plugin bootstraps a replica from the canonical snapshot (shared
        // OpIds) and makes the operator's edit — what the durable document-op push carries.
        let editor = ReplicaState::from_encoded(2, &hub.canonical_encoded_state()).unwrap();
        let base_vv = editor.state_vector(); // == canonical's frontier (bootstrapped from it)
        editor.apply_local_edit(5, 0, " world"); // "hello\n" -> "hello world\n"
        let delta = editor.diff(&base_vv).unwrap(); // just the operator's new ops

        // The member relay path can't help (live_editors == 0); the document-op fold does.
        let packet = hub.apply_document_op_delta(&delta).unwrap();
        assert_eq!(
            packet.targets,
            Vec::<u64>::new(),
            "no live members to broadcast to"
        );
        assert_eq!(
            hub.canonical_text(),
            "hello world\n",
            "canonical fed the operator's delta despite live_editors == 0 — never frozen"
        );

        // Idempotent: a duplicate frame (at-least-once redelivery) is a no-op.
        hub.apply_document_op_delta(&delta).unwrap();
        assert_eq!(hub.canonical_text(), "hello world\n");
    }

    /// `#keystrokeproportional`: each operator keystroke reaches the canonical
    /// as one durable document-op delta. The fold checks the structure of the
    /// canonical before the delta and of the candidate after it; the "before" is
    /// exactly the previous keystroke's candidate, so a steady typing burst must
    /// pay one whole-document structural check per keystroke, not two. (The
    /// document is above the structural memo's floor but kept smaller than the
    /// 1 MB production document so the debug-build CRDT seed stays quick.)
    #[test]
    fn document_op_keystrokes_pay_one_structural_check_each() {
        let mut text = String::from(
            "<!-- agent:queue -->\n- ship it\n<!-- /agent:queue -->\n\n<!-- agent:exchange -->\n",
        );
        let mut index = 0usize;
        while text.len() < 4 * element::STRUCTURAL_CORRUPTION_MEMO_MIN_BYTES {
            text.push_str(&format!("### Re: row {index}\n\nProse number {index}.\n\n"));
            index += 1;
        }
        text.push_str("<!-- /agent:exchange -->\n");
        let mut hub = RelayHub::from_text(1, &text);
        let editor = ReplicaState::from_encoded(2, &hub.canonical_encoded_state()).unwrap();
        let offset = u32::try_from(text.find("Prose number 40.").unwrap()).unwrap();
        let mut per_keystroke = Vec::new();
        for keystroke in 0..4u32 {
            let frontier = editor.state_vector();
            editor.apply_local_edit(offset + keystroke, 0, "x");
            let delta = editor.diff(&frontier).unwrap();
            let before = element::structural_corruption_evaluations_on_this_thread();
            hub.apply_document_op_delta(&delta).unwrap();
            per_keystroke
                .push(element::structural_corruption_evaluations_on_this_thread() - before);
        }
        assert_eq!(hub.canonical_text(), editor.text());
        assert!(
            per_keystroke[1..].iter().all(|&checks| checks <= 1),
            "steady typing must run at most one whole-document structural check per keystroke: {per_keystroke:?}"
        );
    }

    #[test]
    fn document_op_delta_rehomes_queue_text_spliced_into_close_marker() {
        let base = concat!("<!-- agent:queue -->\n", "<!-- /agent:queue -->\n",);
        let mut hub = RelayHub::from_text(1, base);
        let editor = ReplicaState::from_encoded(2, &hub.canonical_encoded_state()).unwrap();
        let frontier = editor.state_vector();
        let marker = base.find("<!-- /agent:queue -->").unwrap();
        let stale_offset = (marker + "<!-- /ag".len()) as u32;
        editor.apply_local_edit(stale_offset, 0, "- Continue the sample smoke tests.");
        let delta = editor.diff(&frontier).unwrap();

        hub.apply_document_op_delta(&delta).unwrap();

        let expected = concat!(
            "<!-- agent:queue -->\n",
            "- Continue the sample smoke tests.\n",
            "<!-- /agent:queue -->\n",
        );
        assert_eq!(hub.canonical_text(), expected);
        assert_eq!(
            element::structural_corruption_reason(&hub.canonical_text()),
            None
        );

        // At-least-once delivery remains idempotent after the canonical repair.
        hub.apply_document_op_delta(&delta).unwrap();
        assert_eq!(hub.canonical_text(), expected);
    }

    #[test]
    fn document_op_delta_repairs_one_splice_inside_a_multi_edit_batch() {
        let base = concat!(
            "<!-- agent:queue -->\n",
            "<!-- /agent:queue -->\n",
            "<!-- agent:notes -->\n",
            "<!-- /agent:notes -->\n",
        );
        let mut hub = RelayHub::from_text(1, base);
        let editor = ReplicaState::from_encoded(2, &hub.canonical_encoded_state()).unwrap();
        let frontier = editor.state_vector();

        let marker = base.find("<!-- /agent:queue -->").unwrap();
        let stale_offset = base[..marker + "<!-- /ag".len()].chars().count() as u32;
        editor.apply_local_edit(stale_offset, 0, "- Preserve this operator request.");
        let notes = editor.text().find("<!-- /agent:notes -->").unwrap();
        let notes_offset = editor.text()[..notes].chars().count() as u32;
        editor.apply_local_edit(notes_offset, 0, "Independent note.\n");
        let delta = editor.diff(&frontier).unwrap();

        hub.apply_document_op_delta(&delta).unwrap();

        assert_eq!(
            hub.canonical_text(),
            concat!(
                "<!-- agent:queue -->\n",
                "- Preserve this operator request.\n",
                "<!-- /agent:queue -->\n",
                "<!-- agent:notes -->\n",
                "Independent note.\n",
                "<!-- /agent:notes -->\n",
            )
        );
        assert_eq!(
            element::structural_corruption_reason(&hub.canonical_text()),
            None
        );
    }

    #[test]
    fn matching_lineage_structural_rejection_is_terminally_quarantined() {
        let base = concat!(
            "<!-- agent:exchange -->\n",
            "Prompt.\n",
            "<!-- /agent:exchange -->\n",
        );
        let mut hub = RelayHub::from_text(1, base);
        hub.register(2).unwrap();
        let lineage = hub.lineage().to_string();
        let editor = ReplicaState::from_encoded(2, &hub.canonical_encoded_state()).unwrap();
        let frontier = editor.state_vector();
        let marker = base.find("<!-- /agent:exchange -->").unwrap();
        let stale_offset = base[..marker + "<!-- /ag".len()].chars().count() as u32;
        editor.apply_local_edit(stale_offset, 0, "unsafe");
        let delta = editor.diff(&frontier).unwrap();

        assert_eq!(
            hub.apply_document_op_delta_in_lineage(Some(&lineage), &delta)
                .unwrap(),
            DocumentOpDeltaOutcome::StructuralQuarantined,
        );
        assert_eq!(hub.canonical_text(), base);

        let fence = hub
            .fence_registered_document_op_origins([2])
            .expect("quarantine fences the causal origin");
        assert_eq!(fence.registered_origins, 1);
        assert_eq!(fence.projections_queued, 1);
        assert!(hub.awaits_canonical_projection(2));
    }

    /// `#lazily-hot-path` Theme A — THE property that makes the witness usable as a
    /// suppression key: with no member, queue, or liveness write, repeated reads
    /// report the same version. A witness whose version moved on every read would
    /// still be "correct" but would suppress nothing, leaving the retry loops it
    /// exists to replace exactly as expensive as before.
    #[test]
    fn delivery_convergence_witness_version_is_stable_while_nothing_changes() {
        let mut hub = RelayHub::new(1);
        hub.register(2).unwrap();

        let first = hub.delivery_convergence_witness();
        let second = hub.delivery_convergence_witness();
        // Reads that go through the fold (and therefore through the liveness cells)
        // must not themselves count as changes.
        let _ = hub.delivery_converged();
        let _ = hub.live_count();
        let third = hub.delivery_convergence_witness();

        assert_eq!(first, second);
        assert_eq!(first, third);
        assert!(first.converged, "a registered member with no pending work");
    }

    #[test]
    fn delivery_convergence_subscription_coalesces_to_the_latest_epoch() {
        let hub = RelayHub::new(1);
        let subscription = hub.delivery_convergence_subscription();
        let before = hub.delivery_convergence_witness().version;

        hub.bump_delivery_epoch();
        hub.bump_delivery_epoch();
        let after = hub.delivery_convergence_witness().version;

        assert_ne!(after, before);
        assert!(
            subscription.wait_for_change(before, Duration::ZERO),
            "the coalesced ThreadSafeQueue notification must retain the newest epoch"
        );
        assert!(
            !subscription.wait_for_change(after, Duration::ZERO),
            "an unchanged cursor must not manufacture a notification"
        );
    }

    #[test]
    fn delivery_convergence_subscription_cannot_miss_publish_before_wait() {
        let hub = RelayHub::new(1);
        let subscription = hub.delivery_convergence_subscription();
        let before = hub.delivery_convergence_witness().version;
        hub.bump_delivery_epoch();

        assert!(
            subscription.wait_for_change(before, Duration::from_secs(1)),
            "the retained queue head closes the observe-then-park race"
        );
    }

    #[test]
    fn delivery_convergence_subscription_wakes_a_parked_waiter() {
        let hub = RelayHub::new(1);
        let subscription = hub.delivery_convergence_subscription();
        let before = hub.delivery_convergence_witness().version;
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            ready_tx.send(()).unwrap();
            subscription.wait_for_change(before, Duration::from_secs(1))
        });

        ready_rx.recv().unwrap();
        hub.bump_delivery_epoch();

        assert!(
            waiter.join().unwrap(),
            "the convergence-cell publish must wake the waiter"
        );
    }

    /// The version advances at every write that can change the fold's answer, so a
    /// consumer holding an old witness is never told "nothing changed" while
    /// convergence actually moved.
    #[test]
    fn delivery_convergence_witness_version_advances_on_every_fold_input() {
        let mut hub = RelayHub::new(1);
        hub.register(2).unwrap();
        hub.register(3).unwrap();

        let after_register = hub.delivery_convergence_witness();
        assert!(after_register.converged);

        let editor2 = ReplicaState::from_encoded(2, &hub.canonical_encoded_state()).unwrap();
        editor2.apply_local_edit(0, 0, "needs-ack");
        let update = editor2.diff(&ReplicaState::new(99).state_vector()).unwrap();
        hub.relay_update(2, &update).unwrap();

        let after_enqueue = hub.delivery_convergence_witness();
        assert_ne!(
            after_enqueue.version, after_register.version,
            "queueing an unacked update must advance the version"
        );
        assert!(!after_enqueue.converged);
        assert_eq!(after_enqueue.converged, hub.delivery_converged());

        let pending = hub.pending_updates(3).unwrap();
        hub.ack_delivery(3, &pending[0].patch_id, pending[0].generation)
            .unwrap();

        let after_ack = hub.delivery_convergence_witness();
        assert_ne!(
            after_ack.version, after_enqueue.version,
            "draining an ACKed update must advance the version"
        );
        assert!(after_ack.converged);

        // A liveness transition changes which members the fold considers, so it is a
        // fold input even though no queue moved.
        hub.disconnect(3);
        let after_disconnect = hub.delivery_convergence_witness();
        assert_ne!(
            after_disconnect.version, after_ack.version,
            "a liveness transition must advance the version"
        );
        assert_eq!(after_disconnect.converged, hub.delivery_converged());
    }

    /// An unacked delivery to a member that then disconnects converges (the fold cuts
    /// to live members) — and the witness must report that transition, not a stale
    /// "still waiting" answer.
    #[test]
    fn delivery_convergence_witness_tracks_the_live_cut_not_the_queue_alone() {
        let mut hub = RelayHub::new(1);
        hub.register(2).unwrap();
        hub.register(3).unwrap();

        let editor2 = ReplicaState::from_encoded(2, &hub.canonical_encoded_state()).unwrap();
        editor2.apply_local_edit(0, 0, "unacked");
        let update = editor2.diff(&ReplicaState::new(99).state_vector()).unwrap();
        hub.relay_update(2, &update).unwrap();

        let blocked = hub.delivery_convergence_witness();
        assert!(!blocked.converged);

        hub.disconnect(3);
        let after = hub.delivery_convergence_witness();
        assert_ne!(after.version, blocked.version);
        assert!(
            after.converged,
            "a disconnected member is outside the live convergence cut"
        );
        assert_eq!(after.converged, hub.delivery_converged());
    }

    #[test]
    fn relay_update_requires_target_ack_before_delivery_converges() {
        let mut hub = RelayHub::new(1);
        hub.register(2).unwrap();
        hub.register(3).unwrap();

        let editor2 = ReplicaState::from_encoded(2, &hub.canonical_encoded_state()).unwrap();
        editor2.apply_local_edit(0, 0, "needs-ack");
        let update = editor2.diff(&ReplicaState::new(99).state_vector()).unwrap();

        let packet = hub.relay_update(2, &update).unwrap();
        assert_eq!(packet.targets, vec![3]);
        assert!(
            !hub.delivery_converged(),
            "a live target with an unacked delivery blocks convergence"
        );

        let pending = hub.pending_updates(3).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].origin, 2);
        assert_eq!(pending[0].target, 3);
        assert_eq!(pending[0].generation, 1);
        assert!(pending[0].patch_id.starts_with("crdt:2:3:1"));

        assert!(
            hub.ack_delivery(3, &pending[0].patch_id, pending[0].generation)
                .unwrap()
        );
        assert!(hub.pending_updates(3).unwrap().is_empty());
        assert!(hub.delivery_converged());

        let snapshot = hub.delivery_snapshot();
        let target = snapshot
            .iter()
            .find(|entry| entry.client_id == 3)
            .expect("target delivery snapshot");
        assert_eq!(target.current_generation, 1);
        assert_eq!(target.last_ack_generation, 1);
    }

    /// `#pullnoackdeadlock`: a replica that pulls forever and never ACKs must
    /// stop holding the delivery barrier.
    ///
    /// Observed 2026-08-09 on `tasks/agent-doc/agent-doc-bugs2.md`: editor
    /// client `5162727547735464` re-pulled `current_generation=5
    /// last_ack_generation=4` at ~2/s indefinitely — 23372
    /// `delivery_converged=false` observations, zero ACKs — which wedged every
    /// write behind the delivery barrier and made preflight refuse admission
    /// with `Lazily current authority remained delivery_pending`. `is_live` only
    /// flips on explicit disconnect, so the existing "offline members are
    /// excluded so a slow editor cannot deadlock" escape never fired: a replica
    /// that keeps pulling is maximally live.
    #[test]
    fn a_replica_that_pulls_without_acking_stops_holding_the_barrier() {
        let mut hub = RelayHub::new(1);
        hub.register(2).unwrap();
        hub.register(3).unwrap();

        let editor2 = ReplicaState::from_encoded(2, &hub.canonical_encoded_state()).unwrap();
        editor2.apply_local_edit(0, 0, "never-acked");
        let update = editor2.diff(&ReplicaState::new(99).state_vector()).unwrap();
        hub.relay_update(2, &update).unwrap();

        assert!(
            !hub.delivery_converged(),
            "precondition: the unacked delivery blocks convergence"
        );

        // Exactly the wedge: pull the same head over and over, never ACK.
        for _ in 0..MAX_REDELIVERIES_WITHOUT_ACK {
            assert_eq!(hub.pending_updates(3).unwrap().len(), 1);
            assert!(
                !hub.delivery_converged(),
                "within the budget the barrier must still hold — a slow editor is not a broken one"
            );
        }

        assert_eq!(hub.pending_updates(3).unwrap().len(), 1);
        assert!(
            hub.delivery_converged(),
            "past the redelivery budget a non-ACKing replica must stop wedging everyone else"
        );
        assert!(
            !hub.visible_delivery_projected(),
            "an admission-barrier release is not visible-delivery proof"
        );
        assert_eq!(
            hub.nonconverging_replicas(),
            vec![3],
            "and it must be nameable, not silently dropped"
        );

        // The update is NOT discarded — a recovered editor still receives it,
        // exactly as an offline member would.
        assert_eq!(hub.pending_updates(3).unwrap().len(), 1);
    }

    /// `#silentreplicabarrier`: a replica that says NOTHING must also stop
    /// holding the delivery barrier.
    ///
    /// Observed 2026-09-12 on `tasks/agent-doc/agent-doc-bugs.md`. A JetBrains
    /// replica restart churned register/deregister five times; the surviving
    /// client `2121428668057853` registered at 04:06:44 with a queued canonical
    /// projection receipt (`ensure_canonical_projection_receipt`, whose whole
    /// purpose is to hold the barrier across a replica replacement) and then sent
    /// nothing at all — no pull, no ACK, no projection — for the next five
    /// minutes. `#pullnoackdeadlock`'s budget could not fire, because
    /// `redeliveries_without_ack` only advances inside `pending_updates`, so it
    /// sat at 0 while `delivery_converged` stayed false and every preflight
    /// refused admission with `Lazily current authority remained
    /// delivery_pending`. The barrier needs an observable that advances when the
    /// member is silent, which is exactly an expired convergence wait.
    #[test]
    fn a_silent_replica_stops_holding_the_barrier() {
        let mut hub = RelayHub::new(1);
        hub.register(2).unwrap();
        hub.register(3).unwrap();

        // The exact shape that wedged: a queued canonical projection receipt on a
        // replacement replica identity that then never speaks again.
        assert!(hub.ensure_canonical_projection_receipt(3).unwrap());
        assert!(
            !hub.delivery_converged(),
            "precondition: the queued receipt blocks convergence"
        );

        for _ in 0..MAX_BARRIER_WAITS_WITHOUT_PROGRESS {
            assert!(
                hub.charge_barrier_wait_without_progress().is_empty(),
                "within the budget the barrier must still hold — an editor that is \
                 merely slow to schedule is not a broken one"
            );
            assert!(!hub.delivery_converged());
        }

        assert_eq!(
            hub.charge_barrier_wait_without_progress(),
            vec![3],
            "past the budget the release must name the replica it released"
        );
        assert!(
            hub.delivery_converged(),
            "a replica that never answers must stop wedging everyone else"
        );
        assert!(
            !hub.visible_delivery_projected(),
            "a silent-replica release is not visible-delivery proof"
        );
        assert_eq!(hub.nonconverging_replicas(), vec![3]);

        // The receipt is NOT discarded — a recovered editor still receives it.
        assert_eq!(hub.pending_updates(3).unwrap().len(), 1);
    }

    /// `#pullthenstallbarrier`: duplicate pulls must not erase expired waits that
    /// observed no delivery progress.
    ///
    /// Observed 2026-09-17 on `tasks/fpe.md`: JetBrains pulled the same generation
    /// repeatedly without projecting or ACKing it. Each backed-off retry cleared
    /// the expired-wait streak, while 50 redeliveries took longer than the
    /// closeout/retry window. The retained write never reached disk and its open
    /// `ResponseCaptured` cycle blocked every following turn. A repeated pull
    /// proves process liveness, but only ACK/projection is convergence progress.
    #[test]
    fn repeated_pulls_do_not_erase_stalled_wait_evidence() {
        let mut hub = RelayHub::new(1);
        hub.register(2).unwrap();
        hub.register(3).unwrap();
        assert!(hub.ensure_canonical_projection_receipt(3).unwrap());

        for _ in 0..MAX_BARRIER_WAITS_WITHOUT_PROGRESS {
            assert!(hub.charge_barrier_wait_without_progress().is_empty());
            // Match the production wedge: one duplicate pull arrives between
            // bounded waits, but never an ACK or projection.
            assert_eq!(hub.pending_updates(3).unwrap().len(), 1);
        }

        assert_eq!(
            hub.charge_barrier_wait_without_progress(),
            vec![3],
            "duplicate pulls are not convergence progress and must not wedge closeout"
        );
        assert!(hub.delivery_converged());
        assert_eq!(hub.nonconverging_replicas(), vec![3]);
        assert_eq!(hub.pending_updates(3).unwrap().len(), 1);
        assert!(
            hub.claim_nonconverging_recovery(3).unwrap(),
            "the first pull after release must claim editor rebuild recovery"
        );
        assert!(
            !hub.claim_nonconverging_recovery(3).unwrap(),
            "repeated polls must not spam editor rebuild recovery"
        );
    }

    /// `#netadv3` F10, replaying `VisibleDeliveryReceiptNetRecoveryLatchWedge`:
    /// the recovery is claimed, its signal is lost (a retryable disposition),
    /// and the latch must not hold forever. Re-arming skips a growing number of
    /// observations and then lets the next claim re-send; an ACK resets it all.
    #[test]
    fn a_lost_recovery_signal_rearms_with_backoff_instead_of_latching() {
        let mut hub = RelayHub::new(1);
        hub.register(2).unwrap();
        hub.register(3).unwrap();
        assert!(hub.ensure_canonical_projection_receipt(3).unwrap());
        for _ in 0..MAX_BARRIER_WAITS_WITHOUT_PROGRESS {
            assert!(hub.charge_barrier_wait_without_progress().is_empty());
        }
        assert_eq!(hub.charge_barrier_wait_without_progress(), vec![3]);

        assert!(hub.claim_nonconverging_recovery(3).unwrap(), "first claim");
        assert!(!hub.claim_nonconverging_recovery(3).unwrap(), "latched");
        // The Recover message was dropped: the adapter saw `Retry`.
        assert!(hub.rearm_nonconverging_recovery(3));
        // The first observations are skipped, then the claim re-sends.
        for _ in 0..INITIAL_RECOVERY_RETRY_SKIP {
            assert!(!hub.claim_nonconverging_recovery(3).unwrap());
        }
        assert!(
            hub.claim_nonconverging_recovery(3).unwrap(),
            "re-sent after backoff"
        );
        // Lost again: the backoff doubles.
        assert!(hub.rearm_nonconverging_recovery(3));
        for _ in 0..INITIAL_RECOVERY_RETRY_SKIP * 2 {
            assert!(!hub.claim_nonconverging_recovery(3).unwrap());
        }
        assert!(hub.claim_nonconverging_recovery(3).unwrap());
        // A rearm without a claim outstanding is refused (nothing was sent).
        assert!(hub.rearm_nonconverging_recovery(3));
        assert!(!hub.rearm_nonconverging_recovery(3));

        // Forward progress clears the latch and the backoff together.
        let canonical_hash = content_hash(&hub.canonical_text());
        assert!(hub.observe_delivery_projection(3, &canonical_hash).unwrap());
        assert!(
            !hub.rearm_nonconverging_recovery(3),
            "nothing pending any more"
        );
    }

    #[test]
    fn recovery_retry_backoff_doubles_and_caps() {
        let mut backoff = RecoveryRetryBackoff::default();
        assert!(backoff.ready(), "a fresh member claims immediately");
        let mut skips = Vec::new();
        for _ in 0..10 {
            backoff.rearm();
            skips.push(backoff.skip);
            while !backoff.ready() {}
        }
        assert_eq!(skips, vec![4, 8, 16, 32, 64, 128, 256, 256, 256, 256]);
    }

    /// `#silentreplicabarrier`: a projection ACK clears the silent streak, so a
    /// replica that recovers is a first-class member again rather than one wait
    /// away from being dropped from the barrier forever.
    #[test]
    fn acking_clears_the_silent_streak() {
        let mut hub = RelayHub::new(1);
        hub.register(2).unwrap();
        hub.register(3).unwrap();
        assert!(hub.ensure_canonical_projection_receipt(3).unwrap());

        for _ in 0..MAX_BARRIER_WAITS_WITHOUT_PROGRESS {
            assert!(hub.charge_barrier_wait_without_progress().is_empty());
        }

        let canonical_hash = content_hash(&hub.canonical_text());
        assert!(hub.observe_delivery_projection(3, &canonical_hash).unwrap());
        assert!(hub.delivery_converged(), "the receipt was projected");

        // A fresh obligation gets the full budget again.
        assert!(hub.ensure_canonical_projection_receipt(3).unwrap());
        assert!(!hub.delivery_converged());
        for _ in 0..MAX_BARRIER_WAITS_WITHOUT_PROGRESS {
            assert!(hub.charge_barrier_wait_without_progress().is_empty());
        }
        assert_eq!(hub.charge_barrier_wait_without_progress(), vec![3]);
    }

    /// `#pullnoackdeadlock`: a replica that never ACKs must not re-earn the
    /// budget on every new write.
    ///
    /// The first cut cleared the streak on ANY enqueue, reasoning that "a NEW
    /// head is not a redelivery of the old one". That is true for a replica that
    /// was caught up, and wrong for one that is already behind: each new write
    /// re-armed the full budget, so the barrier came back for ~25s per write
    /// instead of staying released. Observed immediately after 0.35.217 shipped
    /// — the same client re-armed at `redeliveries=0` on generation 7 while
    /// `last_ack_generation` had been stuck at 5.
    #[test]
    fn a_new_write_does_not_re_arm_the_budget_for_a_replica_still_behind() {
        let mut hub = RelayHub::new(1);
        hub.register(2).unwrap();
        hub.register(3).unwrap();

        let editor2 = ReplicaState::from_encoded(2, &hub.canonical_encoded_state()).unwrap();
        editor2.apply_local_edit(0, 0, "first");
        let update = editor2.diff(&ReplicaState::new(99).state_vector()).unwrap();
        hub.relay_update(2, &update).unwrap();

        for _ in 0..(MAX_REDELIVERIES_WITHOUT_ACK + 1) {
            hub.pending_updates(3).unwrap();
        }
        assert!(hub.delivery_converged(), "precondition: the budget tripped");

        // A second write arrives while replica 3 is STILL behind (no ACK).
        editor2.apply_local_edit(0, 0, "second");
        let update = editor2.diff(&hub.canonical_state_vector()).unwrap();
        hub.relay_update(2, &update).unwrap();

        assert!(
            hub.delivery_converged(),
            "a replica that has never ACKed must not re-earn the budget on a new write"
        );
        assert_eq!(hub.nonconverging_replicas(), vec![3]);
    }

    /// The other half: forward progress clears the streak, so a replica that
    /// ACKs late still holds the barrier for its NEXT delivery.
    #[test]
    fn an_ack_clears_the_redelivery_streak() {
        let mut hub = RelayHub::new(1);
        hub.register(2).unwrap();
        hub.register(3).unwrap();

        let editor2 = ReplicaState::from_encoded(2, &hub.canonical_encoded_state()).unwrap();
        editor2.apply_local_edit(0, 0, "first");
        let update = editor2.diff(&ReplicaState::new(99).state_vector()).unwrap();
        hub.relay_update(2, &update).unwrap();

        for _ in 0..(MAX_REDELIVERIES_WITHOUT_ACK + 5) {
            hub.pending_updates(3).unwrap();
        }
        assert!(hub.delivery_converged(), "precondition: the streak tripped");

        let pending = hub.pending_updates(3).unwrap();
        assert!(
            hub.ack_delivery(3, &pending[0].patch_id, pending[0].generation)
                .unwrap()
        );
        assert!(
            hub.nonconverging_replicas().is_empty(),
            "the ACK rehabilitates it"
        );

        // A NEW delivery to the rehabilitated replica blocks convergence again.
        editor2.apply_local_edit(0, 0, "second");
        let update = editor2.diff(&hub.canonical_state_vector()).unwrap();
        hub.relay_update(2, &update).unwrap();
        assert!(
            !hub.delivery_converged(),
            "a recovered replica must hold the barrier for its next delivery"
        );
    }

    #[test]
    fn content_mismatch_ack_keeps_frontier_pending_and_requests_rebootstrap() {
        let mut hub = RelayHub::from_text(1, "base\n");
        hub.register(2).unwrap();
        hub.apply_canonical_replace("base\n", "base\nresponse\n")
            .unwrap();

        let pending = hub.pending_updates(2).unwrap().pop().unwrap();
        assert_eq!(
            pending.expected_content_hash,
            content_hash("base\nresponse\n")
        );
        assert!(
            !hub.ack_delivery_with_content_hash(
                2,
                &pending.patch_id,
                pending.generation,
                Some(&content_hash("base\nstale editor buffer\n")),
            )
            .unwrap()
        );
        assert_eq!(hub.pending_updates(2).unwrap().len(), 1);
        assert_eq!(hub.pending_rebootstrap_members(), vec![2]);
        assert!(!hub.delivery_converged());

        assert!(
            hub.ack_delivery_with_content_hash(
                2,
                &pending.patch_id,
                pending.generation,
                Some(&pending.expected_content_hash),
            )
            .unwrap()
        );
        assert!(hub.delivery_converged());
        assert!(hub.pending_rebootstrap_members().is_empty());
    }

    #[test]
    fn replacement_identity_can_receipt_an_already_bootstrapped_canonical_projection() {
        let mut hub = RelayHub::from_text(1, "base\n");
        hub.register(2).unwrap();
        hub.apply_canonical_replace("base\n", "base\nresponse\n")
            .unwrap();
        assert!(!hub.delivery_converged());

        // Simulate an IDE restart: the old per-identity queue disappears, but
        // the durable controller write still requires visible proof.
        assert!(hub.deregister(2));
        hub.register(3).unwrap();
        assert!(hub.delivery_converged());
        assert!(hub.ensure_canonical_projection_receipt(3).unwrap());
        assert!(
            !hub.ensure_canonical_projection_receipt(3).unwrap(),
            "repeated registration recovery must not grow the receipt queue",
        );

        let pending = hub.pending_updates(3).unwrap();
        assert_eq!(pending.len(), 1);
        assert!(pending[0].patch_id.starts_with("crdt-bootstrap:1:3:"));
        assert_eq!(
            pending[0].expected_content_hash,
            content_hash("base\nresponse\n"),
        );
        assert!(!hub.delivery_converged());
        assert!(
            hub.ack_delivery_with_content_hash(
                3,
                &pending[0].patch_id,
                pending[0].generation,
                Some(&pending[0].expected_content_hash),
            )
            .unwrap(),
        );
        assert!(hub.delivery_converged());
    }

    #[test]
    fn final_coalesced_hash_cumulatively_acknowledges_older_generations() {
        let mut hub = RelayHub::from_text(1, "base\n");
        hub.register(2).unwrap();
        hub.apply_canonical_replace("base\n", "base\none\n")
            .unwrap();
        hub.apply_canonical_replace("base\none\n", "base\none\ntwo\n")
            .unwrap();
        let pending = hub.pending_updates(2).unwrap();
        assert_eq!(pending.len(), 2);

        assert!(
            hub.ack_delivery_with_content_hash(
                2,
                &pending[0].patch_id,
                pending[0].generation,
                Some(&pending[1].expected_content_hash),
            )
            .unwrap()
        );
        assert!(hub.pending_updates(2).unwrap().is_empty());
        assert_eq!(hub.delivery_snapshot()[0].last_ack_generation, 2);
        assert!(hub.delivery_converged());
        assert!(
            hub.ack_delivery_with_content_hash(
                2,
                &pending[1].patch_id,
                pending[1].generation,
                Some(&pending[1].expected_content_hash),
            )
            .unwrap(),
            "a plugin may still ACK each item after the first cumulative receipt drains the batch"
        );
    }

    #[test]
    fn visible_state_projection_cumulatively_settles_delivery_without_update_acks() {
        let mut hub = RelayHub::from_text(1, "base\n");
        hub.register(2).unwrap();
        hub.apply_canonical_replace("base\n", "base\none\n")
            .unwrap();
        hub.apply_canonical_replace("base\none\n", "base\none\ntwo\n")
            .unwrap();

        assert_eq!(hub.pending_updates(2).unwrap().len(), 2);
        assert!(
            hub.observe_delivery_projection(2, &content_hash("base\none\ntwo\n"))
                .unwrap()
        );
        assert!(hub.pending_updates(2).unwrap().is_empty());
        assert!(hub.delivery_converged());
    }

    #[test]
    fn causally_ahead_peer_can_ack_an_older_delivery_with_current_canonical_hash() {
        let mut hub = RelayHub::from_text(1, "base\n");
        hub.register(2).unwrap();
        hub.register(3).unwrap();
        let frontier = "base\n".len() as u32;

        hub.apply_local(2, frontier, 0, "from-two\n").unwrap();
        let pending_for_three = hub.pending_updates(3).unwrap().pop().unwrap();
        hub.apply_local(3, frontier, 0, "from-three\n").unwrap();
        let canonical_hash = content_hash(&hub.canonical_text());

        assert_ne!(
            pending_for_three.expected_content_hash, canonical_hash,
            "the target's concurrent local edit must make it causally ahead of the historical delivery"
        );
        assert!(
            hub.ack_delivery_with_content_hash(
                3,
                &pending_for_three.patch_id,
                pending_for_three.generation,
                Some(&canonical_hash),
            )
            .unwrap(),
            "an exact current-canonical hash proves the older remote delivery is included"
        );
        assert!(hub.pending_updates(3).unwrap().is_empty());
    }

    #[test]
    fn canonical_response_uses_bounded_minimal_span_delta() {
        let base = format!("{}\n", "a".repeat(5_000));
        let target = format!("{base}résumé ✓\n");
        let mut hub = RelayHub::from_text(1, &base);
        hub.register(2).unwrap();

        let packet = hub.apply_canonical_replace(&base, &target).unwrap();

        assert_eq!(hub.canonical_text(), target);
        assert_eq!(hub.member_text(2).unwrap(), target);
        assert!(
            packet.update.len() < 5_000,
            "a short append must not encode a whole-document delete/reinsert; update_bytes={}",
            packet.update.len()
        );
    }

    #[test]
    fn cp_canonical_replace_queues_delta_for_live_editors() {
        let mut hub = RelayHub::from_text(1, "before\n");
        hub.register(2).unwrap();
        hub.register(3).unwrap();

        let packet = hub
            .apply_canonical_replace("before\n", "before\nresponse\n")
            .unwrap();
        assert_eq!(packet.origin, 1);
        assert_eq!(packet.targets, vec![2, 3]);
        assert_eq!(hub.canonical_text(), "before\nresponse\n");
        assert_eq!(hub.member_text(2).unwrap(), "before\nresponse\n");
        assert_eq!(hub.member_text(3).unwrap(), "before\nresponse\n");
        assert!(
            !hub.delivery_converged(),
            "CP-origin editor delivery still requires editor ACK"
        );

        let pending = hub.pending_updates(2).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].origin, 1);
        assert_eq!(pending[0].target, 2);
        assert!(pending[0].patch_id.starts_with("crdt:1:2:1"));
    }

    #[test]
    fn cp_canonical_replace_compacted_exchange_removes_response_cells() {
        let expanded = concat!(
            "---\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: old topic - gpt-5\n\n",
            "Old response.\n\n",
            "### Re: newer topic - gpt-5\n\n",
            "Newer response.\n",
            "<!-- /agent:exchange -->\n",
        );
        let compacted = concat!(
            "---\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Session Summary\n\n",
            "*Compacted. Content archived to `.agent-doc/archives/session.md`*\n\n",
            "- Archived 2 response topic(s): old topic; newer topic\n",
            "<!-- /agent:exchange -->\n",
        );
        let mut hub = RelayHub::from_text(1, expanded);
        hub.register(2).unwrap();

        let packet = hub.apply_canonical_replace(expanded, compacted).unwrap();

        assert_eq!(packet.origin, 1);
        assert_eq!(packet.targets, vec![2]);
        assert_eq!(hub.canonical_text(), compacted);
        assert_eq!(hub.member_text(2).unwrap(), compacted);
        assert!(!hub.canonical_text().contains("### Re: old topic"));
        assert!(!hub.canonical_text().contains("### Re: newer topic"));
        assert!(
            hub.canonical_text().contains("### Session Summary"),
            "canonical replacement must carry the compacted summary cell"
        );
        let pending = hub.pending_updates(2).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].origin, 1);
    }

    #[test]
    fn cp_canonical_replace_rejects_stale_expected_text() {
        let mut hub = RelayHub::from_text(1, "operator text\n");
        hub.register(2).unwrap();

        let err = hub
            .apply_canonical_replace("stale text\n", "agent response\n")
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("canonical text changed before CP relay write"),
            "stale CP relay writes must be rejected: {err:#}"
        );
        assert_eq!(hub.canonical_text(), "operator text\n");
        assert!(hub.pending_updates(2).unwrap().is_empty());
    }

    #[test]
    fn from_text_seeds_canonical_and_registered_members() {
        let mut hub = RelayHub::from_text(1, "# plan\n\nexisting queue\n");
        assert_eq!(hub.canonical_text(), "# plan\n\nexisting queue\n");
        assert_eq!(
            hub.last_committed_text_for_test(),
            Some("# plan\n\nexisting queue\n")
        );
        assert!(
            hub.is_safe_to_evict(),
            "a disk seed is the committed baseline"
        );

        hub.register(2).unwrap();
        assert_eq!(
            hub.member_text(2).unwrap(),
            "# plan\n\nexisting queue\n",
            "a fresh editor replica bootstraps from the seeded canonical"
        );
        assert_eq!(
            hub.last_committed_text_for_test(),
            Some("# plan\n\nexisting queue\n")
        );
        assert!(!hub.is_safe_to_evict(), "a registered member keeps the hub");
    }

    #[test]
    fn from_unsaved_text_keeps_disk_as_the_baseline_and_pins_the_hub() {
        let hub = RelayHub::from_unsaved_text(1, "disk\nunsaved\n", "disk\n");
        assert_eq!(hub.canonical_text(), "disk\nunsaved\n");
        assert_eq!(hub.last_committed_text_for_test(), Some("disk\n"));
        assert!(
            !hub.is_safe_to_evict(),
            "an unsaved cut must survive an empty-member eviction"
        );
    }

    #[test]
    fn register_rejects_client_id_collision() {
        let mut hub = RelayHub::new(1);
        hub.register(2).unwrap();
        // Re-registering 2 is a hard error (corruption).
        assert!(hub.register(2).is_err());
        // Colliding with the canonical id is a hard error.
        assert!(hub.register(1).is_err());
        // A fresh id is fine.
        assert!(hub.register(3).is_ok());
    }

    #[test]
    fn mint_client_id_is_stable_and_distinct() {
        let a1 = mint_client_id("intellij:1234");
        let a2 = mint_client_id("intellij:1234");
        let b = mint_client_id("vscode:1234");
        assert_eq!(a1, a2, "same identity mints the same stable id");
        assert_ne!(a1, b, "distinct identities mint distinct ids");
    }

    #[test]
    fn out_of_order_fan_out_converges() {
        let mut hub = RelayHub::new(1);
        hub.register(2).unwrap();
        hub.register(3).unwrap();

        // Two dependent edits from replica 2, fan-out captured but NOT delivered (lag).
        hub.local_edit(2, 0, 0, "first").unwrap();
        let p1 = hub.relay_capture(2).unwrap();
        let len = hub.member_text(2).unwrap().chars().count() as u32;
        hub.local_edit(2, len, 0, " second").unwrap();
        let p2 = hub.relay_capture(2).unwrap();

        // Deliver to replica 3 OUT OF ORDER: p2 (depends on p1) before p1.
        hub.deliver(3, &p2.update).unwrap();
        assert_ne!(
            hub.member_text(3).unwrap(),
            hub.canonical_text(),
            "the later op alone is causally buffered (deps missing)"
        );
        hub.deliver(3, &p1.update).unwrap();
        assert_eq!(
            hub.member_text(3).unwrap(),
            hub.canonical_text(),
            "out-of-order fan-out self-heals once causal deps arrive"
        );
        assert!(hub.member_text(3).unwrap().contains("first second"));
    }

    #[test]
    fn commit_barrier_captures_all_live_editors_and_ignores_disconnected() {
        let mut hub = RelayHub::new(1);
        hub.register(2).unwrap();
        hub.register(3).unwrap();
        hub.register(4).unwrap();

        // Three editors each type locally without relaying (un-propagated ops —
        // canonical does not hold them yet).
        hub.local_edit(2, 0, 0, "AA").unwrap();
        hub.local_edit(3, 0, 0, "BB").unwrap();
        // Editor 4 disconnects with an un-flushed local op.
        hub.local_edit(4, 0, 0, "CC").unwrap();
        hub.disconnect(4);

        // The barrier captures the live editors (2,3) and does NOT deadlock on the
        // disconnected editor 4 — its op is excluded from this checkpoint.
        assert!(hub.commit_barrier().unwrap());
        let cut = hub.canonical_text();
        assert!(cut.contains("AA") && cut.contains("BB"));
        assert!(
            !cut.contains("CC"),
            "the disconnected editor's op is not in the live cut"
        );

        // Editor 4 contributes its op on reconnect (next sync) — no data loss.
        hub.reconnect(4).unwrap();
        assert!(hub.canonical_text().contains("CC"));
        assert_eq!(hub.member_text(4).unwrap(), hub.canonical_text());
    }

    /// `#refusedreceiptveto`: a replica whose endpoint ANSWERED and refused must
    /// leave the delivery cut, or it vetoes the visible-delivery receipt forever.
    ///
    /// Observed 2026-09-28 on `tasks/agent-doc/agent-doc-bugs.md`. The barrier
    /// released the replica for availability (`delivery_converged` true) but
    /// `pending` was untouched, so `visible_delivery_projected` stayed false. The
    /// one-shot recovery answered `reregister=definitively_refused_by_all:1` and
    /// nothing escalated: 38 minutes of `replica_pull` at ~4/s against a frozen
    /// authority hash, `save_diagnosis=native_save_gate_not_ready` on every
    /// recovery attempt, `request_sent=false`, and every later turn refused with
    /// `retained_write_blocks_new_cycle cause=authority_disk_diverged`.
    /// `formal/tla/VisibleDeliveryReceipt.tla` checks that state as a genuine
    /// state-graph deadlock and its wedge cfg keeps this edge load-bearing.
    #[test]
    fn a_definitively_refused_replica_leaves_the_delivery_cut() {
        let mut hub = RelayHub::new(1);
        hub.register(2).unwrap();
        hub.register(3).unwrap();

        let editor2 = ReplicaState::from_encoded(2, &hub.canonical_encoded_state()).unwrap();
        editor2.apply_local_edit(0, 0, "never-acked");
        let update = editor2.diff(&ReplicaState::new(99).state_vector()).unwrap();
        hub.relay_update(2, &update).unwrap();

        // Drive replica 3 into the released-but-still-pending state.
        for _ in 0..=MAX_REDELIVERIES_WITHOUT_ACK {
            hub.pending_updates(3).unwrap();
        }
        assert!(
            hub.delivery_converged(),
            "precondition: the barrier released the non-ACKing replica"
        );
        assert!(
            !hub.visible_delivery_projected(),
            "precondition: the release is availability, not a receipt — and this \
             is the predicate the native-save gate reads"
        );

        let canonical_before = hub.canonical_text();
        assert!(
            hub.drop_definitively_refused_replica(3),
            "a refused endpoint must be droppable once the barrier let it go"
        );

        assert!(
            hub.visible_delivery_projected(),
            "with the refused replica out of the cut the receipt is reachable \
             again — this is the edge the wedge removes"
        );
        assert_eq!(
            hub.canonical_text(),
            canonical_before,
            "dropping a replica must never touch the canonical authority"
        );
        assert!(
            hub.nonconverging_replicas().is_empty(),
            "the released replica is no longer a live non-converging member"
        );
    }

    /// The drop must never preempt a replica that is merely slow. A member still
    /// inside its budget holds the barrier and is still converging; dropping it
    /// would be a disguised `--force-disk`, which is what
    /// `DropRequiresDefinitiveRefusal` rejects in the model.
    #[test]
    fn dropping_refuses_a_replica_that_still_holds_the_barrier() {
        let mut hub = RelayHub::new(1);
        hub.register(2).unwrap();
        hub.register(3).unwrap();

        assert!(hub.ensure_canonical_projection_receipt(3).unwrap());
        assert!(
            !hub.delivery_converged(),
            "precondition: the queued receipt still holds the barrier"
        );

        assert!(
            !hub.drop_definitively_refused_replica(3),
            "a replica inside its convergence budget must not be dropped"
        );
        assert_eq!(
            hub.pending_updates(3).unwrap().len(),
            1,
            "and its queued delivery must survive the refusal to drop it"
        );
    }

    /// A member with nothing pending is already converged; there is no veto to
    /// clear, so the drop is a no-op rather than a gratuitous disconnect.
    #[test]
    fn dropping_is_a_no_op_for_a_converged_replica() {
        let mut hub = RelayHub::new(1);
        hub.register(2).unwrap();
        hub.register(3).unwrap();

        assert!(hub.visible_delivery_projected());
        assert!(!hub.drop_definitively_refused_replica(3));
        assert_eq!(hub.live_count(), 2, "a converged replica stays in the cut");
    }

    /// The drop is `disconnect`, not `deregister`: the member's own replica state
    /// survives so a genuine reconnect still performs the bidirectional
    /// state-vector catch-up. Nothing the editor holds locally is lost.
    #[test]
    fn dropping_a_refused_replica_preserves_its_state_for_reconnect() {
        let mut hub = RelayHub::new(1);
        hub.register(2).unwrap();
        hub.register(3).unwrap();

        // Replica 3 typed locally, and has an undelivered canonical receipt.
        hub.local_edit(3, 0, 0, "local-3 ").unwrap();
        assert!(hub.ensure_canonical_projection_receipt(3).unwrap());
        for _ in 0..=MAX_BARRIER_WAITS_WITHOUT_PROGRESS {
            hub.charge_barrier_wait_without_progress();
        }
        assert!(hub.drop_definitively_refused_replica(3));

        hub.apply_local(2, 0, 0, "while-dropped").unwrap();
        hub.reconnect(3).unwrap();

        let text = hub.member_text(3).unwrap();
        assert!(text.contains("local-3"), "local edits survive the drop");
        assert!(text.contains("while-dropped"), "missed updates catch up");
        assert_eq!(text, hub.canonical_text(), "reconnect converges");
    }

    #[test]
    fn offline_editor_reconnect_converges_no_data_loss() {
        let mut hub = RelayHub::new(1);
        hub.register(2).unwrap();
        hub.register(3).unwrap();

        // Editor 3 goes offline, missing editor 2's broadcasts.
        hub.disconnect(3);
        hub.apply_local(2, 0, 0, "while-offline").unwrap();
        // Editor 3 also typed locally while offline (its own replica only).
        hub.local_edit(3, 0, 0, "local-3 ").unwrap();
        assert!(
            !hub.member_text(3).unwrap().contains("while-offline"),
            "an offline editor does not receive broadcasts"
        );

        // Reconnect: bidirectional catch-up. No data loss in either direction.
        hub.reconnect(3).unwrap();
        let t3 = hub.member_text(3).unwrap();
        assert!(t3.contains("while-offline"), "missed updates caught up");
        assert!(t3.contains("local-3"), "offline local edits preserved");
        assert_eq!(t3, hub.canonical_text(), "reconnected replica converged");
    }

    #[test]
    fn awareness_is_ephemeral_and_expires_on_deregister() {
        let mut hub = RelayHub::new(1);
        hub.register(2).unwrap();
        hub.register(3).unwrap();
        hub.set_awareness(
            2,
            AwarenessState {
                cursor: Some(5),
                selection: Some((1, 5)),
                user: Some("alice".into()),
            },
        );
        hub.set_awareness(
            3,
            AwarenessState {
                cursor: Some(0),
                ..Default::default()
            },
        );
        assert_eq!(hub.awareness_snapshot().len(), 2);

        // Deregister expires presence (it is not persisted / committed).
        hub.deregister(2);
        let snap = hub.awareness_snapshot();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].0, 3);
        // A disconnect also expires presence (a stale cursor must not linger).
        hub.disconnect(3);
        assert!(hub.awareness().is_empty());
    }

    #[test]
    fn disk_projection_is_recovery_only_in_memory_wins() {
        const {
            assert!(DISK_IS_RECOVERY_PROJECTION_ONLY);
        }

        let mut hub = RelayHub::new(1);
        hub.register(2).unwrap();
        hub.apply_local(2, 0, 0, "v1").unwrap();
        // Flush a durable recovery projection.
        let stale_projection = hub.projection_bytes();

        // The live session advances past the projection.
        let len = hub.canonical_text().chars().count() as u32;
        hub.apply_local(2, len, 0, " v2").unwrap();
        assert_eq!(hub.canonical_text(), "v1 v2");

        // Reconciling the STALE disk projection must not regress the live text —
        // the in-memory replica wins (the projection is a recovery input only).
        let changed = hub.reconcile_disk_projection(&stale_projection).unwrap();
        assert!(!changed, "a stale disk projection holds no new ops");
        assert_eq!(hub.canonical_text(), "v1 v2", "in-memory replica wins");
    }

    #[test]
    fn recover_from_projection_rebuilds_canonical_on_restart() {
        let mut hub = RelayHub::new(1);
        hub.register(2).unwrap();
        hub.apply_local(2, 0, 0, "durable").unwrap();
        let projection = hub.projection_bytes();

        // Simulate a supervisor restart: rebuild the canonical replica from the
        // last disk recovery projection (members re-register / re-sync after).
        let recovered = RelayHub::recover_from_projection(1, &projection).unwrap();
        assert_eq!(recovered.canonical_text(), "durable");
        assert_eq!(
            recovered.live_count(),
            0,
            "members re-register after restart"
        );
    }

    #[test]
    fn commit_barrier_under_authority_skips_headless() {
        // MultiReplica: the barrier flushes the live editor's un-relayed op.
        let mut hub = RelayHub::new(1);
        hub.register(2).unwrap();
        hub.local_edit(2, 0, 0, "live").unwrap();
        assert!(!hub.canonical_text().contains("live"), "not relayed yet");
        assert!(
            hub.commit_barrier_under_authority(CrdtAuthority::MultiReplica)
                .unwrap()
        );
        assert!(hub.canonical_text().contains("live"), "barrier flushed it");

        // GitAuthoritative: no live editor replicas to flush — trivially ready and
        // the un-relayed op stays out of the canonical replica.
        let mut headless = RelayHub::new(1);
        headless.register(2).unwrap();
        headless.local_edit(2, 0, 0, "ignored").unwrap();
        assert!(
            headless
                .commit_barrier_under_authority(CrdtAuthority::GitAuthoritative)
                .unwrap()
        );
        assert!(
            !headless.canonical_text().contains("ignored"),
            "the git-authoritative barrier does not flush live replicas"
        );
    }

    // --- Out-of-band baseline reconcile (`#staleinmem`) -----------------------

    #[test]
    fn baseline_reconcile_seeds_baseline_on_first_contact_without_rebuilding() {
        // With no recorded baseline, the first contact ADOPTS the current disk as
        // the baseline without rebuilding (the live canonical is untouched), so a
        // LATER out-of-band change is detectable.
        let mut hub = RelayHub::new(1);
        hub.canonical.apply_local_edit(0, 0, "live content");
        assert!(
            !hub.reconcile_canonical_against_baseline("disk content")
                .unwrap(),
            "no rebuild on first contact"
        );
        assert_eq!(hub.canonical_text(), "live content", "canonical untouched");
        assert_eq!(
            hub.last_committed_text_for_test(),
            Some("disk content"),
            "first contact seeds the baseline from disk"
        );
        // A subsequent divergence from that seeded baseline now rebuilds.
        assert!(
            hub.reconcile_canonical_against_baseline("corrected content")
                .unwrap(),
            "a change from the seeded baseline rebuilds"
        );
        assert_eq!(hub.canonical_text(), "corrected content");
    }

    #[test]
    fn baseline_reconcile_adopts_a_compacted_shrink() {
        // `compact exchange` archives + truncates the document on disk OUT OF BAND
        // of the supervisor's in-memory canonical (compact runs in a separate
        // process). The next commit barrier must adopt the smaller compacted text
        // so the canonical does not re-expand the archived turns.
        let mut hub = RelayHub::new(1);
        let editor = mint_client_id("intellij:compact");
        hub.register(editor).unwrap();
        let full = "# doc\n\nturn 1\nturn 2\nturn 3\nturn 4 (kept)\n";
        hub.apply_local(editor, 0, 0, full).unwrap();
        hub.record_committed_baseline(full);

        // compact rewrote disk: older turns archived, only the tail kept.
        let compacted = "# doc\n\n*Compacted. 3 turns archived.*\nturn 4 (kept)\n";
        assert!(
            hub.reconcile_canonical_against_baseline(compacted).unwrap(),
            "the compacted shrink is adopted"
        );
        assert_eq!(hub.canonical_text(), compacted);
        assert!(
            !hub.canonical_text().contains("turn 1"),
            "archived turns do not survive in the canonical"
        );
        assert_eq!(
            hub.member_text(editor).as_deref(),
            Some(compacted),
            "the editor mirror was reseeded to the compacted text"
        );
    }

    #[test]
    fn adopt_authoritative_text_converges_canonical_without_a_baseline() {
        // `#jb-compact-commit-stale-relay-canonical`: the phantom stale-lease
        // Compact Exchange defect. The compaction wrote the compacted content to
        // disk+snapshot through the disk-authority path, but the relay canonical is
        // FROZEN at the pre-compact text and — the crucial difference from
        // `reconcile_canonical_against_baseline` — this hub has NO recorded
        // `last_committed_text` baseline (allocated mid-session before any commit),
        // so the baseline reconcile would DEFER and leave the canonical stale. The
        // authoritative-compaction commit then reads that frozen canonical and lands
        // pre-compact content in HEAD. `adopt_authoritative_text` must converge
        // unconditionally.
        let mut hub = RelayHub::new(1);
        let editor = mint_client_id("intellij:phantom-lease");
        hub.register(editor).unwrap();
        let pre_compact = "# doc\n\nturn 1\nturn 2\nturn 3\nturn 4 (kept)\n";
        hub.apply_local(editor, 0, 0, pre_compact).unwrap();
        // Deliberately NO `record_committed_baseline` — this is the deferring case.
        assert_eq!(hub.last_committed_text_for_test(), None);

        let compacted = "# doc\n\n*Compacted. 3 turns archived.*\nturn 4 (kept)\n";
        assert!(
            hub.adopt_authoritative_text(compacted).unwrap(),
            "the compacted content is adopted even with no prior baseline"
        );
        assert_eq!(
            hub.canonical_text(),
            compacted,
            "the lazily canonical is the compacted content the commit will read"
        );
        assert!(!hub.canonical_text().contains("turn 1"));
        assert_eq!(
            hub.member_text(editor).as_deref(),
            Some(compacted),
            "the editor mirror was reseeded to the compacted text"
        );
        assert_eq!(
            hub.last_committed_text_for_test(),
            Some(compacted),
            "the baseline advances so a later reconcile does not re-detect it"
        );
        // Idempotent: re-adopting the same text reports no change.
        assert!(
            !hub.adopt_authoritative_text(compacted).unwrap(),
            "re-adopting the same text is a no-op"
        );
    }

    #[test]
    fn baseline_reconcile_is_noop_when_disk_matches_last_commit() {
        // Disk unchanged since our last commit → nothing out of band, no rebuild,
        // and any un-flushed live ops on the canonical are preserved.
        let mut hub = RelayHub::new(1);
        hub.canonical.apply_local_edit(0, 0, "committed body");
        hub.record_committed_baseline("committed body");
        // An editor typed more since the commit; canonical is ahead of disk.
        hub.canonical.apply_local_edit(0, 0, "PREFIX ");
        assert!(
            !hub.reconcile_canonical_against_baseline("committed body")
                .unwrap(),
            "disk == last commit → no rebuild"
        );
        assert_eq!(
            hub.canonical_text(),
            "PREFIX committed body",
            "the un-flushed live op survives the no-op reconcile"
        );
    }

    #[test]
    fn hub_eviction_requires_no_members_and_an_exact_committed_canonical() {
        let mut hub = RelayHub::new(1);
        hub.canonical.apply_local_edit(0, 0, "current body");
        assert!(
            !hub.is_safe_to_evict(),
            "an uncheckpointed canonical must remain resident"
        );

        hub.record_committed_baseline("older body");
        assert!(
            !hub.is_safe_to_evict(),
            "a stale committed baseline must not authorize eviction"
        );

        hub.record_committed_baseline("current body");
        assert!(hub.is_safe_to_evict());

        let editor = mint_client_id("intellij:eviction");
        hub.register(editor).unwrap();
        assert!(
            !hub.is_safe_to_evict(),
            "a registered member keeps the hub resident"
        );
        hub.adopt_authoritative_text("new committed body").unwrap();
        assert!(hub.deregister(editor));
        assert!(
            hub.is_safe_to_evict(),
            "deregister drops the member's stale rebootstrap flag"
        );
    }

    #[test]
    fn retained_canonical_projection_preserves_the_committed_eviction_frontier() {
        let hub = RelayHub::from_text(1, "committed body");
        assert!(hub.is_safe_to_evict());

        let retained = hub.retained_canonical_projection();
        assert_eq!(retained.current_text, "committed body");
        assert!(retained.last_committed_state_vector.is_some());
        let recovered = RelayHub::from_retained_canonical_projection(2, &retained).unwrap();
        assert_eq!(recovered.canonical_text(), "committed body");
        assert!(recovered.is_safe_to_evict());

        recovered.canonical.apply_local_edit(0, 0, "new ");
        assert!(
            !recovered.is_safe_to_evict(),
            "a changed CRDT frontier must fence eviction without a whole-text comparison"
        );
    }

    /// `#retainedprojectionclobber` (c): a live editor whose updates are
    /// quarantined holds text the canonical refused. Neither the redelivery
    /// budget nor the silent-replica wait budget may release it into a
    /// "converged" cut, and a definitive refusal may not drop it; only the
    /// editor receiving the canonical projection (or leaving) releases it.
    #[test]
    fn retainedprojectionclobber_quarantined_live_editor_never_reports_converged() {
        let mut hub = RelayHub::from_text(1, "# Doc\n\ncanonical\n");
        let editor = 7;
        hub.register(editor).unwrap();
        assert!(hub.delivery_converged());

        // A structurally quarantined document-op frame fences its author.
        let fence = hub.fence_registered_document_op_origins([editor]).unwrap();
        assert_eq!(fence.registered_origins, 1);
        assert!(hub.replica_updates_fenced(editor));
        assert!(!hub.delivery_converged());
        assert_eq!(hub.quarantined_live_replicas(), vec![editor]);

        // Exhaust both availability budgets: the incident's editor pulled the
        // same projection 51+ times and its waits expired.
        for _ in 0..=MAX_REDELIVERIES_WITHOUT_ACK {
            hub.pending_updates(editor).unwrap();
        }
        for _ in 0..=MAX_BARRIER_WAITS_WITHOUT_PROGRESS {
            hub.charge_barrier_wait_without_progress();
        }
        assert_eq!(
            hub.nonconverging_replicas(),
            vec![editor],
            "the member is past its non-convergence budget"
        );
        assert!(
            !hub.delivery_converged(),
            "a quarantined editor is never released into a converged cut"
        );
        assert!(!hub.visible_delivery_projected());
        assert!(
            !hub.drop_definitively_refused_replica(editor),
            "a refusing quarantined editor is protecting operator text; it is not dropped"
        );
        assert_eq!(hub.quarantined_live_replicas(), vec![editor]);

        // The editor rolls forward onto the canonical projection: released.
        let canonical_hash = content_hash(&hub.canonical_text());
        assert!(
            hub.observe_delivery_projection(editor, &canonical_hash)
                .unwrap()
        );
        assert!(!hub.replica_updates_fenced(editor));
        assert!(hub.quarantined_live_replicas().is_empty());
        assert!(hub.delivery_converged());
    }

    #[test]
    fn retained_replica_reseed_pending_survives_controller_projection_handoff() {
        let hub = RelayHub::new(1);
        hub.begin_retained_replica_reseed();
        assert!(!hub.commit_barrier_ready().unwrap());

        let retained = hub.retained_canonical_projection();
        let recovered = RelayHub::from_retained_canonical_projection(2, &retained).unwrap();
        assert!(recovered.retained_replica_reseed_pending());
        assert!(!recovered.commit_barrier_ready().unwrap());
        assert!(!recovered.commit_barrier().unwrap());
    }

    /// `#deliverylineagestamp`: the history lineage names the op-id namespace.
    /// A generation fence rotates only the durable-frame lineage; a text
    /// rebuild starts a new history; recovery keeps the history it can prove.
    #[test]
    fn only_an_empty_reseed_hub_takes_the_retained_replica_history() {
        // `#installreattachambiguous`
        let mut cold = RelayHub::new(1);
        assert!(
            !cold.adopt_retained_replica_history("retained-history"),
            "no reseed is pending"
        );
        cold.begin_retained_replica_reseed();
        let frame_lineage = cold.lineage().to_string();
        assert!(!cold.adopt_retained_replica_history(""));
        assert!(cold.adopt_retained_replica_history("retained-history"));
        assert_eq!(cold.history_lineage(), "retained-history");
        assert_eq!(
            cold.lineage(),
            frame_lineage,
            "the durable-frame fence is not the history"
        );

        let mut seeded = RelayHub::from_text(1, "- do [#a]\n");
        seeded.begin_retained_replica_reseed();
        let history = seeded.history_lineage().to_string();
        assert!(
            !seeded.adopt_retained_replica_history("retained-history"),
            "a canonical that holds ops keeps its history"
        );
        assert_eq!(seeded.history_lineage(), history);
    }

    #[test]
    fn history_lineage_survives_a_generation_fence_and_rotates_with_a_text_rebuild() {
        let mut hub = RelayHub::from_text(1, "- do [#a]\n- do [#b]\n");
        hub.register(7).unwrap();
        let history = hub.history_lineage().to_string();
        assert_eq!(hub.lineage(), history, "a new hub starts one history");

        hub.fence_replica_generation();
        assert_ne!(
            hub.lineage(),
            history,
            "the fence rotates the durable lineage"
        );
        assert_eq!(
            hub.history_lineage(),
            history,
            "a generation fence keeps the op-id namespace"
        );
        assert!(hub.ensure_canonical_projection_receipt(7).unwrap());
        let queued = hub.pending_updates(7).unwrap();
        assert!(!queued.is_empty());
        assert!(
            queued
                .iter()
                .all(|update| update.history_lineage == history),
            "a queued delivery is stamped with the history it was encoded in"
        );

        let text = hub.canonical_text();
        hub.compact_authoritative_epoch(&text).unwrap();
        assert_ne!(
            hub.history_lineage(),
            history,
            "a text rebuild starts a new history"
        );
        assert_eq!(hub.history_lineage(), hub.lineage());
        assert!(hub.member_lineage_retired(7));

        let retained = hub.retained_canonical_projection();
        let recreated = RelayHub::from_retained_canonical_projection(1, &retained).unwrap();
        assert_eq!(
            recreated.history_lineage(),
            hub.history_lineage(),
            "a relay recreated around retained state keeps its history"
        );
        let state = hub.canonical_encoded_state();
        let recovered =
            RelayHub::recover_from_projection_with_lineage(1, &state, Some(hub.lineage())).unwrap();
        assert_eq!(recovered.history_lineage(), hub.history_lineage());
        let unpaired = RelayHub::recover_from_projection(1, &state).unwrap();
        assert_ne!(
            unpaired.history_lineage(),
            hub.history_lineage(),
            "without paired metadata the history cannot be proven, so it is new"
        );
    }

    /// `#deliverylineagestamp`: the out-of-band reconcile rebuild keeps queued
    /// updates, so a queued update must still name the history it was encoded
    /// in rather than the hub's current one.
    #[test]
    fn an_update_queued_before_a_rebuild_keeps_the_history_it_was_encoded_in() {
        let mut hub = RelayHub::from_text(1, "- do [#a]\n");
        hub.register(7).unwrap();
        let history = hub.history_lineage().to_string();
        assert!(hub.ensure_canonical_projection_receipt(7).unwrap());

        assert!(
            hub.reconcile_canonical_against_baseline("- do [#b]\n- do [#c]\n")
                .unwrap(),
            "the out-of-band correction rebuilds the canonical"
        );
        assert_ne!(hub.history_lineage(), history);

        let queued = hub.pending_updates(7).unwrap();
        assert!(!queued.is_empty(), "this rebuild path keeps queued updates");
        assert!(
            queued
                .iter()
                .all(|update| update.history_lineage == history),
            "the stamp is the encoding history, so a replica in the new history refuses it"
        );
    }

    #[test]
    fn delivery_history_lineage_mismatch_refuses_only_two_known_different_histories() {
        assert!(delivery_history_lineage_mismatch(Some("a"), Some("b")));
        assert!(!delivery_history_lineage_mismatch(Some("a"), Some("a")));
        assert!(
            !delivery_history_lineage_mismatch(Some("a"), None),
            "an older controller sends no stamp: unknown, not a mismatch"
        );
        assert!(
            !delivery_history_lineage_mismatch(None, Some("b")),
            "a registration from an older controller recorded none"
        );
        assert!(!delivery_history_lineage_mismatch(None, None));
        assert!(!delivery_history_lineage_mismatch(Some(""), Some("b")));
        assert!(!delivery_history_lineage_mismatch(Some("a"), Some("")));
    }

    #[test]
    fn lineage_fenced_document_op_promotes_retained_replica_reseed() {
        let source = RelayHub::from_text(1, "retained editor body\n");
        let retained_frontier = source.canonical_encoded_state();
        let mut recovered = RelayHub::new(2);
        recovered.begin_retained_replica_reseed();
        let lineage = recovered.lineage().to_string();

        assert_eq!(
            recovered
                .apply_document_op_delta_in_lineage(Some(&lineage), &retained_frontier)
                .unwrap(),
            DocumentOpDeltaOutcome::Applied { changed: true },
        );
        assert_eq!(recovered.canonical_text(), "retained editor body\n");
        assert!(
            !recovered.retained_replica_reseed_pending(),
            "the durable native frontier is the same promotion proof as a direct replica update"
        );
        assert!(recovered.commit_barrier_ready().unwrap());
    }

    /// `#componentownclose`: a retained editor frontier whose markers do not
    /// pair (the incident: `agent:loop` closed by `/agent:todo`) never promotes
    /// the fresh hub to readable/committable authority; the operator's repair
    /// of the markers promotes it on the next op.
    #[test]
    fn emptycanonicaldeadlock_an_empty_reseed_stays_fenced_until_text_arrives() {
        // A retained native replica that holds no text (or a zero-byte
        // bootstrap) must never promote the fresh controller's canonical: the
        // empty string would become readable, committable, and persistable
        // while the attached editor's buffer holds the whole document.
        let mut hub = RelayHub::new(3);
        hub.begin_retained_replica_reseed();
        let member = 45;
        hub.register(member).unwrap();
        let empty = RelayHub::from_text(9, "");
        hub.relay_update(member, &empty.canonical_encoded_state())
            .unwrap();
        assert_eq!(hub.canonical_text(), "");
        assert!(hub.retained_replica_reseed_pending());
        assert!(hub.retained_replica_reseed_empty());
        assert!(!hub.commit_barrier_ready().unwrap());
        assert!(!hub.commit_barrier().unwrap());

        // The editor publishes its operator-visible buffer: that text completes
        // the reseed and becomes canonical.
        let editor = ReplicaState::from_encoded(member, &hub.canonical_encoded_state()).unwrap();
        let before = editor.state_vector();
        editor.apply_local_edit(0, 0, "# doc\n\noperator text\n");
        hub.relay_update(member, &editor.diff(&before).unwrap())
            .unwrap();
        assert_eq!(hub.canonical_text(), "# doc\n\noperator text\n");
        assert!(!hub.retained_replica_reseed_pending());
        assert!(!hub.retained_replica_reseed_empty());
    }

    #[test]
    fn componentownclose_structurally_invalid_reseed_stays_fenced_until_repaired() {
        use agent_doc_element::sibling_span_fixture::{self as fx, LoopEdit, OpenerStyle};
        let broken = fx::document(
            OpenerStyle::HeadingPrefixed,
            LoopEdit::DeleteThroughTodoBody,
        );
        let source = RelayHub::from_text(1, &broken);
        let mut recovered = RelayHub::new(2);
        recovered.begin_retained_replica_reseed();
        let lineage = recovered.lineage().to_string();
        let outcome = recovered
            .apply_document_op_delta_in_lineage(Some(&lineage), &source.canonical_encoded_state())
            .unwrap();
        // The durable path already refuses to fold a structural break into a
        // clean (empty) canonical.
        assert_eq!(outcome, DocumentOpDeltaOutcome::StructuralQuarantined);
        assert!(recovered.retained_replica_reseed_pending());

        // The direct replica path folds the same frontier in, but the fence holds.
        let mut hub = RelayHub::new(3);
        hub.begin_retained_replica_reseed();
        let member = 44;
        hub.register(member).unwrap();
        hub.relay_update(member, &source.canonical_encoded_state())
            .unwrap();
        assert_eq!(hub.canonical_text(), broken);
        assert!(hub.retained_replica_reseed_pending());
        assert!(!hub.commit_barrier_ready().unwrap());
        assert!(!hub.commit_barrier().unwrap());
        let reason = hub.retained_replica_reseed_structural_refusal().unwrap();
        assert!(
            reason.contains("opened 'agent:loop' but closed '/agent:todo'"),
            "{reason}"
        );

        // The operator restores the close line and the todo: the next op
        // promotes the reseed.
        let editor = ReplicaState::from_encoded(member, &hub.canonical_encoded_state()).unwrap();
        let before = editor.state_vector();
        let repaired = fx::document(OpenerStyle::HeadingPrefixed, LoopEdit::DeleteRowsKeepClose);
        for (offset, delete_len, insert) in minimal_char_span_edits(&broken, &repaired).unwrap() {
            editor.apply_local_edit(offset, delete_len, &insert);
        }
        assert_eq!(editor.text(), repaired);
        hub.relay_update(member, &editor.diff(&before).unwrap())
            .unwrap();
        assert_eq!(hub.canonical_text(), repaired);
        assert!(!hub.retained_replica_reseed_pending());
        assert!(hub.retained_replica_reseed_structural_refusal().is_none());
        assert!(hub.commit_barrier_ready().unwrap());
    }

    /// `#componentownclose` live fence: on a running hub, a member update that
    /// deletes the loop close and the sibling todo opener is kept in the
    /// canonical (no compensating ops, nothing queued back to the editor), but
    /// the canonical is not a committable cut. The member's repair releases it,
    /// and the fence survives a controller handoff through the retained
    /// projection.
    #[test]
    fn componentownclose_live_marker_removal_fences_without_reverting_the_editor() {
        use agent_doc_element::sibling_span_fixture::{self as fx, LoopEdit, OpenerStyle};
        let valid = fx::document(OpenerStyle::HeadingPrefixed, LoopEdit::None);
        let broken = fx::document(
            OpenerStyle::HeadingPrefixed,
            LoopEdit::DeleteThroughTodoBody,
        );
        let mut hub = RelayHub::from_text(1, &valid);
        hub.establish_controller_projection();
        let member = 7;
        hub.register(member).unwrap();
        let editor = ReplicaState::from_encoded(member, &hub.canonical_encoded_state()).unwrap();
        assert!(hub.commit_barrier_ready().unwrap());
        // Drain the registration deliveries so only this update's are seen.
        for pending in hub.pending_updates(member).unwrap() {
            editor.apply_update(&pending.update).unwrap();
        }
        assert_eq!(editor.text(), valid);
        let queued_before = hub.pending_updates(member).unwrap().len();

        let before = editor.state_vector();
        for (offset, delete_len, insert) in minimal_char_span_edits(&valid, &broken).unwrap() {
            editor.apply_local_edit(offset, delete_len, &insert);
        }
        let packet = hub
            .relay_update(member, &editor.diff(&before).unwrap())
            .unwrap();
        assert!(!packet.targets.contains(&member));
        hub.fence_component_structure();

        assert_eq!(hub.canonical_text(), broken);
        assert_eq!(hub.member_text(member).as_deref(), Some(broken.as_str()));
        assert_eq!(hub.pending_updates(member).unwrap().len(), queued_before);
        assert!(!hub.awaits_canonical_projection(member));
        assert!(!hub.commit_barrier_ready().unwrap());
        assert!(!hub.commit_barrier().unwrap());
        assert!(
            hub.component_structure_refusal()
                .unwrap()
                .contains("opened 'agent:loop' but closed '/agent:todo'")
        );

        // A replacement controller reattaching to the retained projection keeps
        // refusing adoption.
        let projection = hub.retained_canonical_projection();
        assert!(projection.component_structure_fenced);
        let handed_off = RelayHub::from_retained_canonical_projection(2, &projection).unwrap();
        assert!(handed_off.component_structure_fenced());
        assert!(!handed_off.commit_barrier_ready().unwrap());

        // The operator restores the markers: the same op releases the fence.
        let repaired = fx::document(OpenerStyle::HeadingPrefixed, LoopEdit::DeleteRowsKeepClose);
        let before = editor.state_vector();
        for (offset, delete_len, insert) in minimal_char_span_edits(&broken, &repaired).unwrap() {
            editor.apply_local_edit(offset, delete_len, &insert);
        }
        hub.relay_update(member, &editor.diff(&before).unwrap())
            .unwrap();
        assert_eq!(hub.canonical_text(), repaired);
        assert!(!hub.component_structure_fenced());
        assert!(hub.component_structure_refusal().is_none());
        assert!(hub.commit_barrier_ready().unwrap());
    }

    #[test]
    fn no_op_or_wrong_lineage_document_op_cannot_promote_retained_replica_reseed() {
        let mut recovered = RelayHub::new(1);
        recovered.begin_retained_replica_reseed();
        let lineage = recovered.lineage().to_string();
        let empty = ReplicaState::new(2).encode_state();

        assert_eq!(
            recovered
                .apply_document_op_delta_in_lineage(Some(&lineage), &empty)
                .unwrap(),
            DocumentOpDeltaOutcome::Applied { changed: false },
        );
        assert!(recovered.retained_replica_reseed_pending());

        let source = RelayHub::from_text(3, "stale body\n");
        assert_eq!(
            recovered
                .apply_document_op_delta_in_lineage(
                    Some("wrong-lineage"),
                    &source.canonical_encoded_state(),
                )
                .unwrap(),
            DocumentOpDeltaOutcome::StaleLineage,
        );
        assert!(recovered.retained_replica_reseed_pending());
    }

    #[test]
    fn baseline_reconcile_rebuilds_canonical_from_out_of_band_correction() {
        // The core bug fix: after a corrupt commit, an out-of-band disk correction
        // (e.g. `git checkout HEAD`) must REBUILD the stale canonical from the
        // correction so the discarded content cannot re-commit on the next cycle.
        let mut hub = RelayHub::new(1);
        let editor = mint_client_id("intellij:rebuild-test");
        hub.register(editor).unwrap();
        // Canonical + the editor mirror hold the "corrupt" committed state.
        hub.apply_local(editor, 0, 0, "GOOD\nCORRUPT-RESPONSE\n")
            .unwrap();
        hub.record_committed_baseline("GOOD\nCORRUPT-RESPONSE\n");
        assert!(hub.canonical_text().contains("CORRUPT-RESPONSE"));

        // Operator corrects disk out of band (drops the corrupt block).
        let rebuilt = hub.reconcile_canonical_against_baseline("GOOD\n").unwrap();
        assert!(rebuilt, "an out-of-band correction rebuilds the canonical");
        assert_eq!(hub.canonical_text(), "GOOD\n", "disk wins on rebuild");
        assert!(
            !hub.canonical_text().contains("CORRUPT-RESPONSE"),
            "the discarded corrupt op is gone from the canonical"
        );
        // The editor mirror is reseeded from the corrected canonical, so a flush
        // cannot re-introduce the corruption.
        assert_eq!(hub.member_text(editor).as_deref(), Some("GOOD\n"));
        assert!(
            hub.commit_barrier_under_authority(CrdtAuthority::MultiReplica)
                .unwrap()
        );
        assert_eq!(
            hub.canonical_text(),
            "GOOD\n",
            "the post-rebuild commit barrier holds the correction, not the corruption"
        );
        assert_eq!(hub.last_committed_text_for_test(), Some("GOOD\n"));
    }

    #[test]
    fn baseline_reconcile_advances_marker_when_canonical_already_agrees() {
        // Disk diverged from the last recorded commit but the canonical already
        // reflects the new content (a normal hub-authored advance that simply was
        // not re-recorded) → no rebuild, but the marker advances so it is not
        // re-detected as out-of-band next time.
        let mut hub = RelayHub::new(1);
        hub.canonical.apply_local_edit(0, 0, "v2 body");
        hub.record_committed_baseline("v1 body");
        assert!(
            !hub.reconcile_canonical_against_baseline("v2 body").unwrap(),
            "canonical already agrees with disk → no rebuild"
        );
        assert_eq!(hub.last_committed_text_for_test(), Some("v2 body"));
    }

    // ---- apply_disk_change: the file-watch → CP-replica entry point ----

    #[test]
    fn apply_disk_change_is_a_noop_when_canonical_already_has_it() {
        // Goal 5: the editor authored the change (or a peer already pulled it), so
        // the canonical already reflects the disk text → reconcile is a no-op.
        let mut hub = RelayHub::from_text(1, "# plan\n\nbody\n");
        assert_eq!(
            hub.apply_disk_change("# plan\n\nbody\n").unwrap(),
            DiskChangeOutcome::AlreadyReconciled
        );
        assert_eq!(hub.canonical_text(), "# plan\n\nbody\n");
    }

    #[test]
    fn apply_disk_change_rebuilds_and_reports_editors_to_rebootstrap() {
        let mut hub = RelayHub::new(1);
        let editor = mint_client_id("intellij:disk-change-test");
        hub.register(editor).unwrap();
        hub.apply_local(editor, 0, 0, "GOOD\nCORRUPT-RESPONSE\n")
            .unwrap();
        hub.record_committed_baseline("GOOD\nCORRUPT-RESPONSE\n");

        // Operator corrects the file out of band (drops the corrupt block).
        let outcome = hub.apply_disk_change("GOOD\n").unwrap();
        assert_eq!(
            outcome,
            DiskChangeOutcome::RebuiltFromDisk { live_members: 1 },
            "an out-of-band deletion rebuilds canonical and flags the live editor"
        );
        assert_eq!(hub.canonical_text(), "GOOD\n", "disk wins on rebuild");
        // The hub-side mirror is corrected; the live editor buffer still needs a
        // replace-capable re-bootstrap (Phase D2) — reported, not silently dropped.
        assert_eq!(hub.member_text(editor).as_deref(), Some("GOOD\n"));
    }

    #[test]
    fn rebuilt_from_disk_flags_live_editors_for_replace_rebootstrap() {
        // D2: an out-of-band deletion rebuilds canonical; each live editor must be
        // flagged for a replace-capable re-bootstrap with the corrected text.
        let mut hub = RelayHub::new(1);
        let editor = mint_client_id("intellij:d2-test");
        hub.register(editor).unwrap();
        hub.apply_local(editor, 0, 0, "GOOD\nCORRUPT\n").unwrap();
        hub.record_committed_baseline("GOOD\nCORRUPT\n");
        assert!(hub.pending_rebootstrap_members().is_empty());

        // Operator deletes the corrupt block out of band.
        let outcome = hub.apply_disk_change("GOOD\n").unwrap();
        assert!(matches!(outcome, DiskChangeOutcome::RebuiltFromDisk { .. }));

        // The live editor is flagged, and the replace text is the corrected canonical.
        assert_eq!(hub.pending_rebootstrap_members(), vec![editor]);
        assert_eq!(hub.rebootstrap_text(), "GOOD\n");

        // Once the editor applies the replace, the flag clears (idempotent).
        assert!(hub.clear_rebootstrap(editor));
        assert!(hub.pending_rebootstrap_members().is_empty());
        assert!(!hub.clear_rebootstrap(editor));
    }

    #[test]
    fn apply_disk_change_is_idempotent_after_a_rebuild() {
        let mut hub = RelayHub::from_text(1, "GOOD\nCORRUPT\n");
        assert!(matches!(
            hub.apply_disk_change("GOOD\n").unwrap(),
            DiskChangeOutcome::RebuiltFromDisk { .. }
        ));
        // Re-delivering the same disk text is now a no-op — canonical agrees.
        assert_eq!(
            hub.apply_disk_change("GOOD\n").unwrap(),
            DiskChangeOutcome::AlreadyReconciled
        );
    }

    #[test]
    fn apply_disk_change_defers_when_no_commit_baseline_recorded() {
        // A hub allocated mid-session before its first finalize has no baseline;
        // the disk text is adopted as the baseline and the change is deferred to
        // the normal editor-delta / commit-barrier path (canonical untouched).
        let mut hub = RelayHub::new(1);
        assert_eq!(
            hub.apply_disk_change("brand new disk text\n").unwrap(),
            DiskChangeOutcome::BaselineDeferred
        );
        assert_eq!(
            hub.last_committed_text_for_test(),
            Some("brand new disk text\n"),
            "the disk text becomes the baseline so a later correction is detectable"
        );
    }

    // ---- #live-editor-reactive S1: reactive liveness core -------------------

    /// One liveness transition in the deterministic SimWorld model. Both the hub and
    /// a plain reference `BTreeMap<client_id, live>` consume the same op via a shared
    /// pure decision function (`apply_to_model`), so the reactive derived count can be
    /// compared against the model at every step.
    #[derive(Clone, Copy, Debug)]
    enum LivenessOp {
        Register(u64),
        Disconnect(u64),
        Reconnect(u64),
        Deregister(u64),
    }

    /// The shared pure decision function: fold one op into the reference model. A
    /// deregister removes the key (present-but-false in the hub, absent here — both
    /// are uncounted, so the counts stay in lockstep).
    fn apply_to_model(model: &mut std::collections::BTreeMap<u64, bool>, op: LivenessOp) {
        match op {
            LivenessOp::Register(id) => {
                model.insert(id, true);
            }
            LivenessOp::Disconnect(id) => {
                if let Some(live) = model.get_mut(&id) {
                    *live = false;
                }
            }
            LivenessOp::Reconnect(id) => {
                model.insert(id, true);
            }
            LivenessOp::Deregister(id) => {
                model.remove(&id);
            }
        }
    }

    fn apply_to_hub(hub: &mut RelayHub, op: LivenessOp) {
        match op {
            LivenessOp::Register(id) => hub.register(id).unwrap(),
            LivenessOp::Disconnect(id) => {
                hub.disconnect(id);
            }
            LivenessOp::Reconnect(id) => hub.reconnect(id).unwrap(),
            LivenessOp::Deregister(id) => {
                hub.deregister(id);
            }
        }
    }

    fn model_live_count(model: &std::collections::BTreeMap<u64, bool>) -> usize {
        model.values().filter(|live| **live).count()
    }

    #[test]
    fn reactive_live_count_matches_reference_model_across_transitions() {
        use LivenessOp::*;
        // Scripted SimWorld: register/disconnect/reconnect/deregister, including a
        // re-register of a previously deregistered id (exercises the present-but-false
        // cell being flipped back to true).
        let script = [
            Register(2),
            Register(3),
            Register(4),
            Disconnect(3),
            Reconnect(3),
            Disconnect(2),
            Disconnect(4),
            Deregister(3),
            Register(3),
            Reconnect(2),
            Reconnect(4),
        ];

        let mut hub = RelayHub::new(1);
        let mut model: std::collections::BTreeMap<u64, bool> = Default::default();
        assert_eq!(hub.live_count(), 0, "empty hub starts at 0 live editors");

        for (step, op) in script.into_iter().enumerate() {
            apply_to_hub(&mut hub, op);
            apply_to_model(&mut model, op);
            assert_eq!(
                hub.live_count(),
                model_live_count(&model),
                "reactive live_count diverged from model at step {step} after {op:?}",
            );
        }
    }

    #[test]
    fn deregistered_present_key_is_not_counted_live() {
        // The family is deferral-not-dealloc: a deregistered client_id's cell stays
        // present-but-false. It must never inflate the reactive live count.
        let mut hub = RelayHub::new(1);
        hub.register(2).unwrap();
        hub.register(3).unwrap();
        assert_eq!(hub.live_count(), 2);

        hub.deregister(2);
        assert_eq!(
            hub.live_count(),
            1,
            "deregistered member drops out of the count"
        );

        // Re-registering the same id flips the retained cell back to true.
        hub.register(2).unwrap();
        assert_eq!(
            hub.live_count(),
            2,
            "re-register flips the retained cell live"
        );
    }

    #[test]
    fn reactive_live_count_recomputes_on_each_transition() {
        // The count is a live reactive read, not a one-shot snapshot: reading it
        // before and after a transition must reflect the change.
        let mut hub = RelayHub::new(1);
        hub.register(2).unwrap();
        hub.register(3).unwrap();
        assert_eq!(hub.live_count(), 2);

        hub.disconnect(3);
        assert_eq!(
            hub.live_count(),
            1,
            "disconnect recomputes the derived count"
        );

        hub.reconnect(3).unwrap();
        assert_eq!(
            hub.live_count(),
            2,
            "reconnect recomputes the derived count"
        );
    }

    /// `#lazilyscopeadopt` — the edge-set-vs-observer-registry test applied to the
    /// liveness core: *anything surviving an invalidation is not a graph edge*.
    ///
    /// `live_editor_count` observes every present liveness key, so its dependency
    /// set is the thing that could grow without bound in a long-lived controller.
    /// Reconnect churn on a **stable** client identity (what `mint_client_id`
    /// produces — a deterministic id from a stable string identity) must not add
    /// an edge per cycle: the same key re-materializes the same cell.
    #[test]
    fn reconnect_churn_on_stable_identity_does_not_grow_the_liveness_edge_set() {
        let mut hub = RelayHub::new(1);
        hub.register(2).unwrap();
        // Force the derived count to compute so its dependency edges exist.
        assert_eq!(hub.live_count(), 1);
        let baseline = hub.ctx.dependency_count(&hub.live_editor_count);

        for _ in 0..64 {
            hub.deregister(2);
            assert_eq!(hub.live_count(), 0);
            hub.register(2).unwrap();
            assert_eq!(hub.live_count(), 1);
        }

        assert_eq!(
            hub.ctx.dependency_count(&hub.live_editor_count),
            baseline,
            "register/deregister churn on one stable identity must not accumulate \
             dependency edges on the derived live-editor count",
        );
    }

    /// `#lazilyscopeadopt` — the liveness edge set is bounded by the number of
    /// **distinct** editor identities for the document, not by connection churn.
    /// That bound is why the hub's reactive state needs no `ctx.scope()`: the hub
    /// owns a private `ThreadSafeContext` that is dropped with the hub, and within
    /// one hub the graph stops growing once every identity has been seen.
    #[test]
    fn liveness_edge_set_is_bounded_by_distinct_identities_not_churn() {
        let mut hub = RelayHub::new(1);
        for id in 2..=9u64 {
            hub.register(id).unwrap();
        }
        assert_eq!(hub.live_count(), 8);
        let saturated = hub.ctx.dependency_count(&hub.live_editor_count);

        // Every identity has now been seen; a second full churn pass adds nothing.
        for id in 2..=9u64 {
            hub.deregister(id);
        }
        assert_eq!(hub.live_count(), 0);
        for id in 2..=9u64 {
            hub.register(id).unwrap();
        }
        assert_eq!(hub.live_count(), 8);

        assert_eq!(
            hub.ctx.dependency_count(&hub.live_editor_count),
            saturated,
            "the derived count's edge set must saturate at the distinct-identity \
             count instead of growing with each connection cycle",
        );
    }

    /// `#attachauthorattribution` (2026-11-05 IDE restart): with no editor
    /// replica attached, agent-doc projected queue markers into the canonical
    /// through several CP writes. The buffer the restarted editor shows (the
    /// generation before them) and every intermediate generation are attributed
    /// ancestors of the canonical; the canonical itself is not.
    #[test]
    fn binary_authored_writes_attribute_every_generation_they_carried_forward() {
        let disk = "- ### 📥 do [#first]\n- ### 📥 do [#second]\n  - #review\n";
        let claimed =
            "- ### ☑️ [#subagent:first#3] do [#first]\n- ### 📥 do [#second]\n  - #review\n";
        let pending =
            "- ### ☑️ [#subagent:first#3] do [#first]\n- ### 📥 do [#second]\n  - 📥 #review\n";
        let mut hub = RelayHub::from_text(1, disk);
        assert!(
            hub.binary_attributed_ancestors().is_empty(),
            "nothing written yet"
        );
        hub.apply_binary_authored_replace(disk, claimed, "queue_claim_runtime_projection")
            .unwrap();
        hub.apply_binary_authored_replace(claimed, pending, "queue_claim_runtime_projection")
            .unwrap();
        let ancestors = hub.binary_attributed_ancestors();
        assert_eq!(
            ancestors
                .iter()
                .map(|a| a.content_hash.as_str())
                .collect::<Vec<_>>(),
            vec![content_hash(claimed).as_str(), content_hash(disk).as_str()],
            "newest first"
        );
        assert!(
            ancestors
                .iter()
                .all(|a| a.source == "queue_claim_runtime_projection")
        );
        // A relay recycle reattaches to the retained projection with its record.
        let recycled =
            RelayHub::from_retained_canonical_projection(1, &hub.retained_canonical_projection())
                .unwrap();
        assert_eq!(recycled.binary_attributed_ancestors(), ancestors);
        // An unattributed hub (a cold controller) attributes nothing.
        let cold = RelayHub::from_text(1, pending);
        assert!(cold.binary_attributed_ancestors().is_empty());
    }

    /// A retained binary target may reach the relay through a durable editor
    /// frontier before the owning CP Effect replays. The replay is a text no-op,
    /// but its exact base remains a safe attach ancestor of that target.
    #[test]
    fn idempotent_binary_target_attests_its_exact_expected_cut() {
        let expected = "# Queue\n\n- pending item\n";
        let target = "# Queue\n\n- completed item\n";
        let mut hub = RelayHub::from_text(1, target);
        assert!(hub.binary_attributed_ancestors().is_empty());

        assert!(
            hub.attest_binary_authored_target(
                expected,
                target,
                "retained_transition_projection_effect",
            )
            .unwrap()
        );
        assert_eq!(
            hub.binary_attributed_ancestors(),
            vec![BinaryAttributedAncestor {
                content_hash: content_hash(expected),
                source: "retained_transition_projection_effect".to_string(),
            }]
        );
        assert!(
            hub.attest_binary_authored_target(
                expected,
                "# Queue\n\n- unrelated target\n",
                "retained_transition_projection_effect",
            )
            .is_err(),
            "a non-canonical target must never mint attach provenance"
        );
    }

    /// A controller handoff may project a new binary branch before the retained
    /// editor republishes the predecessor branch. The newer write must not
    /// erase provenance for that still-live exact tip.
    #[test]
    fn retained_binary_branch_keeps_attach_provenance_across_controller_handoff() {
        let editor_cut = "# Queue\n\n- pending item\n";
        let retained_target = "# Queue\n\n- completed item\n";
        let controller_cut = "# Queue\n\n- pending item\n\ncontroller restart\n";
        let controller_target = format!("{controller_cut}- projected marker\n");

        let mut predecessor = RelayHub::from_text(1, editor_cut);
        predecessor
            .apply_binary_authored_replace(
                editor_cut,
                retained_target,
                "retained_transition_projection_effect",
            )
            .unwrap();

        let mut successor = RelayHub::from_text(1, controller_cut);
        successor.seed_binary_write_attribution(predecessor.binary_write_attribution().clone());
        successor
            .apply_binary_authored_replace(
                controller_cut,
                &controller_target,
                "crdt_handoff_queue_attempt_projection",
            )
            .unwrap();
        assert_eq!(
            successor.binary_attributed_ancestors(),
            vec![BinaryAttributedAncestor {
                content_hash: content_hash(controller_cut),
                source: "crdt_handoff_queue_attempt_projection".to_string(),
            }]
        );

        // The retained editor frontier now wins the canonical content. This is
        // deliberately not a binary write in the successor process.
        successor
            .apply_canonical_replace(&controller_target, retained_target)
            .unwrap();
        assert_eq!(
            successor.binary_attributed_ancestors(),
            vec![BinaryAttributedAncestor {
                content_hash: content_hash(editor_cut),
                source: "retained_transition_projection_effect".to_string(),
            }],
            "the exact predecessor tip must recover its expected editor cut"
        );

        let recycled = RelayHub::from_retained_canonical_projection(
            1,
            &successor.retained_canonical_projection(),
        )
        .unwrap();
        assert_eq!(
            recycled.binary_attributed_ancestors(),
            successor.binary_attributed_ancestors(),
            "the alternate retained run must survive relay recycle"
        );
    }

    /// `#attachauthorattribution`: an editor-relayed change is not agent-doc's
    /// own op. After it, nothing is attributed until a binary write lands, and
    /// then only the generation that write started from, never anything older.
    #[test]
    fn an_unattributed_canonical_change_breaks_the_binary_write_run() {
        let base = "alpha\n";
        let marked = "📥 alpha\n";
        let mut hub = RelayHub::from_text(1, base);
        hub.register(2).unwrap();
        hub.apply_binary_authored_replace(base, marked, "queue_claim_runtime_projection")
            .unwrap();
        assert_eq!(hub.binary_attributed_ancestors().len(), 1);
        // The operator types through a live editor replica.
        hub.apply_local(2, 0, 0, "operator ").unwrap();
        let typed = hub.canonical_text();
        assert_ne!(typed, marked);
        assert!(
            hub.binary_attributed_ancestors().is_empty(),
            "the newest canonical change was not a recorded binary write"
        );
        let projected = format!("{typed}☑️ done\n");
        hub.apply_binary_authored_replace(&typed, &projected, "queue_claim_runtime_projection")
            .unwrap();
        let ancestors: Vec<String> = hub
            .binary_attributed_ancestors()
            .into_iter()
            .map(|a| a.content_hash)
            .collect();
        assert_eq!(ancestors, vec![content_hash(&typed)]);
        assert!(!ancestors.contains(&content_hash(base)));
        assert!(!ancestors.contains(&content_hash(marked)));
        // A plain CP replace (not recorded as binary-authored, e.g. a recovery
        // roll-forward) also ends the run.
        hub.apply_canonical_replace(&projected, "rolled forward\n")
            .unwrap();
        assert!(hub.binary_attributed_ancestors().is_empty());
    }

    #[test]
    fn the_binary_write_run_is_bounded() {
        let mut attribution = BinaryWriteAttribution::default();
        for n in 0..(BINARY_WRITE_ATTRIBUTION_CAPACITY + 10) {
            attribution.record(&format!("h{n}"), &format!("h{}", n + 1), "cp_write");
        }
        let tip = format!("h{}", BINARY_WRITE_ATTRIBUTION_CAPACITY + 10);
        let ancestors = attribution.ancestors_of(&tip);
        assert_eq!(ancestors.len(), BINARY_WRITE_ATTRIBUTION_CAPACITY);
        assert_eq!(
            ancestors.first().map(|a| a.content_hash.clone()),
            Some(format!("h{}", BINARY_WRITE_ATTRIBUTION_CAPACITY + 9))
        );
        assert!(attribution.ancestors_of("h3").is_empty(), "not the tip");
        // A no-op write records nothing and keeps the run.
        attribution.record(&tip, &tip, "cp_write");
        assert_eq!(
            attribution.ancestors_of(&tip).len(),
            BINARY_WRITE_ATTRIBUTION_CAPACITY
        );
    }

    /// `#statewordinterleave` (agent-loop `agent-doc-bugs.md`, 2026-11-21
    /// 08:04Z): the row `🟡 [#subagent:lzeffectvoid#1] amend core-v1` became
    /// `🟡 running [#subagent:lzeffectvoid#1] amend core-v1`.
    ///
    /// `queue start` repainted that row to `🚧` and its `agent:active` status
    /// to `running`. The JetBrains buffer still showed the pre-start text plus
    /// unaccepted operator typing, so the plugin refused to overwrite it,
    /// registered a replacement replica bootstrapped from that canonical, and
    /// published the IDE buffer through it (`#idebufferauthority`) as ONE
    /// splice from the first difference (the `agent:active` status word) to the
    /// last (the row's glyph) — about 8.5K characters, a 60,462-byte delta.
    /// Between that bootstrap and the publication the controller applied
    /// another item's start projection (`tsiftgraft`, `**Status:** claimed` →
    /// `running`) inside that span. The CRDT union materialized the concurrent
    /// `running` at the far edge of the re-authored span — between the stale
    /// `🟡` the buffer restored and ` [#…#1]` — and the next claim repaint wrote
    /// the glyph's space back in front of it.
    ///
    /// A coarse local splice now keeps the identity of every whole line it
    /// re-inserts unchanged, so the concurrent status edit stays in its own
    /// entry and the restored row keeps exactly the buffer's text.
    #[test]
    fn ide_buffer_publication_never_moves_a_concurrent_status_word_into_a_queue_row() {
        fn row(text: &str, lz: &str, ts: &str) -> String {
            text.replace("{lz}", lz).replace("{ts}", ts)
        }
        let template = concat!(
            "## Active <!-- agent:active -->\n",
            "- **Running** (2)\n",
            "  - `queue-free:199c068128dc` — amend core-v1\n",
            "    - **Status:** {lz}\n",
            "  - `queue-free:8aaf82a313d8` — What does tsift graft do?\n",
            "    - **Status:** {ts}\n",
            "<!-- /agent:active -->\n",
            "\n",
            "## Run <!-- agent:queue id=\"main\" -->\n",
            "- ### 🙋 decide on #lzeffectvoid: amend core-v1, or defer it?\n",
            "  - {lzglyph} [#subagent:lzeffectvoid#1] amend core-v1\n",
            "- ### 🙋 decide whether to land the tsift graft prototypes\n",
            "  - {tsglyph} [#subagent:tsiftgraft#1] What does tsift graft do?\n",
            "<!-- /agent:queue -->\n",
        );
        let doc = |lz: &str, lz_glyph: &str, ts: &str, ts_glyph: &str| {
            row(template, lz, ts)
                .replace("{lzglyph}", lz_glyph)
                .replace("{tsglyph}", ts_glyph)
        };
        // Both items claimed; the editor shows exactly this.
        let claimed = doc("claimed", "🟡", "claimed", "🟡");
        let mut hub = RelayHub::from_text(1, &claimed);
        let lineage = hub.lineage().to_string();

        // `queue start` for lzeffectvoid: one binary-authored CP write.
        let lz_started = doc("running", "🚧", "claimed", "🟡");
        hub.apply_binary_authored_replace(&claimed, &lz_started, "queue_claim_runtime_projection")
            .unwrap();

        // The editor refused that projection over unaccepted typing and
        // registers a replacement replica bootstrapped at this canonical.
        hub.register(9).unwrap();
        let replacement = ReplicaState::from_encoded(9, &hub.canonical_encoded_state()).unwrap();
        let bootstrap_frontier = replacement.state_vector();
        let bootstrap_text = replacement.text();
        assert_eq!(bootstrap_text, lz_started);

        // Concurrently, before the publication arrives, tsiftgraft starts.
        let ts_started = doc("running", "🚧", "running", "🚧");
        hub.apply_binary_authored_replace(
            &lz_started,
            &ts_started,
            "queue_claim_runtime_projection",
        )
        .unwrap();

        // `#idebufferauthority`: the plugin publishes its buffer with ONE splice
        // (`singleSpliceBatchUtil`): common prefix and suffix peeled, everything
        // between re-authored.
        let buffer = claimed.clone();
        let old: Vec<char> = bootstrap_text.chars().collect();
        let new: Vec<char> = buffer.chars().collect();
        let mut prefix = 0;
        while prefix < old.len() && prefix < new.len() && old[prefix] == new[prefix] {
            prefix += 1;
        }
        let mut suffix = 0;
        while suffix < old.len() - prefix
            && suffix < new.len() - prefix
            && old[old.len() - 1 - suffix] == new[new.len() - 1 - suffix]
        {
            suffix += 1;
        }
        let insert: String = new[prefix..new.len() - suffix].iter().collect();
        assert!(
            insert.contains("What does tsift graft do?"),
            "the splice spans the concurrent edit: {insert:?}"
        );
        replacement.apply_local_edit(prefix as u32, (old.len() - prefix - suffix) as u32, &insert);
        assert_eq!(replacement.text(), buffer);
        let delta = replacement.diff(&bootstrap_frontier).unwrap();
        assert_eq!(
            hub.apply_document_op_delta_in_lineage(Some(&lineage), &delta)
                .unwrap(),
            DocumentOpDeltaOutcome::Applied { changed: true }
        );

        // The buffer wins its own edits (lzeffectvoid back to claimed); the
        // concurrent tsiftgraft start stays where the controller wrote it.
        assert_eq!(hub.canonical_text(), doc("claimed", "🟡", "running", "🚧"));
    }
}

#[cfg(test)]
#[path = "crdt_relay_edit_cost_tests.rs"]
mod edit_cost_tests;
#[cfg(test)]
mod moved_claim_row_tests {
    use super::*;

    /// The editor moves `base`'s claimed row (to `moved`) while the binary
    /// repaints its lifecycle marker on the old line (`projected`).
    fn race(base: &str, projected: &str, moved: &str) -> String {
        let mut hub = RelayHub::from_text(1, base);
        hub.register(2).unwrap();
        let editor = ReplicaState::from_encoded(2, &hub.canonical_encoded_state()).unwrap();
        let frontier = editor.state_vector();
        for (offset, delete_len, text) in minimal_char_span_edits(base, moved).unwrap() {
            editor.apply_local_edit(offset, delete_len, &text);
        }
        let update = editor.diff(&frontier).unwrap();
        hub.apply_canonical_replace(base, projected).unwrap();
        hub.relay_update(2, &update).unwrap();
        hub.canonical_text()
    }

    /// `#claimfollowedit` (sdk-dev.md, 2026-12-19): the operator moved a claimed
    /// row under another parent while the claim's `🟡` -> `🚧` repaint was in
    /// flight. The repaint's characters were anchored to the deleted line, so
    /// they survived in front of the next row (`🚧- ### B …`): the B heading
    /// stopped being a list item and the queue tree under it changed shape.
    /// The relay drops that orphaned projection on ingest.
    #[test]
    fn a_marker_repaint_racing_a_row_move_never_orphans_onto_the_next_row() {
        const BASE: &str = concat!(
            "<!-- agent:queue -->\n",
            "- ### A [#q-aaaaaaaaaaaa]\n",
            "  - Is this moot?\n",
            "  - 🟡 [#subagent:x#1] What do you recommend?\n",
            "- ### B [#q-bbbbbbbbbbbb]\n",
            "  - **Next:** you ▫️ <!-- agent-doc:reply -->\n",
            "<!-- /agent:queue -->\n",
        );
        const MOVED: &str = concat!(
            "<!-- agent:queue -->\n",
            "- ### A [#q-aaaaaaaaaaaa]\n",
            "  - Is this moot?\n",
            "- ### B [#q-bbbbbbbbbbbb]\n",
            "  - **Next:** you ▫️ <!-- agent-doc:reply -->\n",
            "    - 🟡 [#subagent:x#1] What do you recommend?\n",
            "<!-- /agent:queue -->\n",
        );
        let projected = BASE.replace("🟡 [#subagent:x#1]", "🚧 [#subagent:x#1]");
        let bare_base = BASE.replace("🟡 [#subagent:x#1] ", "");
        let bare_projected =
            bare_base.replace("  - What do you", "  - 🚧 [#subagent:x#1] What do you");
        let bare_moved = MOVED.replace("🟡 [#subagent:x#1] ", "");
        for (base, projected, moved) in [
            (BASE.to_string(), projected, MOVED.to_string()),
            (
                BASE.to_string(),
                BASE.replace("🟡", "🚧"),
                bare_moved.clone(),
            ),
            (bare_base, bare_projected, bare_moved),
        ] {
            let text = race(&base, &projected, &moved);
            assert!(
                text.lines().any(|line| line == "- ### B [#q-bbbbbbbbbbbb]"),
                "the next row is still a list item: {text}"
            );
            assert!(
                text.lines()
                    .any(|line| line.starts_with("    - ")
                        && line.ends_with("What do you recommend?")),
                "the moved row is a list item under its new parent: {text}"
            );
            assert!(
                text.lines().all(|line| {
                    let trimmed = line.trim_start();
                    trimmed.starts_with("- ") || trimmed.starts_with("<!--") || trimmed.is_empty()
                }),
                "no queue line is left outside a list item: {text}"
            );
        }
    }
}
