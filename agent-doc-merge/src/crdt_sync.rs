//! State-vector sync protocol primitive (`#crdtauth1sv`).
//!
//! The deferred half of `#crdtauth1`. Where [`crate::crdt::merge_by_component`]
//! rebuilds throwaway CRDTs from text and runs a whole-state merge
//! every cycle, this module models the **incremental per-replica state-vector
//! exchange** the CRDT-authority plan calls for
//! (`tasks/agent-doc/plan-crdt-authority-model.md`, phase 2):
//!
//! - Each [`ReplicaState`] keeps its lazily [`TextCrdt`] **across cycles** (a durable
//!   replica), instead of being rebuilt from text each merge.
//! - A sync exchanges only the updates the other side is **missing**:
//!   `peer.encode_state_as_update(my_state_vector)`. The state vector is a compact
//!   per-client causal summary, not the whole document — so a sync ships a delta,
//!   not a snapshot.
//! - Convergence is **commutative, associative, idempotent**; op identities make
//!   duplicate and out-of-order delivery safe, so lagged delivery self-heals once
//!   the gap is filled — never a permanent conflict, never data loss.
//!
//! This is the protocol **primitive + tests** only. Rewiring the live
//! `merge_by_component` call sites onto it and wiring the FFI-node ↔ supervisor
//! channel are follow-up rungs. The authority gate (sync only under
//! `CrdtAuthority::MultiReplica`; the `GitAuthoritative` / ephemeral path keeps
//! rebuilding from git) lives in `agent-doc-orchestration` over this primitive,
//! since the authority layer lives there.

use anyhow::{Context, Result};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
use lazily::{OpId, TextCrdt, TextOp, TextVersionVector};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

mod change_journal;
mod local_ops;
use change_journal::ChangeJournal;
pub use change_journal::TextSplice;
use local_ops::{LocalJournal, OrderElem, OrderIndex};

thread_local! {
    /// Full-state encodes this thread actually computed (cache misses of
    /// [`ReplicaState::encode_state`]).
    static ENCODE_STATE_MISSES: Cell<u64> = const { Cell::new(0) };
    /// Whole-graph text projections this thread computed (cache misses of
    /// [`ReplicaState::text`]).
    static TEXT_PROJECTION_MISSES: Cell<u64> = const { Cell::new(0) };
    /// [`ReplicaState::preview_update_text`] calls on this thread that cloned
    /// the whole operation graph because the visible order could not answer.
    static PREVIEW_GRAPH_FORKS: Cell<u64> = const { Cell::new(0) };
}

/// Process-wide source of [`ReplicaState::text_revision`] values.
/// Every replica draws from one counter, so a revision
/// names exactly one visible text in this process even across a canonical that
/// was replaced wholesale (a rebuild from disk mints a fresh epoch whose state
/// vector restarts at the same counters as the epoch it replaced).
static NEXT_TEXT_REVISION: AtomicU64 = AtomicU64::new(1);

fn mint_text_revision() -> u64 {
    NEXT_TEXT_REVISION.fetch_add(1, Ordering::Relaxed)
}

/// One revision of a replica's visible text, shared by every reader of that
/// revision.
///
/// A controller serving a large session document used to hand each reader its
/// own copy of the projection and its own SHA-256 of it: on haiven-dev
/// 2026-11-23 the 659 KB `sdk-dev.md` was copied and hashed ~400 times in 12
/// minutes for queue claims, closeouts, steering checks and idle watches that
/// all read the same few revisions. A snapshot is the replica's own projection
/// buffer behind an [`Arc`], so a reader costs a reference count, and its hash
/// is computed at most once per revision by whichever reader asks first; a
/// concurrent reader of the same revision waits on that one computation instead
/// of starting another.
///
/// The snapshot is immutable. When the replica next edits its projection while
/// a snapshot is still held, the edit copies the buffer first (copy-on-write),
/// so a reader never observes text from a later revision. Memory stays bounded
/// to the replica's current projection plus whatever older revisions readers
/// are still holding; the replica itself retains only its latest revision.
#[derive(Clone)]
pub struct TextSnapshot {
    revision: u64,
    text: Arc<String>,
    content_hash: Arc<OnceLock<String>>,
}

impl TextSnapshot {
    /// The [`ReplicaState::text_revision`] this text was materialized at.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn as_str(&self) -> &str {
        self.text.as_str()
    }

    /// The SHA-256 content hash ([`agent_doc_hash::content_hash`]), computed
    /// once per revision and shared with every other snapshot of it.
    pub fn content_hash(&self) -> &str {
        self.content_hash
            .get_or_init(|| agent_doc_hash::content_hash(self.text.as_str()))
    }

    /// Whether two snapshots share one materialized buffer (diagnostics/tests).
    pub fn shares_materialization_with(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.text, &other.text)
    }
}

impl std::ops::Deref for TextSnapshot {
    type Target = str;

    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl std::fmt::Debug for TextSnapshot {
    // Never dump a whole session document into a log line or panic message.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TextSnapshot")
            .field("revision", &self.revision)
            .field("len", &self.text.len())
            .finish()
    }
}

/// How many [`ReplicaState::text`] calls on this thread had to order the
/// whole operation graph instead of answering from the cached projection.
#[doc(hidden)]
pub fn text_projection_misses_on_this_thread() -> u64 {
    TEXT_PROJECTION_MISSES.with(Cell::get)
}

/// How many [`ReplicaState::preview_update_text`] calls on this thread cloned
/// and re-projected the whole operation graph.
#[doc(hidden)]
pub fn preview_graph_forks_on_this_thread() -> u64 {
    PREVIEW_GRAPH_FORKS.with(Cell::get)
}

/// How many [`ReplicaState::encode_state`] calls on this thread had to walk and
/// encode the whole operation graph. Lets callers in other crates assert that a
/// hot path pays at most one full encode per graph mutation.
#[doc(hidden)]
pub fn encode_state_misses_on_this_thread() -> u64 {
    ENCODE_STATE_MISSES.with(Cell::get)
}

/// A durable per-replica CRDT state — one participant (an editor's FFI node, or
/// the supervisor) in a multi-replica document session.
///
/// Backed by a lazily [`TextCrdt`] (replacing the former Yjs `Doc`). Unlike
/// [`crate::crdt::CrdtDoc`] used by the rebuild-from-text merge, a `ReplicaState`
/// is **kept across cycles**: it accumulates ops and exchanges only deltas with its
/// peers via [`ReplicaState::state_vector`] (a `version_vector` frontier) /
/// [`ReplicaState::diff`] (`delta_since`) / [`ReplicaState::apply_update`]
/// (`apply_delta`). Version vectors remain compact JSON. Text-op updates use a
/// versioned zstd-compressed MessagePack envelope, with legacy JSON decoding so
/// durable pending/outbox data written by older binaries remains replayable.
pub struct ReplicaState {
    text: RefCell<TextCrdt>,
    /// Exact serialized causal frontier for the current operation graph.
    ///
    /// `TextCrdt::version_vector` walks every retained operation. Idle
    /// supervisors ask for the same revision repeatedly, so recomputing that
    /// frontier on every read turns an otherwise compact reply into O(history)
    /// controller work. Preserve the wire bytes until a real local or remote
    /// mutation invalidates them.
    cached_state_vector: RefCell<Option<Vec<u8>>>,
    /// Materializing a lazily `TextCrdt` walks and orders its complete operation
    /// graph. Controller idle checks ask for the same projection repeatedly, so
    /// retain it until a mutation the order cannot fold. A folded remote edit
    /// refreshes this string from the order instead of dropping it: clearing it
    /// made every small delivery on a large session document reorder the whole
    /// graph inside the IDE process.
    ///
    /// Held behind an [`Arc`] so [`Self::text_snapshot`] shares it with readers
    /// instead of copying it; an edit while a snapshot
    /// is outstanding copies on write.
    cached_text: RefCell<Option<Arc<String>>>,
    /// Identity of the current visible text. Advances on
    /// every mutation that can change the projection — a local splice, a remote
    /// batch that stored a new operation, insert or tombstone alike — and never
    /// otherwise. The state vector is not a substitute: a tombstone delivered
    /// behind a later op from the same peer, or a fresh epoch rebuilt from text,
    /// changes the text without moving the per-peer maxima.
    text_revision: Cell<u64>,
    /// The shared content-hash slot for `text_revision`, so every snapshot of
    /// one revision computes the hash at most once between them.
    cached_text_hash: RefCell<Option<(u64, Arc<OnceLock<String>>)>>,
    /// Whole-document text builds this replica performed: graph projections,
    /// folded-order projections, and copy-on-write copies of a projection a
    /// snapshot still held. Readers of an unchanged revision never add to it.
    text_materializations: Cell<u64>,
    /// Codepoint count paired with `cached_text`. Keeping it separately makes
    /// repeated appends constant-time instead of rescanning the whole projection.
    cached_text_chars: Cell<Option<usize>>,
    /// A codepoint/byte boundary in the cached projection, normally the end of
    /// the preceding edit. Repeated typing translates its next offset without
    /// walking the document prefix again.
    cached_edit_anchor: Cell<Option<(usize, usize)>>,
    /// Exact local splices waiting for the next state-bearing operation. Editor
    /// bursts call the FFI once per DocumentEvent, but publishing happens once per
    /// burst; defer lazily's graph ordering to that existing publish boundary and
    /// compose adjacent keystrokes before touching the CRDT.
    pending_local_edits: RefCell<Vec<PendingLocalEdit>>,
    /// Editor reconnects can replay the exact retained snapshot on every pull.
    /// Keep one bounded payload so the common retry loop is rejected before
    /// `TextCrdt::apply_delta`, which otherwise materializes the graph twice even
    /// when every operation is already known.
    last_applied_update: RefCell<Option<Vec<u8>>>,
    /// The exact version vector paired with `cached_state_vector`. Local minting
    /// only advances this replica's own counter, so it is maintained in place
    /// instead of re-walking every element (`#replicadiffcost`).
    cached_version_vector: RefCell<Option<TextVersionVector>>,
    /// Every graph element in projection order, matching the CRDT graph
    /// WITHOUT `pending_local_edits`. Lets a local edit mint its ops without
    /// lazily's whole-tree `ordered_ids` projection. Remote updates are folded
    /// in as they arrive (`#replicaremoteflush`); `None` only until the next
    /// graph projection or local edit rebuilds it after a declined fold.
    visible_order: RefCell<Option<OrderIndex>>,
    /// Elements whose state changed since an exact version-vector base, so
    /// `diff` answers a caught-up peer without scanning the document.
    local_journal: RefCell<Option<LocalJournal>>,
    /// Set when the order failed to spell the replica's projection. The replica
    /// then keeps lazily's own edit and delta paths for its lifetime.
    local_fast_path_refused: Cell<bool>,
    /// The exact [`Self::encode_state`] bytes for the current operation graph.
    ///
    /// A full-state encode is `delta_since(∅)` over every retained element,
    /// then a columnar MessagePack + zstd pass that decodes itself again to
    /// self-verify: on a 500 KB session document that is ~150 MB of transient
    /// allocation and most of a second of CPU. One controller replica RPC used
    /// to pay it four or five times for the SAME graph (history-size probe,
    /// retained canonical projection, visible-delivery check, projection
    /// observation), all while holding the document's hub lock, so editor
    /// requests queued behind it and the freed buffers pinned glibc arenas at
    /// their high-water mark. Cleared by every mutation of `text`.
    cached_encoded_state: RefCell<Option<Vec<u8>>>,
    /// The graph weight (stored elements plus
    /// tombstones) and encoded byte length at the last full encode, so a
    /// size-budget check can scale it instead of encoding again.
    encoded_size_sample: Cell<Option<(usize, usize)>>,
    /// The visible text's changes since a text revision, as byte splices
    /// (`#incrementalreconcile`). Off (`None`) until the first
    /// [`Self::text_changes_since`] asks, so only a replica whose changeset
    /// a reader follows (the controller's canonical) pays for it.
    change_journal: RefCell<Option<ChangeJournal>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingLocalEdit {
    offset: usize,
    delete_len: usize,
    insert: String,
    insert_chars: usize,
}

impl PendingLocalEdit {
    /// Compose the common contiguous typing/deletion shapes without changing
    /// their causal meaning. Offsets in `next` address the projection after
    /// `self`, while the retained edit addresses the projection before it.
    fn try_compose(&mut self, next: &Self) -> bool {
        let next_end = next.offset.saturating_add(next.delete_len);
        let inserted_end = self.offset.saturating_add(self.insert_chars);
        if next.delete_len == 0 && next.offset == inserted_end {
            self.insert.push_str(&next.insert);
            self.insert_chars = self.insert_chars.saturating_add(next.insert_chars);
            return true;
        }
        if self.offset <= next.offset && next_end <= inserted_end {
            let relative_start = next.offset - self.offset;
            let relative_end = relative_start + next.delete_len;
            let start_byte = char_to_byte_index(&self.insert, relative_start);
            let end_byte = char_to_byte_index(&self.insert, relative_end);
            self.insert
                .replace_range(start_byte..end_byte, &next.insert);
            self.insert_chars = self.insert_chars - next.delete_len + next.insert_chars;
            return true;
        }
        if next.insert.is_empty() && next.offset == inserted_end {
            self.delete_len = self.delete_len.saturating_add(next.delete_len);
            return true;
        }
        if next.insert.is_empty() && next_end == self.offset {
            self.offset = next.offset;
            self.delete_len = self.delete_len.saturating_add(next.delete_len);
            return true;
        }
        false
    }
}

const COMPACT_TEXT_OPS_MAGIC: &[u8] = b"ADCR1:";
/// Columnar/delta envelope (`#bootstrapsize`). See [`encode_columnar_ops`].
const COLUMNAR_TEXT_OPS_MAGIC: &[u8] = b"ADCR2:";

/// Struct-of-arrays projection of a `TextOp` batch, with the two integer columns
/// that dominate the payload delta-encoded.
///
/// `#bootstrapsize`: measured on a real 57KB session document whose bootstrap had
/// grown to 815,754 bytes (88,630 ops, ZERO tombstones, ONE peer). Array-of-structs
/// interleaves `id`/`origin`/`deleted` per character, so zstd never sees the
/// regularity: counters are near-sequential, `peer` is usually constant, and
/// `origin` is nearly always the preceding character (that document had just
/// **2 distinct** origin deltas across 88,630 ops). Grouping each field into its
/// own column and storing counters as deltas exposes all of it. Measured on that
/// same real payload: 815,754 -> 416,392 bytes, a 2.0x reduction.
///
/// Note a plain struct-of-arrays regrouping that keeps `OpId` opaque is NOT
/// enough — measured at only 1.2x. The win requires decomposing `OpId` into
/// scalar columns so the deltas are visible.
#[derive(serde::Serialize, serde::Deserialize)]
struct ColumnarOps {
    /// Every op's character, concatenated. Compresses as ordinary text.
    chars: String,
    /// `id.counter`, delta-encoded against the previous op's counter.
    id_counter_delta: Vec<i64>,
    /// `id.peer` per op. Usually one repeated value.
    id_peer: Vec<u64>,
    /// Per op: 1 when `origin` is `Some`, 0 for `None` (document start).
    origin_present: Vec<u8>,
    /// For present origins only: `id.counter - origin.counter`.
    origin_counter_delta: Vec<i64>,
    /// For present origins only: `origin.peer`.
    origin_peer: Vec<u64>,
    /// Sparse tombstones: index into the op sequence, plus the delete's own OpId.
    del_idx: Vec<u32>,
    del_counter: Vec<u64>,
    del_peer: Vec<u64>,
}

/// Rebuild `OpId`s from scalar columns.
///
/// `OpId`'s fields are private and it exposes no constructor, but it derives
/// serde and encodes as a 2-element array, so a `(counter, peer)` tuple has a
/// byte-identical MessagePack representation. Done in one bulk conversion rather
/// than per-op. `opid_serde_shape_is_a_counter_peer_pair` pins this assumption so
/// a lazily upgrade that changes the representation fails loudly here instead of
/// silently corrupting a payload.
pub(crate) fn opids_from_pairs(pairs: &[(u64, u64)]) -> Result<Vec<OpId>> {
    let bytes = rmp_serde::to_vec(pairs).context("encode OpId scalar pairs")?;
    rmp_serde::from_slice(&bytes).context("rebuild OpIds from scalar pairs")
}

fn encode_columnar_ops(ops: &[TextOp]) -> Result<Vec<u8>> {
    let mut columns = ColumnarOps {
        chars: String::with_capacity(ops.len()),
        id_counter_delta: Vec::with_capacity(ops.len()),
        id_peer: Vec::with_capacity(ops.len()),
        origin_present: Vec::with_capacity(ops.len()),
        origin_counter_delta: Vec::new(),
        origin_peer: Vec::new(),
        del_idx: Vec::new(),
        del_counter: Vec::new(),
        del_peer: Vec::new(),
    };
    let mut previous_counter: i64 = 0;
    for (index, op) in ops.iter().enumerate() {
        columns.chars.push(op.ch);
        let counter = i64::try_from(op.id.counter()).context("op counter exceeds i64")?;
        columns.id_counter_delta.push(counter - previous_counter);
        previous_counter = counter;
        columns.id_peer.push(op.id.peer());
        match op.origin {
            Some(origin) => {
                columns.origin_present.push(1);
                let origin_counter =
                    i64::try_from(origin.counter()).context("origin counter exceeds i64")?;
                columns.origin_counter_delta.push(counter - origin_counter);
                columns.origin_peer.push(origin.peer());
            }
            None => columns.origin_present.push(0),
        }
        if let Some(deleted) = op.deleted {
            columns
                .del_idx
                .push(u32::try_from(index).context("op index exceeds u32")?);
            columns.del_counter.push(deleted.counter());
            columns.del_peer.push(deleted.peer());
        }
    }
    let packed = rmp_serde::to_vec(&columns).context("encode columnar text ops as MessagePack")?;
    let compressed =
        zstd::stream::encode_all(packed.as_slice(), 3).context("compress columnar text ops")?;
    let compressed = BASE64_STANDARD.encode(compressed);
    let mut encoded = Vec::with_capacity(COLUMNAR_TEXT_OPS_MAGIC.len() + compressed.len());
    encoded.extend_from_slice(COLUMNAR_TEXT_OPS_MAGIC);
    encoded.extend_from_slice(compressed.as_bytes());
    Ok(encoded)
}

fn decode_columnar_ops(compressed: &[u8]) -> Result<Vec<TextOp>> {
    let compressed = BASE64_STANDARD
        .decode(compressed)
        .context("decode columnar text-op base64")?;
    let packed =
        zstd::stream::decode_all(compressed.as_slice()).context("decompress columnar text ops")?;
    let columns: ColumnarOps =
        rmp_serde::from_slice(&packed).context("decode columnar text ops")?;

    let count = columns.id_counter_delta.len();
    let mut absolute_counters = Vec::with_capacity(count);
    let mut previous_counter: i64 = 0;
    for delta in &columns.id_counter_delta {
        // `#netadv7`: the deltas are untrusted wire input; an overflowing sum
        // panicked under overflow checks (and wrapped silently without them).
        previous_counter = previous_counter
            .checked_add(*delta)
            .context("op counter delta overflows")?;
        absolute_counters.push(previous_counter);
    }
    let id_pairs = absolute_counters
        .iter()
        .zip(columns.id_peer.iter())
        .map(|(counter, peer)| {
            Ok((
                u64::try_from(*counter).context("negative op counter")?,
                *peer,
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    let ids = opids_from_pairs(&id_pairs)?;

    let origin_pairs = {
        let mut cursor = 0usize;
        let mut pairs = Vec::with_capacity(columns.origin_counter_delta.len());
        for (index, present) in columns.origin_present.iter().enumerate() {
            if *present == 0 {
                continue;
            }
            let counter = *absolute_counters
                .get(index)
                .context("origin column longer than op column")?;
            let delta = *columns
                .origin_counter_delta
                .get(cursor)
                .context("missing origin counter delta")?;
            let peer = *columns
                .origin_peer
                .get(cursor)
                .context("missing origin peer")?;
            let origin_counter = counter
                .checked_sub(delta)
                .context("origin counter delta overflows")?;
            pairs.push((
                u64::try_from(origin_counter).context("negative origin counter")?,
                peer,
            ));
            cursor += 1;
        }
        pairs
    };
    let origins = opids_from_pairs(&origin_pairs)?;

    let del_pairs = columns
        .del_counter
        .iter()
        .zip(columns.del_peer.iter())
        .map(|(counter, peer)| (*counter, *peer))
        .collect::<Vec<_>>();
    let deletes = opids_from_pairs(&del_pairs)?;
    let mut deleted_by_index = std::collections::HashMap::with_capacity(deletes.len());
    for (slot, index) in columns.del_idx.iter().enumerate() {
        deleted_by_index.insert(
            *index as usize,
            *deletes.get(slot).context("missing delete OpId")?,
        );
    }

    let mut origin_cursor = 0usize;
    let mut ops = Vec::with_capacity(count);
    for (index, ch) in columns.chars.chars().enumerate() {
        let origin = if columns.origin_present.get(index).copied().unwrap_or(0) == 1 {
            let origin = origins
                .get(origin_cursor)
                .copied()
                .context("missing rebuilt origin")?;
            origin_cursor += 1;
            Some(origin)
        } else {
            None
        };
        ops.push(TextOp {
            id: *ids.get(index).context("missing rebuilt op id")?,
            ch,
            origin,
            deleted: deleted_by_index.get(&index).copied(),
        });
    }
    Ok(ops)
}

/// Encode a text-op batch for controller, FFI, and reliable-sync transport.
///
/// Character CRDTs carry an op per codepoint plus tombstones. JSON made a
/// modest markdown buffer expand into tens of megabytes and starved foreground
/// controller reads. MessagePack removes field-name repetition and zstd makes
/// the retained frame proportional enough for interactive closeout.
pub fn encode_update_ops(ops: &[TextOp]) -> Result<Vec<u8>> {
    // `#bootstrapsize`: prefer the columnar/delta envelope (measured 2.0x smaller
    // on a real 815KB bootstrap). It is self-verified before use: a wire format
    // that fails to round-trip must never reach a peer, so any error — or any
    // mismatch — silently falls back to the ADCR1 envelope, which every reader
    // still decodes.
    if let Ok(columnar) = encode_columnar_ops(ops)
        && let Some(body) = columnar.strip_prefix(COLUMNAR_TEXT_OPS_MAGIC)
        && decode_columnar_ops(body).is_ok_and(|decoded| ops_equivalent(&decoded, ops))
    {
        return Ok(columnar);
    }
    let packed = rmp_serde::to_vec(ops).context("encode text ops as MessagePack")?;
    let compressed =
        zstd::stream::encode_all(packed.as_slice(), 3).context("compress MessagePack text ops")?;
    // Keep the envelope UTF-8 so the existing NUL-terminated editor/JNA seam
    // carries compact updates safely during rolling upgrades.
    let compressed = BASE64_STANDARD.encode(compressed);
    let mut encoded = Vec::with_capacity(COMPACT_TEXT_OPS_MAGIC.len() + compressed.len());
    encoded.extend_from_slice(COMPACT_TEXT_OPS_MAGIC);
    encoded.extend_from_slice(compressed.as_bytes());
    Ok(encoded)
}

/// True when two op batches are field-for-field identical. Used to self-verify a
/// newly encoded envelope before it is allowed onto the wire.
fn ops_equivalent(left: &[TextOp], right: &[TextOp]) -> bool {
    left.len() == right.len()
        && left.iter().zip(right.iter()).all(|(a, b)| {
            a.id == b.id && a.ch == b.ch && a.origin == b.origin && a.deleted == b.deleted
        })
}

/// Decode the columnar envelope, the compact envelope, or a pre-upgrade JSON
/// `Vec<TextOp>`. Every historical format stays readable: durable pending/outbox
/// data written by older binaries must remain replayable after an upgrade.
pub fn decode_update_ops(update: &[u8]) -> Result<Vec<TextOp>> {
    let ops = if let Some(compressed) = update.strip_prefix(COLUMNAR_TEXT_OPS_MAGIC) {
        decode_columnar_ops(compressed)?
    } else if let Some(compressed) = update.strip_prefix(COMPACT_TEXT_OPS_MAGIC) {
        let compressed = BASE64_STANDARD
            .decode(compressed)
            .context("decode compact text-op base64")?;
        let packed = zstd::stream::decode_all(compressed.as_slice())
            .context("decompress MessagePack text ops")?;
        rmp_serde::from_slice(&packed).context("decode MessagePack text ops")?
    } else {
        serde_json::from_slice(update).context("decode legacy JSON text ops")?
    };
    validate_text_ops(&ops)?;
    Ok(ops)
}

/// Reject a malformed text-op graph before [`TextCrdt::apply_delta`] can
/// materialize it.
///
/// Every valid insert is minted after its origin, so following `origin` links
/// must strictly decrease the Lamport counter. That single invariant makes an
/// origin cycle impossible. A retained editor generation once submitted a
/// self-origin edge after controller replacement; `TextCrdt::text()` then
/// traversed that one-node cycle forever while the hub mutex remained held.
/// Validate the immutable graph and delete clock at the wire boundary so an
/// invalid replica is quarantined without mutating canonical or mirror state.
pub fn validate_text_ops(ops: &[TextOp]) -> Result<()> {
    for op in ops {
        if let Some(origin) = op.origin {
            anyhow::ensure!(
                origin.counter() < op.id.counter(),
                "invalid text-op origin: origin counter {} must precede op counter {}",
                origin.counter(),
                op.id.counter(),
            );
        }
        if let Some(deleted) = op.deleted {
            anyhow::ensure!(
                deleted.counter() > op.id.counter(),
                "invalid text-op deletion: delete counter {} must follow op counter {}",
                deleted.counter(),
                op.id.counter(),
            );
        }
    }
    Ok(())
}

/// Largest incoming batch checked through the order index's per-id lookup
/// (`#replicapositiondrift`); a larger one is checked in one pass over the graph.
const HISTORY_CHECK_INDEX_LIMIT: usize = 1024;

/// A remote update restated an element this replica already stores with a
/// different character or origin (`#replicapositiondrift`).
///
/// Op ids are unique within one history, so the update was encoded against a
/// different history that reuses this replica's ids (typically a controller
/// epoch rebuilt from text under the same canonical client id). Applying it
/// would tombstone and anchor by id onto unrelated characters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DivergentHistory {
    /// Incoming ops whose id is stored here with different content.
    pub conflicting_ops: usize,
    /// Peer of the first conflicting op id.
    pub first_peer: u64,
    /// Lamport counter of the first conflicting op id.
    pub first_counter: u64,
    /// The character this replica stores under that id.
    pub local_ch: char,
    /// The character the update claims for that id.
    pub incoming_ch: char,
}

impl std::fmt::Display for DivergentHistory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "remote update was encoded against a different CRDT history: {} op(s) restate stored ids with different content (first id {}@{}: stored {:?}, incoming {:?}); refusing the apply so nothing lands at a stale position (#replicapositiondrift)",
            self.conflicting_ops,
            self.first_counter,
            self.first_peer,
            self.local_ch,
            self.incoming_ch,
        )
    }
}

impl std::error::Error for DivergentHistory {}

impl ReplicaState {
    /// Create a fresh empty replica with a stable `client_id` (the CRDT peer id).
    /// Distinct replicas MUST use distinct ids so concurrent inserts order
    /// deterministically (lazily tiebreaks same-position concurrent inserts by
    /// peer).
    pub fn new(client_id: u64) -> Self {
        let text = TextCrdt::new(client_id);
        let version_vector = text.version_vector();
        let state_vector = serde_json::to_vec(&version_vector).unwrap_or_default();
        Self {
            text: RefCell::new(text),
            cached_state_vector: RefCell::new(Some(state_vector)),
            cached_text: RefCell::new(Some(Arc::new(String::new()))),
            text_revision: Cell::new(mint_text_revision()),
            cached_text_hash: RefCell::new(None),
            text_materializations: Cell::new(0),
            cached_text_chars: Cell::new(Some(0)),
            cached_edit_anchor: Cell::new(Some((0, 0))),
            pending_local_edits: RefCell::new(Vec::new()),
            last_applied_update: RefCell::new(None),
            local_journal: RefCell::new(Some(LocalJournal::new(version_vector.clone()))),
            cached_version_vector: RefCell::new(Some(version_vector)),
            visible_order: RefCell::new(Some(OrderIndex::empty())),
            local_fast_path_refused: Cell::new(false),
            cached_encoded_state: RefCell::new(None),
            encoded_size_sample: Cell::new(None),
            change_journal: RefCell::new(None),
        }
    }

    /// Create a replica seeded from plain text in linear time.
    pub fn from_text(client_id: u64, text: &str) -> Self {
        let text_chars = text.chars().count();
        let crdt = TextCrdt::from_str(client_id, text);
        let version_vector = crdt.version_vector();
        let state_vector = serde_json::to_vec(&version_vector).unwrap_or_default();
        Self {
            text: RefCell::new(crdt),
            cached_state_vector: RefCell::new(Some(state_vector)),
            cached_text: RefCell::new(Some(Arc::new(text.to_owned()))),
            text_revision: Cell::new(mint_text_revision()),
            cached_text_hash: RefCell::new(None),
            text_materializations: Cell::new(0),
            cached_text_chars: Cell::new(Some(text_chars)),
            cached_edit_anchor: Cell::new(Some((text_chars, text.len()))),
            pending_local_edits: RefCell::new(Vec::new()),
            last_applied_update: RefCell::new(None),
            local_journal: RefCell::new(Some(LocalJournal::new(version_vector.clone()))),
            cached_version_vector: RefCell::new(Some(version_vector)),
            // Built from the graph by the first local edit.
            visible_order: RefCell::new(None),
            local_fast_path_refused: Cell::new(false),
            cached_encoded_state: RefCell::new(None),
            encoded_size_sample: Cell::new(None),
            change_journal: RefCell::new(None),
        }
    }

    /// Bootstrap a replica from a previously encoded state (the durable boundary
    /// checkpoint / a peer's full snapshot on first contact). `apply_delta` of the
    /// snapshot preserves each element's `OpId`, so the reconstructed replica shares
    /// identity with its origin and later deltas merge conflict-free.
    pub fn from_encoded(client_id: u64, state: &[u8]) -> Result<Self> {
        let replica = Self::new(client_id);
        replica.apply_update(state)?;
        Ok(replica)
    }

    /// Bootstrap from an encoded state whose exact visible projection was
    /// captured at the same authority frontier.
    ///
    /// Controller handoff owns that atomic pairing. Carrying the projection
    /// avoids immediately walking a retained operation graph merely to recover
    /// text the outgoing controller had already materialized.
    pub fn from_encoded_with_cached_text(
        client_id: u64,
        state: &[u8],
        cached_text: &str,
    ) -> Result<Self> {
        let replica = Self::from_encoded(client_id, state)?;
        *replica.cached_text.borrow_mut() = Some(Arc::new(cached_text.to_owned()));
        replica.bump_text_revision();
        replica
            .cached_text_chars
            .set(Some(cached_text.chars().count()));
        replica
            .cached_edit_anchor
            .set(Some((cached_text.chars().count(), cached_text.len())));
        Ok(replica)
    }

    fn ensure_cached_text(&self) {
        if self.cached_text.borrow().is_some() {
            return;
        }
        TEXT_PROJECTION_MISSES.with(|misses| misses.set(misses.get() + 1));
        self.count_text_materialization();
        let projected = self.text.borrow().text();
        let projected_chars = projected.chars().count();
        self.cached_text_chars.set(Some(projected_chars));
        self.cached_edit_anchor
            .set(Some((projected_chars, projected.len())));
        *self.cached_text.borrow_mut() = Some(Arc::new(projected));
        // The read that pays for one graph projection also rebuilds the order,
        // so the next foldable delivery can refresh [Self::cached_text] in
        // place. Remote-only editor replicas never take the local-edit path
        // that used to be the only rebuild.
        self.ensure_visible_order();
    }

    /// Prove an order that remote folds changed still spells lazily's
    /// projection, or refuse the fast path for this replica's lifetime. Runs
    /// where the projection is materialized anyway, while no local edit is
    /// pending (the graph and the projection then describe one frontier).
    fn verify_folded_order(&self) {
        if !self.pending_local_edits.borrow().is_empty() {
            return;
        }
        let verdict = {
            let order = self.visible_order.borrow();
            let cached = self.cached_text.borrow();
            match (order.as_ref(), cached.as_deref()) {
                (Some(order), Some(projection)) if !order.is_verified() => {
                    Some(order.spells(projection))
                }
                _ => None,
            }
        };
        match verdict {
            Some(true) => {
                if let Some(order) = self.visible_order.borrow_mut().as_mut() {
                    order.mark_verified();
                }
            }
            Some(false) => self.refuse_local_fast_path(),
            None => {}
        }
    }

    /// Never let a derived index decide where an edit lands when it disagrees
    /// with lazily's projection: keep lazily's paths, and re-derive the
    /// frontier from the graph.
    fn refuse_local_fast_path(&self) {
        self.local_fast_path_refused.set(true);
        self.invalidate_local_indexes();
    }

    fn flush_pending_local_edits(&self) {
        let edits = std::mem::take(&mut *self.pending_local_edits.borrow_mut());
        if edits.is_empty() {
            return;
        }
        // Both the minted fast path and lazily's own path below mutate `text`.
        *self.cached_encoded_state.borrow_mut() = None;
        self.rebase_local_journal_if_oversized();
        if self.mint_pending_local_edits(&edits) {
            return;
        }
        let mut text = self.text.borrow_mut();
        for edit in edits {
            if edit.delete_len > 0 {
                text.delete_range(edit.offset, edit.delete_len);
            }
            if !edit.insert.is_empty() {
                text.insert_str(edit.offset, &edit.insert);
            }
        }
        self.invalidate_local_indexes();
    }

    /// Forget every structure derived from the operation graph except the text
    /// projection (whose owner decides separately). The next state vector
    /// re-derives the version vector and restarts the journal there.
    fn invalidate_local_indexes(&self) {
        *self.cached_state_vector.borrow_mut() = None;
        *self.cached_version_vector.borrow_mut() = None;
        *self.visible_order.borrow_mut() = None;
        *self.local_journal.borrow_mut() = None;
    }

    /// Mint `edits` without lazily's whole-graph projection (`#replicadiffcost`).
    ///
    /// Produces exactly the operations `TextCrdt::delete_range` then
    /// `TextCrdt::insert_str` would mint per edit, in the same order: one fresh
    /// counter per tombstoned visible element, then a chain of fresh ids whose
    /// first origin is the visible element before `offset`. They are applied in
    /// one `apply_delta_unprojected`, which stores them verbatim and advances the
    /// clock to the last minted counter. Returns `false`, touching nothing, when
    /// no verified visible order is available; the caller then takes lazily's
    /// own path.
    fn mint_pending_local_edits(&self, edits: &[PendingLocalEdit]) -> bool {
        let mut visible_slot = self.visible_order.borrow_mut();
        let Some(visible) = visible_slot.as_mut().filter(|order| order.is_verified()) else {
            return false;
        };
        // Size the batch first so a bad position falls back before any mutation.
        let mut length = visible.len();
        let mut minted = 0usize;
        for edit in edits {
            if edit.offset > length {
                return false;
            }
            let deleted = edit.delete_len.min(length - edit.offset);
            length -= deleted;
            minted += deleted + edit.insert_chars;
            length += edit.insert_chars;
        }
        let clock = self.text.borrow().clock();
        let (peer, first_counter) = (clock.peer(), clock.counter());
        let pairs = (1..=minted as u64)
            .map(|step| (first_counter + step, peer))
            .collect::<Vec<_>>();
        let Ok(ids) = opids_from_pairs(&pairs) else {
            return false;
        };
        let mut ids = ids.into_iter();
        let mut ops = Vec::with_capacity(minted);
        for edit in edits {
            let deleted = edit.delete_len.min(visible.len() - edit.offset);
            ops.extend(
                visible.delete_visible(edit.offset, deleted, || ids.next().expect("sized above")),
            );
            if edit.insert_chars == 0 {
                continue;
            }
            let mut origin = edit
                .offset
                .checked_sub(1)
                .and_then(|index| visible.visible_at(index))
                .map(|elem| elem.id);
            let mut run = Vec::with_capacity(edit.insert_chars);
            for ch in edit.insert.chars() {
                let id = ids.next().expect("sized above");
                let elem = OrderElem {
                    id,
                    origin,
                    ch,
                    deleted: None,
                };
                ops.push(elem.to_op());
                run.push(elem);
                origin = Some(id);
            }
            visible.insert_local_run(edit.offset, run);
        }
        drop(visible_slot);
        self.text.borrow_mut().apply_delta_unprojected(&ops);
        debug_assert_eq!(
            self.text.borrow().clock().counter(),
            first_counter + minted as u64
        );
        if minted == 0 {
            return true;
        }
        let last_counter = first_counter + minted as u64;
        {
            let mut cached_vv = self.cached_version_vector.borrow_mut();
            *self.cached_state_vector.borrow_mut() = cached_vv.as_mut().map(|vv| {
                let slot = vv.entry(peer).or_insert(0);
                *slot = (*slot).max(last_counter);
                serde_json::to_vec(vv).unwrap_or_default()
            });
        }
        let mut journal_slot = self.local_journal.borrow_mut();
        if let Some(journal) = journal_slot.as_mut() {
            for op in &ops {
                journal.record(op);
            }
        }
        true
    }

    /// Rebase an oversized journal at the replica's current exact frontier,
    /// before the next batch is recorded, so the diff that follows a large
    /// edit still answers from the journal.
    fn rebase_local_journal_if_oversized(&self) {
        let oversized = self
            .local_journal
            .borrow()
            .as_ref()
            .is_some_and(LocalJournal::needs_rebase);
        if oversized {
            *self.local_journal.borrow_mut() = self
                .cached_version_vector
                .borrow()
                .clone()
                .map(LocalJournal::new);
        }
    }

    /// This replica's exact version vector, re-deriving it (and restarting the
    /// journal from it) after a remote mutation or a lazily-path flush.
    fn current_version_vector(&self) -> TextVersionVector {
        self.flush_pending_local_edits();
        if let Some(cached) = self.cached_version_vector.borrow().as_ref() {
            return cached.clone();
        }
        let version_vector = self.text.borrow().version_vector();
        *self.cached_version_vector.borrow_mut() = Some(version_vector.clone());
        if !self.local_fast_path_refused.get() && self.local_journal.borrow().is_none() {
            *self.local_journal.borrow_mut() = Some(LocalJournal::new(version_vector.clone()));
        }
        version_vector
    }

    /// Rebuild the order from the graph if it is missing, and prove it (or a
    /// remotely folded one) spells the cached projection. Called only while no
    /// local edit is pending, so the graph and the projection describe the
    /// same frontier.
    fn ensure_visible_order(&self) {
        if self.local_fast_path_refused.get() || !self.pending_local_edits.borrow().is_empty() {
            return;
        }
        if self.visible_order.borrow().is_none() {
            let ops = self.text.borrow().delta_since(&TextVersionVector::new());
            *self.visible_order.borrow_mut() = Some(OrderIndex::from_ops(&ops));
        }
        self.verify_folded_order();
    }

    fn queue_local_edit(&self, edit: PendingLocalEdit) {
        let mut pending = self.pending_local_edits.borrow_mut();
        if pending
            .last_mut()
            .is_some_and(|last| last.try_compose(&edit))
        {
            return;
        }
        pending.push(edit);
    }

    /// The current converged text.
    ///
    /// An owned copy of the cached projection. Readers that only inspect the
    /// text should prefer [`Self::text_snapshot`], which shares the projection
    /// instead of copying it.
    pub fn text(&self) -> String {
        self.ensure_cached_text();
        if let Some(cached) = self.cached_text.borrow().as_ref() {
            return String::clone(cached);
        }
        unreachable!("ensure_cached_text must materialize the projection")
    }

    /// The current visible text as a shared, immutable [`TextSnapshot`].
    /// Every call at one [`Self::text_revision`]
    /// returns the same buffer and the same hash slot; the projection is built
    /// at most once per revision, and only if no earlier read or edit already
    /// holds it.
    pub fn text_snapshot(&self) -> TextSnapshot {
        self.ensure_cached_text();
        let text = self
            .cached_text
            .borrow()
            .as_ref()
            .map(Arc::clone)
            .expect("ensure_cached_text must materialize the projection");
        let revision = self.text_revision.get();
        let content_hash = {
            let mut slot = self.cached_text_hash.borrow_mut();
            match slot.as_ref() {
                Some((cached_revision, hash)) if *cached_revision == revision => Arc::clone(hash),
                _ => {
                    let hash = Arc::new(OnceLock::new());
                    *slot = Some((revision, Arc::clone(&hash)));
                    hash
                }
            }
        };
        TextSnapshot {
            revision,
            text,
            content_hash,
        }
    }

    /// Identity of the current visible text. See the `text_revision` field:
    /// equal values within one process mean byte-identical text, and every
    /// change to the text — deletions included — yields a new value.
    pub fn text_revision(&self) -> u64 {
        self.text_revision.get()
    }

    /// The visible text's changes from text revision `revision` to the
    /// current one, as sequential byte splices (`#incrementalreconcile`):
    /// applied in order to the text of `revision`, they spell
    /// [`Self::text_snapshot`]. Local edits record their exact splice;
    /// a folded remote batch records the runs whose visibility it changed,
    /// found from the operation order rather than by comparing texts.
    ///
    /// `None` when the journal does not reach back to `revision`: the first
    /// call (which starts the journal at the current revision), a revision
    /// of another replica, a remote batch re-projected from the graph, or a
    /// journal that outgrew its bound. Changes before `revision` are dropped:
    /// a reader asks from the revision it last read.
    pub fn text_changes_since(&self, revision: u64) -> Option<Vec<TextSplice>> {
        let current = self.text_revision.get();
        let mut journal = self.change_journal.borrow_mut();
        match journal.as_mut() {
            Some(journal) => journal.since(revision),
            None => {
                *journal = Some(ChangeJournal::new(current));
                (revision == current).then(Vec::new)
            }
        }
    }

    /// Record one text change in the change journal, when it is on.
    fn journal_text_change(&self, from: u64, splices: Option<Vec<TextSplice>>) {
        if let Some(journal) = self.change_journal.borrow_mut().as_mut() {
            let to = self.text_revision.get();
            match splices {
                Some(splices) => journal.record(from, to, splices),
                None => journal.restart(to),
            }
        }
    }

    /// Whole-document text builds this replica has performed. See the
    /// `text_materializations` field.
    pub fn text_materializations(&self) -> u64 {
        self.text_materializations.get()
    }

    fn bump_text_revision(&self) {
        self.text_revision.set(mint_text_revision());
    }

    fn count_text_materialization(&self) {
        self.text_materializations
            .set(self.text_materializations.get().saturating_add(1));
    }

    /// Apply a local edit: delete `delete_len` chars at char `offset`, then insert
    /// `insert` there. `offset` and `delete_len` are CODEPOINT (char) units — they
    /// index lazily's char-indexed [`TextCrdt`] directly. Editor plugins convert
    /// their UTF-16 offsets to codepoint offsets before calling the FFI
    /// (`agent_doc_replica_apply_local`), so this must never re-interpret them as
    /// byte offsets: `text[..byte_off]` slices mid-multibyte-character and panics,
    /// which (under `panic = unwind` + the FFI `catch_unwind` guard) degrades the
    /// editor sync for that file, or (under `panic = abort`) kills the host IDE.
    /// Both values saturate to the current char count.
    ///
    /// `#statewordinterleave`: a replacement that re-inserts whole lines it also
    /// deletes is applied as the line-minimal edits between the two, so the
    /// characters of every unchanged line keep their CRDT identity. See
    /// [`line_preserving_splices`].
    pub fn apply_local_edit(&self, offset: u32, delete_len: u32, insert: &str) {
        if delete_len == 0 && insert.is_empty() {
            return;
        }
        self.ensure_cached_text();
        self.ensure_visible_order();
        let total_chars = self
            .cached_text_chars
            .get()
            .expect("cached projection must have a codepoint count");
        let start_char = (offset as usize).min(total_chars);
        let end_char = start_char
            .saturating_add(delete_len as usize)
            .min(total_chars);
        if end_char > start_char && insert.contains('\n') {
            let parts = {
                let cached = self.cached_text.borrow();
                let current = cached
                    .as_ref()
                    .expect("cached projection must remain materialized");
                let anchor = self
                    .cached_edit_anchor
                    .get()
                    .unwrap_or((total_chars, current.len()));
                let start_byte = char_to_byte_index_near(current, start_char, anchor);
                let end_byte = char_to_byte_index_near(current, end_char, anchor);
                line_preserving_splices(&current[start_byte..end_byte], insert)
            };
            if let Some(parts) = parts {
                // Highest offset first: each part addresses the pre-edit text.
                for (relative, part_delete, part_insert) in parts {
                    self.apply_exact_local_edit(start_char + relative, part_delete, &part_insert);
                }
                return;
            }
        }
        self.apply_exact_local_edit(start_char, end_char - start_char, insert);
    }

    /// Apply exactly one local splice at codepoint `offset` (already clamped to
    /// the projection), without line-preserving refinement.
    fn apply_exact_local_edit(&self, offset: usize, delete_len: usize, insert: &str) {
        self.ensure_cached_text();
        self.ensure_visible_order();
        let total_chars = self
            .cached_text_chars
            .get()
            .expect("cached projection must have a codepoint count");
        let start_char = offset.min(total_chars);
        let end_char = start_char.saturating_add(delete_len).min(total_chars);
        let actual_delete = end_char - start_char;
        let inserted_chars = insert.chars().count();
        if actual_delete == 0 && insert.is_empty() {
            return;
        }
        let from = self.text_revision.get();
        let journaled = self.change_journal.borrow().is_some();
        let splice;
        {
            let mut cached = self.cached_text.borrow_mut();
            let shared = cached
                .as_mut()
                .expect("cached projection must remain materialized");
            // A reader still holding this revision's snapshot keeps its text:
            // the edit copies the buffer rather than mutating it underneath.
            if Arc::strong_count(shared) > 1 {
                self.count_text_materialization();
            }
            let current = Arc::make_mut(shared);
            if start_char == total_chars && actual_delete == 0 {
                splice = journaled.then(|| TextSplice {
                    start: current.len(),
                    removed_len: 0,
                    inserted: insert.to_owned(),
                });
                current.push_str(insert);
                self.cached_edit_anchor
                    .set(Some((start_char + inserted_chars, current.len())));
            } else {
                let anchor = self
                    .cached_edit_anchor
                    .get()
                    .unwrap_or((total_chars, current.len()));
                let start_byte = char_to_byte_index_near(current, start_char, anchor);
                let end_byte = char_to_byte_index_near(current, end_char, anchor);
                splice = journaled.then(|| TextSplice {
                    start: start_byte,
                    removed_len: end_byte - start_byte,
                    inserted: insert.to_owned(),
                });
                current.replace_range(start_byte..end_byte, insert);
                self.cached_edit_anchor.set(Some((
                    start_char + inserted_chars,
                    start_byte + insert.len(),
                )));
            }
        }
        self.cached_text_chars
            .set(Some(total_chars - actual_delete + inserted_chars));
        self.bump_text_revision();
        if let Some(splice) = splice {
            self.journal_text_change(from, Some(vec![splice]));
        }
        self.queue_local_edit(PendingLocalEdit {
            offset: start_char,
            delete_len: actual_delete,
            insert: insert.to_owned(),
            insert_chars: inserted_chars,
        });
    }

    /// This replica's version vector, encoded (JSON) for the wire. The **compact
    /// per-peer frontier**, NOT the whole document: a peer replies with
    /// [`diff`](Self::diff) carrying only the ops this frontier is missing.
    pub fn state_vector(&self) -> Vec<u8> {
        self.flush_pending_local_edits();
        if let Some(cached) = self.cached_state_vector.borrow().as_ref() {
            return cached.clone();
        }
        let encoded = serde_json::to_vec(&self.current_version_vector()).unwrap_or_default();
        *self.cached_state_vector.borrow_mut() = Some(encoded.clone());
        encoded
    }

    /// Whether this replica already contains every operation named by `state_vector`.
    ///
    /// A decodable vector is not necessarily an ancestor of this replica: a peer
    /// can retain operations from an obsolete branch after the canonical replica
    /// was rebuilt from a text projection. Incremental bootstrap is safe only when
    /// every retained counter is at or behind this replica's counter.
    pub fn covers_state_vector(&self, state_vector: &[u8]) -> Result<bool> {
        self.flush_pending_local_edits();
        let retained: TextVersionVector =
            serde_json::from_slice(state_vector).context("decode version vector")?;
        let current = self.current_version_vector();
        Ok(retained.iter().all(|(peer, retained_counter)| {
            current.get(peer).copied().unwrap_or_default() >= *retained_counter
        }))
    }

    /// The incremental update carrying exactly the ops `their_sv` is missing
    /// (`delta_since(their_vv)`) — a delta, never a whole-document snapshot. This is
    /// the sync reply a replica sends a peer that announced `their_sv`.
    ///
    /// A peer that has seen this replica's journal base is answered from the
    /// journal of local mints (`#replicadiffcost`), which yields the same op set
    /// as `delta_since` in time proportional to the edits since that peer's
    /// frontier. Any other peer gets lazily's full `delta_since`.
    pub fn diff(&self, their_sv: &[u8]) -> Result<Vec<u8>> {
        self.flush_pending_local_edits();
        let their_vv: TextVersionVector =
            serde_json::from_slice(their_sv).context("decode version vector")?;
        let delta = self.delta_since(&their_vv);
        encode_update_ops(&delta).context("encode delta")
    }

    fn delta_since(&self, their_vv: &TextVersionVector) -> Vec<TextOp> {
        let peer = self.text.borrow().clock().peer();
        let journaled = self
            .local_journal
            .borrow()
            .as_ref()
            .and_then(|journal| journal.delta_for(their_vv, peer));
        journaled.unwrap_or_else(|| self.text.borrow().delta_since(their_vv))
    }

    /// Apply a remote update (a `TextOp` delta). **Idempotent** (re-applying a known
    /// delta is a no-op) and order-independent (commutative/associative merge), so
    /// duplicate or out-of-order delivery converges rather than corrupting.
    pub fn apply_update(&self, update: &[u8]) -> Result<()> {
        let ops = decode_update_ops(update).context("decode delta")?;
        if self.is_known_update(&ops, update) {
            return Ok(());
        }
        self.apply_decoded_update(update, &ops);
        Ok(())
    }

    /// [`Self::apply_update`] for an update this replica did not author and
    /// cannot vouch for (`#replicapositiondrift`): an editor applying a
    /// controller delivery.
    ///
    /// Every op that names an id this replica already stores must restate that
    /// element exactly (its character and its origin). The CRDT merge itself
    /// never checks: an incoming op with a known id only merges its tombstone,
    /// and a new op hangs off whatever element its origin id names here. A
    /// delta encoded against a *different* history that reuses the same ids
    /// therefore lands at the wrong place without any error. That happens
    /// whenever a controller rebuilds its canonical from text (a compacted or
    /// re-seeded epoch mints `(canonical, 1..n)` again for different text) while
    /// an editor replica still holds the previous epoch: on 2026-11-05 00:53Z
    /// the old JetBrains replica applied a fresh-epoch strike 674 code points
    /// past its row, deleting the middle of the next row.
    ///
    /// Such an update is refused whole, before anything is applied, with a
    /// [`DivergentHistory`] error the caller can downcast; this replica is
    /// unchanged and must be re-registered from its visible buffer. A legitimate
    /// redelivery restates known elements exactly, so it still applies.
    pub fn apply_update_verified(&self, update: &[u8]) -> Result<()> {
        let ops = decode_update_ops(update).context("decode delta")?;
        if self.is_known_update(&ops, update) {
            return Ok(());
        }
        if let Some(divergence) = self.history_divergence(&ops) {
            return Err(anyhow::Error::new(divergence));
        }
        self.apply_decoded_update(update, &ops);
        Ok(())
    }

    /// Whether `update` restates a known element differently from this
    /// replica's history, without applying it. See
    /// [`Self::apply_update_verified`].
    pub fn update_history_divergence(&self, update: &[u8]) -> Result<Option<DivergentHistory>> {
        let ops = decode_update_ops(update).context("decode delta")?;
        Ok(self.history_divergence(&ops))
    }

    fn is_known_update(&self, ops: &[TextOp], update: &[u8]) -> bool {
        ops.is_empty()
            || self
                .last_applied_update
                .borrow()
                .as_deref()
                .is_some_and(|known| known == update)
    }

    /// Compare every incoming op whose id this replica stores against the
    /// stored element. Small batches use the order index's id lookup; large
    /// ones (or a replica without an index) take one pass over the graph,
    /// which is the same order of work the merge itself costs.
    fn history_divergence(&self, ops: &[TextOp]) -> Option<DivergentHistory> {
        self.flush_pending_local_edits();
        let mut divergence: Option<DivergentHistory> = None;
        let mut record = |op: &TextOp, local_ch: char, local_origin: Option<OpId>| {
            if local_ch == op.ch && local_origin == op.origin {
                return;
            }
            match divergence.as_mut() {
                Some(found) => found.conflicting_ops += 1,
                None => {
                    divergence = Some(DivergentHistory {
                        conflicting_ops: 1,
                        first_peer: op.id.peer(),
                        first_counter: op.id.counter(),
                        local_ch,
                        incoming_ch: op.ch,
                    })
                }
            }
        };
        let indexed = ops.len() <= HISTORY_CHECK_INDEX_LIMIT && {
            self.ensure_visible_order();
            self.visible_order.borrow().is_some()
        };
        if indexed {
            let order = self.visible_order.borrow();
            let order = order.as_ref().expect("checked above");
            for op in ops {
                if let Some(local) = order.stored_elem(&op.id) {
                    record(op, local.ch, local.origin);
                }
            }
        } else {
            let mut incoming: std::collections::HashMap<OpId, Vec<&TextOp>> =
                std::collections::HashMap::with_capacity(ops.len());
            for op in ops {
                incoming.entry(op.id).or_default().push(op);
            }
            let stored = self.text.borrow().delta_since(&TextVersionVector::new());
            for local in &stored {
                if let Some(restated) = incoming.get(&local.id) {
                    for op in restated {
                        record(op, local.ch, local.origin);
                    }
                }
            }
        }
        divergence
    }

    fn apply_decoded_update(&self, update: &[u8], ops: &[TextOp]) {
        self.flush_pending_local_edits();
        let from = self.text_revision.get();
        if self.text.borrow_mut().apply_delta_unprojected(ops) {
            *self.cached_encoded_state.borrow_mut() = None;
            self.bump_text_revision();
            match self.fold_remote_ops(ops) {
                Some(was_visible) => self.retain_folded_projection(from, &was_visible),
                None => {
                    *self.cached_text.borrow_mut() = None;
                    self.cached_text_chars.set(None);
                    self.cached_edit_anchor.set(None);
                    self.journal_text_change(from, None);
                }
            }
        }
        *self.last_applied_update.borrow_mut() = Some(update.to_vec());
    }

    /// Replace the visible projection with the order a remote fold just
    /// updated. The fold is the same placement lazily uses, so this string is
    /// the document the editor should show, without `TextCrdt::ordered_ids`.
    /// With the change journal on, the same walk records the fold's splices
    /// against the projection it replaces (`#incrementalreconcile`).
    fn retain_folded_projection(&self, from: u64, was_visible: &HashMap<OpId, bool>) {
        let journaled = self
            .change_journal
            .borrow()
            .is_some()
            .then(|| self.cached_text.borrow().clone())
            .flatten();
        let (projected, chars, splices) = {
            let order = self.visible_order.borrow();
            let Some(order) = order.as_ref() else {
                *self.cached_text.borrow_mut() = None;
                self.cached_text_chars.set(None);
                self.cached_edit_anchor.set(None);
                drop(order);
                self.journal_text_change(from, None);
                return;
            };
            match &journaled {
                Some(old) => {
                    let (projected, splices) = order.visible_text_with_splices(was_visible, old);
                    (projected, order.len(), splices)
                }
                None => (order.visible_text(), order.len(), None),
            }
        };
        drop(journaled);
        self.count_text_materialization();
        self.cached_text_chars.set(Some(chars));
        self.cached_edit_anchor.set(Some((chars, projected.len())));
        *self.cached_text.borrow_mut() = Some(Arc::new(projected));
        self.journal_text_change(from, splices);
    }

    /// Fold a remote batch lazily just stored into the order, the version
    /// vector and the journal (`#replicaremoteflush`), so the next local flush
    /// neither re-projects the graph nor re-walks it for a frontier. Without
    /// an order, or for a batch the order declines, every derived structure is
    /// dropped and re-derived from the graph as before.
    ///
    /// The version vector stays exact: it is the per-peer maximum over the
    /// stored op ids, and the fold reports every element whose stored state it
    /// changed. The one way a stored id disappears is a tombstone replaced by
    /// a smaller concurrent delete; if that id may have been its peer's
    /// maximum, the frontier is re-derived instead.
    fn fold_remote_ops(&self, ops: &[TextOp]) -> Option<HashMap<OpId, bool>> {
        let effect = self
            .visible_order
            .borrow_mut()
            .as_mut()
            .and_then(|order| order.integrate_remote(ops));
        let Some(effect) = effect else {
            self.invalidate_local_indexes();
            return None;
        };
        {
            let mut cached_vv = self.cached_version_vector.borrow_mut();
            let shrinks = cached_vv.as_ref().is_some_and(|vv| {
                effect
                    .replaced_deletes
                    .iter()
                    .any(|id| vv.get(&id.peer()).copied().unwrap_or(0) <= id.counter())
            });
            if shrinks {
                *cached_vv = None;
            }
            *self.cached_state_vector.borrow_mut() = cached_vv.as_mut().map(|vv| {
                for op in &effect.touched {
                    for id in std::iter::once(op.id).chain(op.deleted) {
                        let slot = vv.entry(id.peer()).or_insert(0);
                        *slot = (*slot).max(id.counter());
                    }
                }
                serde_json::to_vec(vv).unwrap_or_default()
            });
        }
        if let Some(journal) = self.local_journal.borrow_mut().as_mut() {
            for op in &effect.touched {
                journal.record_remote(op);
            }
        }
        self.rebase_local_journal_if_oversized();
        Some(effect.was_visible)
    }

    /// Project a remote update against an isolated fork without mutating this
    /// replica.
    ///
    /// Integrity gates use this to inspect the candidate text before accepting
    /// an untrusted durable delta. Cloning the in-memory operation graph avoids
    /// encoding and decoding the entire retained state merely to obtain an
    /// atomic preview.
    ///
    /// The preview folds the batch into the replica's
    /// visible order and undoes the fold, so a small delta costs the fold plus
    /// one walk of the visible text. Cloning the graph and projecting the clone
    /// took most of a second per keystroke on a 640k-character session
    /// document, inside the controller's document lock. The fork remains the
    /// fallback when no trustworthy order exists or the fold declines.
    pub fn preview_update_text(&self, update: &[u8]) -> Result<String> {
        let ops = decode_update_ops(update).context("decode preview delta")?;
        self.flush_pending_local_edits();
        if let Some(text) = self.preview_update_text_from_order(&ops) {
            return Ok(text);
        }
        PREVIEW_GRAPH_FORKS.with(|forks| forks.set(forks.get() + 1));
        let mut preview = self.text.borrow().clone();
        preview.apply_delta_unprojected(&ops);
        Ok(preview.text())
    }

    /// [`Self::preview_update_text`] from the visible order, or `None` when the
    /// order is unavailable, refused, or declines the batch.
    fn preview_update_text_from_order(&self, ops: &[TextOp]) -> Option<String> {
        if ops.is_empty() {
            return Some(self.text());
        }
        self.ensure_visible_order();
        if self.local_fast_path_refused.get() {
            return None;
        }
        self.visible_order
            .borrow_mut()
            .as_mut()?
            .preview_remote_text(ops)
    }

    /// The full encoded state — a durable projection / boundary checkpoint, or the
    /// snapshot a peer needs on first contact. It is `delta_since(∅)`: every op the
    /// replica holds, as a `TextOp` list.
    pub fn encode_state(&self) -> Vec<u8> {
        self.flush_pending_local_edits();
        if let Some(cached) = self.cached_encoded_state.borrow().as_ref() {
            return cached.clone();
        }
        ENCODE_STATE_MISSES.with(|misses| misses.set(misses.get() + 1));
        let snapshot = self.text.borrow().delta_since(&TextVersionVector::new());
        let encoded = encode_update_ops(&snapshot).unwrap_or_default();
        let weight = graph_weight(&snapshot);
        drop(snapshot);
        self.encoded_size_sample.set(Some((weight, encoded.len())));
        if !encoded.is_empty() {
            *self.cached_encoded_state.borrow_mut() = Some(encoded.clone());
        }
        encoded
    }

    /// Whether [`Self::encoded_state_len`] exceeds `limit` bytes
    ///.
    ///
    /// The automatic history-compaction check asks this after every editor
    /// update. Answering it exactly costs a full encode per keystroke (about
    /// 130 ms on a 640k-character session document, inside the controller's
    /// document lock), because any mutation invalidates the cached encode. The
    /// encoded size per graph element is stable for one document, so the size
    /// at the last full encode is scaled by the current graph weight. While the
    /// graph has grown by less than 1/32 since that encode and the estimate
    /// stays under 7/8 of `limit`, the answer is `false` with no encode;
    /// otherwise the size is measured exactly. A history that crosses the
    /// limit is therefore still measured exactly before it is compacted.
    pub fn encoded_state_len_exceeds(&self, limit: usize) -> bool {
        self.flush_pending_local_edits();
        if let Some(cached) = self.cached_encoded_state.borrow().as_ref() {
            return cached.len() > limit;
        }
        if let (Some((sampled_weight, sampled_bytes)), Some(weight)) =
            (self.encoded_size_sample.get(), self.current_graph_weight())
            && sampled_weight > 0
            && weight.saturating_mul(32) <= sampled_weight.saturating_mul(33)
        {
            let estimate =
                (sampled_bytes as u128 * weight as u128 / sampled_weight as u128) as usize;
            if estimate.saturating_mul(8) < limit.saturating_mul(7) {
                return false;
            }
        }
        self.encoded_state_len() > limit
    }

    /// Stored elements plus tombstones, from the visible order without walking
    /// the graph. `None` when no order is held.
    fn current_graph_weight(&self) -> Option<usize> {
        let order = self.visible_order.borrow();
        let order = order.as_ref()?;
        let stored = order.stored_len();
        Some(stored + stored.saturating_sub(order.len()))
    }

    /// Byte length of [`Self::encode_state`], served from the same cache, for
    /// callers that only compare the retained history against a size budget.
    pub fn encoded_state_len(&self) -> usize {
        self.flush_pending_local_edits();
        if let Some(cached) = self.cached_encoded_state.borrow().as_ref() {
            return cached.len();
        }
        self.encode_state().len()
    }
}

/// Stored elements plus tombstones in a full graph op list
///.
fn graph_weight(ops: &[TextOp]) -> usize {
    ops.len() + ops.iter().filter(|op| op.deleted.is_some()).count()
}

/// `#statewordinterleave`: the line-minimal splices that turn `deleted` into
/// `inserted`, as `(offset, delete_len, insert)` codepoint triples relative to
/// the start of `deleted`, highest offset first. `None` when no whole line of
/// `deleted` survives into `inserted`, so the caller's single splice is already
/// minimal.
///
/// An editor that publishes its buffer over a replica it does not trust
/// (JetBrains `ensureEditorText` under `#idebufferauthority`) sends ONE splice
/// from the first differing character to the last. On a session document those
/// two differences can be thousands of characters apart (an `agent:active`
/// status word near the top, a queue glyph far below), so the splice tombstones
/// and re-inserts every component between them. A concurrent controller edit
/// anchored inside that span is then materialized by the CRDT union at the
/// span's far edge: agent-loop `agent-doc-bugs.md` (2026-11-21 08:04Z) got
/// another item's `**Status:** running` word between a restored `🟡` and its
/// owner annotation. Re-authoring only the lines that actually changed keeps
/// the untouched text — and every concurrent edit inside it — in place. The
/// controller's own CP writes already diff this way
/// (`minimal_char_span_edits`, `#exchangetypingrevert`).
pub(crate) fn line_preserving_splices(
    deleted: &str,
    inserted: &str,
) -> Option<Vec<(usize, usize, String)>> {
    use similar::{Algorithm, DiffTag, capture_diff_slices};

    /// Larger spans keep the caller's single splice: Myers is O(N*D).
    const MAX_LINES: usize = 20_000;
    if deleted.is_empty() || inserted.is_empty() || deleted == inserted {
        return None;
    }
    let old_lines = split_lines_inclusive(deleted);
    let new_lines = split_lines_inclusive(inserted);
    if old_lines.len() < 2
        || new_lines.len() < 2
        || old_lines.len().max(new_lines.len()) > MAX_LINES
    {
        return None;
    }
    let ops = capture_diff_slices(Algorithm::Myers, &old_lines, &new_lines);
    if !ops.iter().any(|op| op.tag() == DiffTag::Equal) {
        return None;
    }
    let mut old_line_starts = Vec::with_capacity(old_lines.len() + 1);
    let mut chars = 0usize;
    old_line_starts.push(chars);
    for line in &old_lines {
        chars += line.chars().count();
        old_line_starts.push(chars);
    }
    let mut hunks: Vec<(std::ops::Range<usize>, std::ops::Range<usize>)> = Vec::new();
    for op in ops {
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
    let mut splices = Vec::with_capacity(hunks.len());
    for (old, new) in hunks {
        let removed: Vec<char> = old_lines[old.clone()].concat().chars().collect();
        let added: Vec<char> = new_lines[new].concat().chars().collect();
        let mut lead = 0usize;
        while lead < removed.len() && lead < added.len() && removed[lead] == added[lead] {
            lead += 1;
        }
        let mut tail = 0usize;
        while tail < removed.len() - lead
            && tail < added.len() - lead
            && removed[removed.len() - 1 - tail] == added[added.len() - 1 - tail]
        {
            tail += 1;
        }
        let delete_len = removed.len() - lead - tail;
        let insert: String = added[lead..added.len() - tail].iter().collect();
        if delete_len == 0 && insert.is_empty() {
            continue;
        }
        splices.push((old_line_starts[old.start] + lead, delete_len, insert));
    }
    splices.sort_unstable_by_key(|splice| std::cmp::Reverse(splice.0));
    Some(splices)
}

/// Split on `\n`, keeping each terminator with its line.
fn split_lines_inclusive(text: &str) -> Vec<&str> {
    text.split_inclusive('\n').collect()
}

fn char_to_byte_index(text: &str, char_index: usize) -> usize {
    text.char_indices()
        .nth(char_index)
        .map_or(text.len(), |(byte, _)| byte)
}

fn char_to_byte_index_near(text: &str, char_index: usize, anchor: (usize, usize)) -> usize {
    let (anchor_char, anchor_byte) = anchor;
    if char_index >= anchor_char {
        return text[anchor_byte..]
            .char_indices()
            .nth(char_index - anchor_char)
            .map_or(text.len(), |(byte, _)| anchor_byte + byte);
    }
    text[..anchor_byte]
        .char_indices()
        .rev()
        .nth(anchor_char - char_index - 1)
        .map_or(0, |(byte, _)| byte)
}

/// One incremental sync round between two replicas: each announces its state
/// vector, receives only the updates it is missing, and applies them. After the
/// round both replicas have converged. This models a single FFI-node ↔ supervisor
/// exchange; repeated rounds (or one round per delivered op) keep live replicas in
/// sync without ever shipping a whole-document snapshot after the first contact.
pub fn sync(a: &ReplicaState, b: &ReplicaState) -> Result<()> {
    let a_sv = a.state_vector();
    let b_sv = b.state_vector();
    // Each side computes the delta the OTHER is missing, then applies what it is
    // told. Order between the two applies does not matter (commutative merge).
    let a_to_b = a.diff(&b_sv)?;
    let b_to_a = b.diff(&a_sv)?;
    b.apply_update(&a_to_b)?;
    a.apply_update(&b_to_a)?;
    Ok(())
}

/// Whether `canonical` has already integrated every op the `peer` replica holds —
/// i.e. the canonical replica is synced *through* the peer's current state vector.
///
/// Non-destructive: ask the peer for the ops beyond `canonical` and inspect the
/// decoded delta directly. Rebuilding a throwaway clone of canonical is both
/// unnecessary and expensive: applying the snapshot materializes the complete
/// operation graph twice even though only delta emptiness answers this question.
fn canonical_covers(canonical: &ReplicaState, peer: &ReplicaState) -> Result<bool> {
    // `peer.diff(canonical frontier)` is empty exactly when every id and
    // tombstone counter `peer` stores is at or below `canonical`'s counter for
    // that peer (`TextCrdt::delta_since`), and `peer`'s version vector is the
    // per-peer maximum of those same counters. Comparing the two cached
    // frontiers answers that without walking, encoding and decoding the whole
    // graph on every controller current-text read.
    canonical.covers_state_vector(&peer.state_vector())
}

/// State-vector **commit barrier** (`#crdtauth3`): is `canonical` a **consistent
/// cut** — has it integrated every live editor's ops up to that editor's current
/// state vector?
///
/// This replaces the fragile finalize **patch-ack** ("did a queued patch
/// round-trip?") with a **state-vector ack** ("is the canonical replica synced
/// through SV=N for every live editor?"), the structural root fix for the
/// `no_ack` / `ipc_proof_insufficient` / post-commit-worktree-corruption class:
/// a commit can only snapshot a state that provably holds every editor's last
/// keystrokes, so un-propagated editor ops can never be lost at the commit
/// instant. With no live editors the barrier is trivially satisfied (the headless
/// / git-authoritative path).
pub fn commit_barrier_ready(canonical: &ReplicaState, editors: &[&ReplicaState]) -> Result<bool> {
    for editor in editors {
        if !canonical_covers(canonical, editor)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Drive the commit barrier: **flush every live editor's missing ops into
/// `canonical`** ("flush all live editors to SV=N"), then confirm the barrier is
/// satisfied. After this returns `Ok(true)`, a snapshot of `canonical`
/// ([`ReplicaState::encode_state`]) is a consistent cut safe to write to git.
///
/// This is the quiescence point `finalize` should snapshot at: instead of hoping
/// a patch ACK round-tripped, it provably holds every editor's ops.
pub fn flush_to_commit_barrier(
    canonical: &ReplicaState,
    editors: &[&ReplicaState],
) -> Result<bool> {
    for editor in editors {
        let missing = editor.diff(&canonical.state_vector())?;
        canonical.apply_update(&missing)?;
    }
    commit_barrier_ready(canonical, editors)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn large_session_text(lines: usize) -> String {
        (0..lines)
            .map(|line| format!("- [ ] queue item {line}: keep the controller heap bounded\n"))
            .collect()
    }

    /// Previewing a small editor delta on a large
    /// controller replica never clones or re-projects the graph, leaves the
    /// replica's text, frontier and cached encode untouched, and spells the
    /// text the real apply then produces.
    #[test]
    fn previewing_a_small_delta_on_a_large_replica_does_no_whole_graph_work() {
        let text = large_session_text(12_000);
        let canonical = ReplicaState::new(1);
        canonical.apply_local_edit(0, 0, &text);
        let editor = ReplicaState::from_encoded(2, &canonical.encode_state()).unwrap();
        // Warm the canonical's projection, order, and encode cache once.
        let _ = canonical.text();
        let encoded_before = canonical.encode_state();
        let middle = u32::try_from(text.chars().count() / 2).unwrap();
        for round in 0..8u32 {
            let frontier = editor.state_vector();
            editor.apply_local_edit(middle + round * 3, 1, "xyz");
            let delta = editor.diff(&frontier).unwrap();
            let (forks, projections, encodes) = (
                preview_graph_forks_on_this_thread(),
                text_projection_misses_on_this_thread(),
                encode_state_misses_on_this_thread(),
            );
            let state_vector = canonical.state_vector();
            let current = canonical.text_snapshot();
            let preview = canonical.preview_update_text(&delta).unwrap();
            assert_eq!(
                preview_graph_forks_on_this_thread(),
                forks,
                "round {round}: no graph fork"
            );
            assert_eq!(
                text_projection_misses_on_this_thread(),
                projections,
                "round {round}: no graph projection"
            );
            assert_eq!(
                canonical.state_vector(),
                state_vector,
                "round {round}: frontier"
            );
            assert_eq!(canonical.text_snapshot().as_str(), current.as_str());
            if round == 0 {
                assert_eq!(
                    canonical.encode_state(),
                    encoded_before,
                    "cached encode kept"
                );
            }
            assert_eq!(
                encode_state_misses_on_this_thread(),
                encodes,
                "round {round}: no encode"
            );
            canonical.apply_update(&delta).unwrap();
            assert_eq!(
                preview,
                canonical.text(),
                "round {round}: preview spells the apply"
            );
            assert_eq!(preview, editor.text(), "round {round}: converged");
        }
    }

    /// Repeated full-state reads of an unchanged graph pay
    /// for one encode, and every kind of mutation (remote update, local edit)
    /// invalidates it so the next read reflects the new graph exactly.
    #[test]
    fn encode_state_is_computed_once_per_graph_revision() {
        let text = large_session_text(2_000);
        let canonical = ReplicaState::from_text(1, &text);
        let start = encode_state_misses_on_this_thread();
        let editor = ReplicaState::from_encoded(2, &canonical.encode_state()).unwrap();

        let first = canonical.encode_state();
        for _ in 0..8 {
            assert_eq!(canonical.encode_state(), first);
            assert_eq!(canonical.encoded_state_len(), first.len());
        }
        assert_eq!(encode_state_misses_on_this_thread() - start, 1);

        // A remote update invalidates the cache, and the re-encode carries it.
        let before = editor.state_vector();
        editor.apply_local_edit(0, 0, "remote ");
        let update = editor.diff(&before).unwrap();
        canonical.apply_update(&update).unwrap();
        let after_remote = canonical.encode_state();
        assert_ne!(after_remote, first);
        let decoded = ReplicaState::from_encoded(3, &after_remote).unwrap();
        assert_eq!(decoded.text(), canonical.text());
        assert!(decoded.text().starts_with("remote "));
        assert_eq!(encode_state_misses_on_this_thread() - start, 2);

        // A redelivery of the same update is a no-op and keeps the cache.
        canonical.apply_update(&update).unwrap();
        assert_eq!(canonical.encode_state(), after_remote);
        assert_eq!(encode_state_misses_on_this_thread() - start, 2);

        // A local edit invalidates it too.
        canonical.apply_local_edit(0, 0, "local ");
        let after_local = canonical.encode_state();
        let decoded = ReplicaState::from_encoded(4, &after_local).unwrap();
        assert_eq!(decoded.text(), canonical.text());
        assert!(decoded.text().starts_with("local remote "));
        assert_eq!(encode_state_misses_on_this_thread() - start, 3);
    }

    /// Ceiling: N editor round trips cost at most N full
    /// encodes no matter how many readers ask for the state in between.
    #[test]
    fn encode_state_misses_stay_bounded_by_mutations_under_repeated_reads() {
        let canonical = ReplicaState::from_text(1, &large_session_text(500));
        let editor = ReplicaState::from_encoded(2, &canonical.encode_state()).unwrap();
        let start = encode_state_misses_on_this_thread();
        let rounds = 20;
        for round in 0..rounds {
            let before = editor.state_vector();
            editor.apply_local_edit(0, 0, &format!("{round} "));
            canonical
                .apply_update(&editor.diff(&before).unwrap())
                .unwrap();
            // The readers one controller replica RPC used to run back to back.
            for _ in 0..5 {
                let _ = canonical.encoded_state_len();
                let _ = canonical.encode_state();
            }
        }
        assert_eq!(encode_state_misses_on_this_thread() - start, rounds);
        assert_eq!(
            ReplicaState::from_encoded(3, &canonical.encode_state())
                .unwrap()
                .text(),
            editor.text()
        );
    }

    fn empty_sv() -> Vec<u8> {
        ReplicaState::new(999).state_vector()
    }

    fn op_id(counter: u64, peer: u64) -> OpId {
        rmp_serde::from_slice(&rmp_serde::to_vec(&(counter, peer)).unwrap()).unwrap()
    }

    fn columnar_envelope(columns: &ColumnarOps) -> Vec<u8> {
        let packed = rmp_serde::to_vec(columns).unwrap();
        let compressed = zstd::stream::encode_all(packed.as_slice(), 3).unwrap();
        let mut envelope = COLUMNAR_TEXT_OPS_MAGIC.to_vec();
        envelope.extend_from_slice(BASE64_STANDARD.encode(compressed).as_bytes());
        envelope
    }

    fn columns(id_counter_delta: Vec<i64>, origin_counter_delta: Vec<i64>) -> ColumnarOps {
        let count = id_counter_delta.len();
        let origins = origin_counter_delta.len();
        ColumnarOps {
            chars: "x".repeat(count),
            id_counter_delta,
            id_peer: vec![1; count],
            origin_present: (0..count).map(|i| u8::from(i < origins)).collect(),
            origin_counter_delta,
            origin_peer: vec![1; origins],
            del_idx: Vec::new(),
            del_counter: Vec::new(),
            del_peer: Vec::new(),
        }
    }

    /// `#netadv7` crasher: hostile counter deltas in a columnar envelope
    /// overflowed `i64` arithmetic in the decoder (a panic under overflow
    /// checks). They must be refused as malformed wire input.
    #[test]
    fn columnar_decode_refuses_overflowing_counter_deltas() {
        for hostile in [
            columns(vec![i64::MAX, 1], Vec::new()),
            columns(vec![i64::MIN, -1], Vec::new()),
            columns(vec![1], vec![i64::MIN]),
        ] {
            let envelope = columnar_envelope(&hostile);
            let outcome = std::panic::catch_unwind(|| decode_update_ops(&envelope));
            let decoded = outcome.expect("columnar decode must not panic");
            assert!(decoded.is_err(), "overflowing deltas must be refused");
            let replica = ReplicaState::from_text(1, "seed");
            assert!(replica.apply_update(&envelope).is_err());
            assert_eq!(replica.text(), "seed");
        }
        // Control: the same builder with sane deltas decodes.
        let sane = columnar_envelope(&columns(vec![1, 1], vec![1]));
        assert_eq!(decode_update_ops(&sane).unwrap().len(), 2);
    }

    #[test]
    fn incremental_sync_converges_divergent_edits() {
        let base = ReplicaState::new(1);
        base.apply_local_edit(0, 0, "hello world");
        let snapshot = base.encode_state();

        let a = ReplicaState::from_encoded(1, &snapshot).unwrap();
        let b = ReplicaState::from_encoded(2, &snapshot).unwrap();
        // Concurrent, non-overlapping edits: a prepends, b appends.
        a.apply_local_edit(0, 0, "A: ");
        let b_len = b.text().chars().count() as u32;
        b.apply_local_edit(b_len, 0, " [B]");

        sync(&a, &b).unwrap();
        assert_eq!(a.text(), b.text(), "replicas converge after one sync round");
        assert!(a.text().contains("A: ") && a.text().contains("[B]"));
    }

    #[test]
    fn diff_ships_only_missing_delta_not_whole_snapshot() {
        let base = ReplicaState::new(1);
        base.apply_local_edit(0, 0, "the quick brown fox jumps over the lazy dog");
        let snapshot = base.encode_state();
        let a = ReplicaState::from_encoded(1, &snapshot).unwrap();
        let b = ReplicaState::from_encoded(2, &snapshot).unwrap();

        // b already knows the shared base — a's delta for b carries only NEW ops.
        a.apply_local_edit(0, 0, "X");
        let delta = a.diff(&b.state_vector()).unwrap();
        let full = a.encode_state();
        assert!(
            delta.len() < full.len(),
            "incremental delta ({}) must be smaller than the whole snapshot ({})",
            delta.len(),
            full.len()
        );
        // Applying just that delta converges b.
        b.apply_update(&delta).unwrap();
        assert_eq!(a.text(), b.text());
    }

    #[test]
    fn apply_update_is_idempotent() {
        let base = ReplicaState::new(1);
        base.apply_local_edit(0, 0, "content");
        let a = ReplicaState::from_encoded(1, &base.encode_state()).unwrap();
        let b = ReplicaState::from_encoded(2, &base.encode_state()).unwrap();
        a.apply_local_edit(0, 0, "PREFIX ");
        let delta = a.diff(&b.state_vector()).unwrap();

        b.apply_update(&delta).unwrap();
        let once = b.text();
        assert!(b.cached_text.borrow().is_some());
        // Re-deliver the SAME update — must be a no-op (no duplicated insert).
        b.apply_update(&delta).unwrap();
        assert!(
            b.cached_text.borrow().is_some(),
            "an exact replay must not invalidate and rebuild the visible projection"
        );
        assert_eq!(b.text(), once, "re-applying a known update is idempotent");
    }

    #[test]
    fn state_vector_is_cached_until_a_real_mutation() {
        let replica = ReplicaState::from_text(1, "retained history");
        let initial = replica.state_vector();
        assert_eq!(
            replica.cached_state_vector.borrow().as_deref(),
            Some(initial.as_slice())
        );

        let repeated = replica.state_vector();
        assert_eq!(repeated, initial);
        assert_eq!(
            replica.cached_state_vector.borrow().as_deref(),
            Some(initial.as_slice()),
            "an unchanged revision read must retain the exact serialized frontier"
        );

        replica.apply_local_edit(0, 0, "new ");
        let advanced = replica.state_vector();
        assert_ne!(advanced, initial);
        assert_eq!(
            replica.cached_state_vector.borrow().as_deref(),
            Some(advanced.as_slice())
        );

        let remote = ReplicaState::from_text(2, "remote");
        let update = remote.encode_state();
        replica.apply_update(&update).unwrap();
        let derived = serde_json::to_vec(&replica.text.borrow().version_vector()).unwrap();
        assert_ne!(derived, advanced);
        assert_eq!(
            replica.cached_state_vector.borrow().as_deref(),
            Some(derived.as_slice()),
            "a novel remote update advances the cached frontier to the exact one"
        );
        let merged = replica.state_vector();
        replica.apply_update(&update).unwrap();
        assert_eq!(
            replica.cached_state_vector.borrow().as_deref(),
            Some(merged.as_slice()),
            "an exact replay must preserve the cached frontier"
        );
    }

    #[test]
    fn visible_projection_is_cached_until_a_real_mutation() {
        let replica = ReplicaState::from_text(1, "cached");
        assert_eq!(replica.text(), "cached");
        assert_eq!(replica.text(), "cached");
        assert_eq!(
            replica.cached_text.borrow().as_deref().map(String::as_str),
            Some("cached")
        );

        let remote = ReplicaState::from_text(2, "remote");
        replica.apply_update(&remote.encode_state()).unwrap();
        assert!(
            replica.cached_text.borrow().is_none(),
            "a novel update must invalidate the projection cache"
        );
        let projected = replica.text();
        assert_eq!(
            replica.cached_text.borrow().as_deref().map(String::as_str),
            Some(projected.as_str())
        );
    }

    /// A live editor applies a small remote delivery on every agent write.
    /// Folding that delivery must refresh the cached projection. Dropping the
    /// cache forces `TextCrdt::text`, which orders the whole graph and held
    /// IDEA's replica lock for more than a second on a ~775k session document.
    #[test]
    fn folded_remote_update_refreshes_projection_without_a_graph_walk() {
        let seed = "hello world";
        let replica =
            ReplicaState::from_encoded(2, &ReplicaState::from_text(1, seed).encode_state())
                .unwrap();
        assert_eq!(
            replica.cached_text.borrow().as_deref().map(String::as_str),
            Some(seed),
            "a foldable snapshot must retain the visible projection"
        );

        let mut peer = TextCrdt::new(3);
        peer.apply_delta(&decode_update_ops(&replica.encode_state()).unwrap());
        let frontier = peer.version_vector();
        peer.insert_str(6, "there ");
        replica
            .apply_update(&encode_update_ops(&peer.delta_since(&frontier)).unwrap())
            .unwrap();
        assert_eq!(
            replica.cached_text.borrow().as_deref().map(String::as_str),
            Some("hello there world"),
            "a folded remote edit must refresh the projection instead of clearing it"
        );
        assert_eq!(replica.text(), "hello there world");
        assert!(
            replica.visible_order.borrow().is_some(),
            "the order that spelled the projection must stay available"
        );

        // Larger than the remote-fold budget on this small order. The index
        // declines, the cache drops, and one graph read rebuilds both. The
        // following small delivery must fold again.
        let mut bulk = TextCrdt::new(4);
        bulk.insert_str(0, &"y".repeat(5_000));
        replica
            .apply_update(&encode_update_ops(&bulk.delta_since(&TextVersionVector::new())).unwrap())
            .unwrap();
        assert!(
            replica.cached_text.borrow().is_none(),
            "a batch the order declines must drop the projection so the graph stays authoritative"
        );
        let mut reference = TextCrdt::new(8);
        reference.apply_delta(&decode_update_ops(&replica.encode_state()).unwrap());
        assert_eq!(replica.text(), reference.text());
        assert!(
            replica.visible_order.borrow().is_some(),
            "the graph read must rebuild the order for the next delivery"
        );

        let frontier = reference.version_vector();
        reference.insert_str(0, "Z");
        replica
            .apply_update(&encode_update_ops(&reference.delta_since(&frontier)).unwrap())
            .unwrap();
        assert_eq!(
            replica.cached_text.borrow().as_deref().map(String::as_str),
            Some(reference.text().as_str()),
            "after one rebuild, a small remote edit must refresh the cache again"
        );
        assert_eq!(replica.text(), reference.text());
    }

    #[test]
    fn malformed_origin_cycle_is_rejected_before_replica_mutation() {
        let replica = ReplicaState::from_text(7, "canonical stays responsive");
        let id = op_id(42, 7);
        let malformed = serde_json::to_vec(&vec![TextOp {
            id,
            ch: 'x',
            origin: Some(id),
            deleted: None,
        }])
        .unwrap();

        let error = replica.apply_update(&malformed).unwrap_err();
        assert!(
            format!("{error:#}").contains("invalid text-op origin"),
            "unexpected error: {error:#}"
        );
        assert_eq!(
            replica.text(),
            "canonical stays responsive",
            "validation must run before apply_delta mutates or materializes the malformed graph"
        );
    }

    #[test]
    fn large_snapshot_validation_uses_a_linear_origin_scan() {
        let ops = (1..=100_000)
            .map(|counter| TextOp {
                id: op_id(counter, 7),
                ch: 'x',
                origin: (counter > 1).then(|| op_id(counter - 1, 7)),
                deleted: None,
            })
            .collect::<Vec<_>>();

        validate_text_ops(&ops).unwrap();
    }

    #[test]
    fn held_key_burst_coalesces_before_ordering_the_crdt_graph() {
        let base = "x".repeat(84_000);
        let replica = ReplicaState::from_text(1, &base);
        let insertion_offset = 81_000;

        for index in 0..3_000 {
            replica.apply_local_edit((insertion_offset + index) as u32, 0, "?");
        }

        assert_eq!(replica.pending_local_edits.borrow().len(), 1);
        assert_eq!(
            replica.text(),
            base[..insertion_offset].to_owned() + &"?".repeat(3_000) + &base[insertion_offset..]
        );
        let _ = replica.state_vector();
        assert!(replica.pending_local_edits.borrow().is_empty());
    }

    #[test]
    fn deferred_local_edits_preserve_unicode_splices_and_sync() {
        let a = ReplicaState::from_text(1, "a😀bc");
        a.apply_local_edit(1, 1, "😁");
        a.apply_local_edit(4, 0, "!");
        assert_eq!(a.text(), "a😁bc!");

        let b = ReplicaState::new(2);
        sync(&a, &b).unwrap();
        assert_eq!(b.text(), "a😁bc!");
    }

    #[test]
    fn out_of_order_updates_self_heal_via_causal_buffering() {
        let a = ReplicaState::new(1);
        a.apply_local_edit(0, 0, "first");
        // u1 = everything a has so far (delta against an empty peer).
        let u1 = a.diff(&empty_sv()).unwrap();
        let sv_after_u1 = a.state_vector();
        // a's second op, captured as a delta that causally DEPENDS on u1.
        let a_len = a.text().chars().count() as u32;
        a.apply_local_edit(a_len, 0, " second");
        let u2 = a.diff(&sv_after_u1).unwrap();

        // Deliver OUT OF ORDER: u2 (which depends on u1) before u1.
        let b = ReplicaState::new(2);
        b.apply_update(&u2).unwrap(); // dependency gap is safe until the missing op arrives
        assert_ne!(
            b.text(),
            a.text(),
            "u2 alone cannot apply — its deps are missing"
        );
        b.apply_update(&u1).unwrap(); // fills the gap → buffered u2 integrates
        assert_eq!(
            b.text(),
            a.text(),
            "out-of-order delivery self-heals once causal deps arrive"
        );
    }

    #[test]
    fn bidirectional_sync_converges_and_keeps_both_contributions() {
        let a = ReplicaState::new(1);
        a.apply_local_edit(0, 0, "alpha");
        let b = ReplicaState::new(2);
        b.apply_local_edit(0, 0, "beta");
        sync(&a, &b).unwrap();
        assert_eq!(a.text(), b.text());
        assert!(a.text().contains("alpha") && a.text().contains("beta"));
    }

    #[test]
    fn repeated_sync_is_stable_no_op_after_convergence() {
        let a = ReplicaState::new(1);
        a.apply_local_edit(0, 0, "stable");
        let b = ReplicaState::new(2);
        sync(&a, &b).unwrap();
        let converged = a.text();
        // A second round with no new ops must not change anything.
        sync(&a, &b).unwrap();
        assert_eq!(a.text(), converged);
        assert_eq!(b.text(), converged);
    }

    #[test]
    fn opid_serde_shape_is_a_counter_peer_pair() {
        // `#bootstrapsize`: the columnar decoder rebuilds OpIds by deserializing
        // (counter, peer) tuples, because OpId has no public constructor. If a
        // lazily upgrade changes OpId's serde representation this test fails
        // loudly, instead of the codec silently producing corrupt ops.
        let replica = ReplicaState::new(42);
        replica.apply_local_edit(0, 0, "x");
        let ops = decode_update_ops(&replica.encode_state()).unwrap();
        let id = ops[0].id;
        let via_tuple: OpId =
            rmp_serde::from_slice(&rmp_serde::to_vec(&(id.counter(), id.peer())).unwrap()).unwrap();
        assert_eq!(
            via_tuple, id,
            "OpId must serialize as a (counter, peer) pair"
        );
    }

    #[test]
    fn columnar_envelope_roundtrips_inserts_and_tombstones() {
        let replica = ReplicaState::new(7);
        replica.apply_local_edit(0, 0, "hello columnar world");
        // Delete an interior run so tombstones exercise the sparse columns.
        replica.apply_local_edit(5, 10, "");
        replica.apply_local_edit(0, 0, "prefix ");
        let encoded = replica.encode_state();
        assert!(
            encoded.starts_with(COLUMNAR_TEXT_OPS_MAGIC),
            "encode_update_ops must prefer the columnar envelope"
        );
        let restored = ReplicaState::from_encoded(7, &encoded).unwrap();
        assert_eq!(restored.text(), replica.text());
    }

    #[test]
    fn columnar_and_compact_envelopes_decode_to_identical_ops() {
        let replica = ReplicaState::new(3);
        replica.apply_local_edit(0, 0, "alpha beta gamma");
        replica.apply_local_edit(6, 11, "");
        let ops = decode_update_ops(&replica.encode_state()).unwrap();

        // The legacy ADCR1 envelope must still decode to exactly the same ops.
        let packed = rmp_serde::to_vec(&ops).unwrap();
        let compressed = zstd::stream::encode_all(packed.as_slice(), 3).unwrap();
        let mut legacy = COMPACT_TEXT_OPS_MAGIC.to_vec();
        legacy.extend_from_slice(BASE64_STANDARD.encode(compressed).as_bytes());
        let from_legacy = decode_update_ops(&legacy).unwrap();

        assert!(
            ops_equivalent(&from_legacy, &ops),
            "ADCR1 and ADCR2 envelopes must carry identical ops"
        );
    }

    #[test]
    fn columnar_envelope_is_smaller_than_the_compact_envelope() {
        // Realistic shape: one peer, mostly sequential counters, origin almost
        // always the preceding character — the redundancy the columns expose.
        let replica = ReplicaState::new(1);
        replica.apply_local_edit(0, 0, &"lorem ipsum dolor sit amet ".repeat(400));
        let columnar = replica.encode_state();
        let ops = decode_update_ops(&columnar).unwrap();
        let packed = rmp_serde::to_vec(&ops).unwrap();
        let compressed = zstd::stream::encode_all(packed.as_slice(), 3).unwrap();
        let legacy_len = COMPACT_TEXT_OPS_MAGIC.len() + BASE64_STANDARD.encode(compressed).len();
        assert!(
            columnar.len() < legacy_len,
            "columnar envelope ({}) must be smaller than ADCR1 ({legacy_len})",
            columnar.len()
        );
    }

    #[test]
    fn encode_state_roundtrips_text() {
        let a = ReplicaState::new(7);
        a.apply_local_edit(0, 0, "roundtrip me");
        let restored = ReplicaState::from_encoded(7, &a.encode_state()).unwrap();
        assert_eq!(restored.text(), "roundtrip me");
    }

    #[test]
    fn legacy_json_update_remains_decodable() {
        let source = ReplicaState::from_text(7, "legacy pending response\n");
        let ops = source.text.borrow().delta_since(&TextVersionVector::new());
        let legacy = serde_json::to_vec(&ops).unwrap();
        let restored = ReplicaState::from_encoded(8, &legacy).unwrap();
        assert_eq!(restored.text(), source.text());
    }

    #[test]
    fn compact_update_has_versioned_header_and_roundtrips() {
        let source = ReplicaState::from_text(7, "compact response\n");
        let encoded = source.encode_state();
        // `#bootstrapsize`: the encoder now emits the columnar ADCR2 envelope.
        // The contract this test guards is unchanged — a versioned header plus a
        // faithful round-trip — only the preferred version moved.
        assert!(encoded.starts_with(COLUMNAR_TEXT_OPS_MAGIC));
        let restored = ReplicaState::from_encoded(8, &encoded).unwrap();
        assert_eq!(restored.text(), source.text());
    }

    #[test]
    fn compact_state_bounds_large_document_and_tombstone_churn() {
        let initial = (0..1_500)
            .map(|index| format!("queue item {index:04}: durable closeout content\n"))
            .collect::<String>();
        assert!(initial.len() > 60_000);
        let source = ReplicaState::from_text(7, &initial);
        let replacement = initial.replace("queue item", "response  ");
        source.apply_local_edit(0, u32::MAX, &replacement);

        let ops = source.text.borrow().delta_since(&TextVersionVector::new());
        let legacy = serde_json::to_vec(&ops).unwrap();
        let compact = source.encode_state();
        assert!(compact.len() < 2_000_000, "compact bytes={}", compact.len());
        assert!(
            compact.len() * 4 < legacy.len(),
            "compact={} legacy={}",
            compact.len(),
            legacy.len()
        );
        let restored = ReplicaState::from_encoded(8, &compact).unwrap();
        assert_eq!(restored.text(), replacement);
    }

    #[test]
    fn apply_local_edit_uses_codepoint_offsets_on_multibyte_text() {
        // Editor plugins send CODEPOINT (char) offsets/lengths, NOT byte offsets.
        // `あ` is 3 UTF-8 bytes; `✓` is 3 bytes. A byte-offset interpretation would
        // slice `text[..1]` (mid-`あ`) and panic. Codepoint offsets must index the
        // char-indexed TextCrdt directly. Regression for the IDEA SIGABRT crash
        // where a multibyte README panicked inside the FFI `apply_local`.
        let a = ReplicaState::new(1);
        a.apply_local_edit(0, 0, "あb✓c"); // 4 codepoints, 9 bytes
        assert_eq!(a.text(), "あb✓c");

        // Insert at codepoint offset 1 (between あ and b): byte 1 is mid-`あ`.
        a.apply_local_edit(1, 0, "X");
        assert_eq!(a.text(), "あXb✓c");

        // Delete one codepoint at offset 2 (the b). delete_len is in codepoints.
        a.apply_local_edit(2, 1, "");
        assert_eq!(a.text(), "あX✓c");

        // Replace the whole buffer via the offset-0 + full-delete fast path:
        // delete_len is a codepoint count and must compare against the codepoint
        // count (4), not the byte length (8), else the fast path is skipped.
        a.apply_local_edit(0, 4, "全文入れ替え");
        assert_eq!(a.text(), "全文入れ替え");
    }

    #[test]
    fn from_text_and_full_replace_preserve_delta_convergence() {
        let canonical = ReplicaState::from_text(1, &"seeded line\n".repeat(512));
        let member = ReplicaState::from_encoded(2, &canonical.encode_state()).unwrap();

        canonical.apply_local_edit(0, u32::MAX, "replacement\nbody\n");
        let update = canonical.diff(&member.state_vector()).unwrap();
        member.apply_update(&update).unwrap();

        assert_eq!(canonical.text(), "replacement\nbody\n");
        assert_eq!(member.text(), canonical.text());
    }

    #[test]
    fn commit_barrier_blocks_until_editor_ops_are_flushed() {
        let canonical = ReplicaState::new(1);
        canonical.apply_local_edit(0, 0, "base");
        // An editor branches from canonical and types locally (un-propagated).
        let editor = ReplicaState::from_encoded(2, &canonical.encode_state()).unwrap();
        let len = editor.text().chars().count() as u32;
        editor.apply_local_edit(len, 0, " typed");

        // The barrier is NOT ready: a commit now would lose the editor's keystrokes.
        assert!(
            !commit_barrier_ready(&canonical, &[&editor]).unwrap(),
            "barrier must block while an editor has un-propagated ops"
        );

        // Flush → ready; canonical is now a consistent cut holding the editor's ops.
        assert!(flush_to_commit_barrier(&canonical, &[&editor]).unwrap());
        assert!(commit_barrier_ready(&canonical, &[&editor]).unwrap());
        assert!(canonical.text().contains("typed"));

        // The snapshot at the barrier round-trips to the same text (consistent cut).
        let restored = ReplicaState::from_encoded(9, &canonical.encode_state()).unwrap();
        assert_eq!(restored.text(), canonical.text());
    }

    #[test]
    fn commit_barrier_is_trivially_ready_with_no_live_editors() {
        // Headless / git-authoritative: no editor replicas → nothing to lose.
        let canonical = ReplicaState::new(1);
        canonical.apply_local_edit(0, 0, "headless");
        assert!(commit_barrier_ready(&canonical, &[]).unwrap());
    }

    #[test]
    fn commit_barrier_reopens_on_a_new_unsynced_op() {
        let canonical = ReplicaState::new(1);
        let e1 = ReplicaState::new(2);
        let e2 = ReplicaState::new(3);
        e1.apply_local_edit(0, 0, "one");
        e2.apply_local_edit(0, 0, "two");
        assert!(flush_to_commit_barrier(&canonical, &[&e1, &e2]).unwrap());
        assert!(canonical.text().contains("one") && canonical.text().contains("two"));

        // A fresh un-synced keystroke on e1 re-opens the barrier.
        e1.apply_local_edit(0, 0, "Z");
        assert!(
            !commit_barrier_ready(&canonical, &[&e1, &e2]).unwrap(),
            "a new editor op after the cut must re-open the barrier"
        );
    }

    /// The 2026-11-05 shape (`#replicapositiondrift`): an editor replica holds
    /// epoch A; the controller rebuilds its canonical from the current text
    /// under the same canonical client id (epoch B mints `(canonical, 1..n)`
    /// again) and strikes a row. Returns `(retired editor, B's strike delta,
    /// B's text after the strike, the text both epochs spelled before it,
    /// the struck row, its offset, the growth above the rows)`.
    fn retired_epoch_strike() -> (ReplicaState, Vec<u8>, String, String, String, usize, usize) {
        const CANONICAL: u64 = 1;
        let rows: String = (0..40)
            .map(|index| format!("- do [#row{index:02}] keep this row intact\n"))
            .collect();
        let epoch_a = ReplicaState::new(CANONICAL);
        epoch_a.apply_local_edit(0, 0, &rows);
        let editor = ReplicaState::from_encoded(7, &epoch_a.encode_state()).unwrap();
        // Operator text grows the document above the rows: 674 code points.
        let growth = format!("{}\n", "x".repeat(673));
        editor.apply_local_edit(0, 0, &growth);
        let current = editor.text();

        let epoch_b = ReplicaState::new(CANONICAL);
        epoch_b.apply_local_edit(0, 0, &current);
        assert_eq!(epoch_b.text(), current, "both epochs spell the same text");
        let row = "- do [#row10] keep this row intact\n";
        let struck = "- ~~do [#row10]~~ keep this row intact\n";
        let at = current.find(row).unwrap();
        let frontier = epoch_b.state_vector();
        epoch_b.apply_local_edit(at as u32, row.chars().count() as u32, struck);
        let delta = epoch_b.diff(&frontier).unwrap();
        (
            editor,
            delta,
            epoch_b.text(),
            current,
            struck.to_string(),
            at,
            growth.chars().count(),
        )
    }

    #[test]
    fn an_unverified_apply_lands_a_fresh_epoch_strike_one_growth_past_its_row() {
        let (editor, delta, expected, current, struck, at, growth) = retired_epoch_strike();
        editor.apply_update(&delta).unwrap();
        let landed = editor.text();
        assert_ne!(
            landed, expected,
            "the merge accepted a delta from another history"
        );
        assert_eq!(
            landed.find(&struck),
            Some(at + growth),
            "the strike lands exactly the growth since the retired epoch past its row"
        );
        assert!(
            landed.contains("- do [#row10] keep this row intact\n"),
            "the row the controller struck is still unstruck"
        );
        assert_eq!(
            landed.chars().count(),
            current.chars().count() + 4,
            "the strike replaced the same span length, just somewhere else"
        );
    }

    #[test]
    fn verified_apply_refuses_a_fresh_epoch_delta_that_reuses_retired_history_ids() {
        let (editor, delta, _expected, current, _struck, _at, _growth) = retired_epoch_strike();
        let error = editor
            .apply_update_verified(&delta)
            .expect_err("a delta from a rebuilt history must be refused at the replica");
        let divergence = error
            .downcast_ref::<DivergentHistory>()
            .expect("the refusal is typed so editors can re-register");
        assert!(divergence.conflicting_ops > 0);
        assert_eq!(
            divergence.first_peer, 1,
            "the reused ids are the canonical's"
        );
        assert_ne!(divergence.local_ch, divergence.incoming_ch);
        assert_eq!(editor.text(), current, "nothing was applied");
        assert_eq!(
            editor.update_history_divergence(&delta).unwrap().as_ref(),
            Some(divergence),
            "the probe reports the same divergence without applying"
        );
    }

    #[test]
    fn verified_apply_refuses_a_full_fresh_epoch_snapshot_through_the_graph_scan() {
        let (editor, _delta, _expected, current, _struck, _at, _growth) = retired_epoch_strike();
        let epoch_b = ReplicaState::new(1);
        epoch_b.apply_local_edit(0, 0, &current);
        let snapshot = epoch_b.encode_state();
        assert!(
            decode_update_ops(&snapshot).unwrap().len() > HISTORY_CHECK_INDEX_LIMIT,
            "the snapshot takes the large-batch path"
        );
        let error = editor.apply_update_verified(&snapshot).unwrap_err();
        assert!(error.is::<DivergentHistory>());
        assert_eq!(editor.text(), current);
    }

    #[test]
    fn verified_apply_accepts_same_history_deltas_redeliveries_and_full_restatements() {
        let canonical = ReplicaState::new(1);
        canonical.apply_local_edit(0, 0, "- do [#a]\n- do [#b]\n");
        let editor = ReplicaState::from_encoded(7, &canonical.encode_state()).unwrap();
        editor.apply_local_edit(0, 0, "operator note\n");
        let typed = editor.diff(&canonical.state_vector()).unwrap();
        canonical.apply_update_verified(&typed).unwrap();

        let frontier = canonical.state_vector();
        canonical.apply_local_edit(14, 9, "- ~~do [#a]~~");
        let strike = canonical.diff(&frontier).unwrap();
        editor.apply_update_verified(&strike).unwrap();
        assert_eq!(editor.text(), canonical.text());
        // A redelivery of the same frame, and a full restatement of every op
        // the editor already stores, are idempotent and still verify.
        editor.apply_update_verified(&strike).unwrap();
        editor
            .apply_update_verified(&canonical.encode_state())
            .unwrap();
        assert_eq!(editor.text(), "operator note\n- ~~do [#a]~~\n- do [#b]\n");
        assert_eq!(editor.update_history_divergence(&strike).unwrap(), None);
    }

    /// `#statewordinterleave`: the splices keep every unchanged whole line and
    /// re-author only the characters that differ, highest offset first.
    #[test]
    fn line_preserving_splices_reauthor_only_the_changed_characters() {
        let deleted = "running\n  - `b` — two\n    - **Status:** claimed\n  - 🚧";
        let inserted = "claimed\n  - `b` — two\n    - **Status:** claimed\n  - 🟡";
        let splices = line_preserving_splices(deleted, inserted).expect("lines survive");
        let glyph = deleted.chars().count() - 1;
        assert_eq!(
            splices,
            vec![(glyph, 1, "🟡".to_string()), (0, 7, "claimed".to_string()),]
        );
        let mut rebuilt: Vec<char> = deleted.chars().collect();
        for (offset, delete_len, insert) in &splices {
            rebuilt.splice(*offset..offset + delete_len, insert.chars());
        }
        assert_eq!(rebuilt.into_iter().collect::<String>(), inserted);

        // Nothing to keep: the caller's single splice is already minimal.
        assert_eq!(line_preserving_splices("a\nb\n", "c\nd\n"), None);
        assert_eq!(line_preserving_splices("one line", "other line"), None);
        assert_eq!(line_preserving_splices("same\n", "same\n"), None);
    }

    /// `#statewordinterleave`: a coarse local splice (an editor publishing its
    /// whole buffer from the first to the last difference) no longer tombstones
    /// the unchanged lines between them, so a concurrent remote edit inside one
    /// of those lines stays where its author wrote it instead of being
    /// materialized at the splice's far edge.
    #[test]
    fn a_coarse_local_splice_keeps_a_concurrent_edit_in_an_unchanged_line() {
        let base = "- a: running\n- b: claimed\n- 🚧 [#x#1] row\n";
        let controller = ReplicaState::from_text(1, base);
        let editor = ReplicaState::from_encoded(2, &controller.encode_state()).unwrap();
        let editor_frontier = editor.state_vector();

        // The controller starts `b` concurrently.
        let b_start = base.find("claimed").unwrap();
        controller.apply_local_edit(b_start as u32, "claimed".len() as u32, "running");

        // The editor publishes its buffer (`a` claimed, row back to 🟡) as ONE
        // splice spanning `b`'s unchanged line.
        let buffer = "- a: claimed\n- b: claimed\n- 🟡 [#x#1] row\n";
        let first = "- a: ".chars().count();
        let last = base.find("🚧").unwrap();
        let span = base[first..last].chars().count() + 1;
        let insert: String = buffer.chars().skip(first).take(span).collect();
        editor.apply_local_edit(first as u32, span as u32, &insert);
        assert_eq!(editor.text(), buffer);

        controller
            .apply_update(&editor.diff(&editor_frontier).unwrap())
            .unwrap();
        assert_eq!(
            controller.text(),
            "- a: claimed\n- b: running\n- 🟡 [#x#1] row\n",
            "the concurrent word stays in b's line, never between 🟡 and the owner tag"
        );
        sync(&controller, &editor).unwrap();
        assert_eq!(editor.text(), controller.text());
    }

    /// Every reader of one revision shares one buffer
    /// and one hash; the replica materializes nothing for a repeated read.
    #[test]
    fn text_snapshot_shares_one_materialization_per_revision() {
        let text = large_session_text(6_000);
        let seed = ReplicaState::from_text(1, &text);
        let canonical = ReplicaState::from_encoded(2, &seed.encode_state()).unwrap();
        let first = canonical.text_snapshot();
        let built = canonical.text_materializations();
        assert_eq!(built, 1, "an encoded bootstrap projects its graph once");
        for _ in 0..32 {
            let again = canonical.text_snapshot();
            assert_eq!(again.revision(), first.revision());
            assert!(again.shares_materialization_with(&first));
            assert_eq!(again.content_hash(), agent_doc_hash::content_hash(&text));
        }
        assert_eq!(canonical.text_materializations(), built);
        assert_eq!(&*first, text.as_str());
        assert!(
            Arc::ptr_eq(&first.content_hash, &canonical.text_snapshot().content_hash),
            "one revision must share one hash slot"
        );
    }

    /// A snapshot is immutable: an edit made while it is held copies the
    /// buffer, so the reader keeps the revision it asked for and the next read
    /// sees the edit under a new revision.
    #[test]
    fn text_snapshot_never_observes_a_later_edit() {
        let replica = ReplicaState::from_text(1, "alpha\nbeta\n");
        let before = replica.text_snapshot();
        replica.apply_local_edit(0, 0, "zero\n");
        assert_eq!(&*before, "alpha\nbeta\n");
        let after = replica.text_snapshot();
        assert_ne!(after.revision(), before.revision());
        assert_eq!(&*after, "zero\nalpha\nbeta\n");
        assert!(!after.shares_materialization_with(&before));
        assert_ne!(after.content_hash(), before.content_hash());

        // Without an outstanding snapshot the edit stays in place: no copy.
        drop(before);
        drop(after);
        let built = replica.text_materializations();
        replica.apply_local_edit(0, 5, "");
        assert_eq!(replica.text_materializations(), built);
        assert_eq!(&*replica.text_snapshot(), "alpha\nbeta\n");
    }

    /// The caution in the step-4 direction. A tombstone
    /// delivered behind a later op from the same peer changes the visible text
    /// without moving the state vector's per-peer maximum, so the vector cannot
    /// key a text cache. The text revision still advances, and a read after it
    /// sees the deletion.
    #[test]
    fn delete_only_change_invalidates_snapshot_even_when_state_vector_holds_still() {
        let base = ReplicaState::from_text(1, "abc\n");
        let canonical = ReplicaState::from_encoded(1, &base.encode_state()).unwrap();
        let editor = ReplicaState::from_encoded(2, &base.encode_state()).unwrap();

        let base_sv = editor.state_vector();
        editor.apply_local_edit(1, 1, "");
        let delete_only = editor.diff(&base_sv).unwrap();
        let after_delete_sv = editor.state_vector();
        editor.apply_local_edit(3, 0, "XYZ");
        let later_inserts = editor.diff(&after_delete_sv).unwrap();

        canonical.apply_update(&later_inserts).unwrap();
        let cached = canonical.text_snapshot();
        assert_eq!(&*cached, "abc\nXYZ");
        let sv_before_delete = canonical.state_vector();

        canonical.apply_update(&delete_only).unwrap();
        assert_eq!(
            canonical.state_vector(),
            sv_before_delete,
            "precondition: the late tombstone leaves the state vector unchanged"
        );
        let fresh = canonical.text_snapshot();
        assert_ne!(
            fresh.revision(),
            cached.revision(),
            "a delete-only change must move the text revision"
        );
        assert_eq!(&*fresh, "ac\nXYZ");
        assert_eq!(
            fresh.content_hash(),
            agent_doc_hash::content_hash("ac\nXYZ")
        );
        assert_eq!(
            &*cached, "abc\nXYZ",
            "the earlier reader keeps its own revision"
        );

        // A plain in-order delete moves it as well.
        let in_order = canonical.text_revision();
        let sv = editor.state_vector();
        editor.apply_local_edit(0, 1, "");
        canonical.apply_update(&editor.diff(&sv).unwrap()).unwrap();
        assert_ne!(canonical.text_revision(), in_order);
        assert_eq!(&*canonical.text_snapshot(), "c\nXYZ");
    }

    /// Redelivering a known update changes nothing, so it must keep the
    /// revision (and with it every reader's cache).
    #[test]
    fn text_revision_holds_across_replays_and_reads() {
        let canonical = ReplicaState::from_text(1, "steady\n");
        let editor = ReplicaState::from_encoded(2, &canonical.encode_state()).unwrap();
        let sv = editor.state_vector();
        editor.apply_local_edit(0, 0, "x");
        let update = editor.diff(&sv).unwrap();
        canonical.apply_update(&update).unwrap();
        let revision = canonical.text_revision();
        canonical.apply_update(&update).unwrap();
        let _ = canonical.text();
        let _ = canonical.state_vector();
        let _ = canonical.encode_state();
        assert_eq!(canonical.text_revision(), revision);
    }

    /// Revisions are process-unique: two replicas never share one, so a
    /// canonical replaced wholesale cannot collide with its predecessor's key.
    #[test]
    fn text_revisions_are_unique_across_replicas() {
        let a = ReplicaState::from_text(1, "same\n");
        let b = ReplicaState::from_text(1, "same\n");
        assert_ne!(a.text_revision(), b.text_revision());
    }

    fn apply_splices(text: &str, splices: &[TextSplice]) -> String {
        let mut text = text.to_string();
        for splice in splices {
            text.replace_range(
                splice.start..splice.start + splice.removed_len,
                &splice.inserted,
            );
        }
        text
    }

    struct XorShift(u64);

    impl XorShift {
        fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % n.max(1) as u64) as usize
        }
    }

    /// `#incrementalreconcile`: the canonical's change journal spells every
    /// change between two observed revisions, whether the canonical edited
    /// locally or folded editor batches (concurrent, multibyte, interleaved).
    #[test]
    fn text_changes_since_spell_every_local_and_folded_change() {
        const INSERTS: &[&str] = &["a", "é", "\n", "xyz", "🙂", "- row\n"];
        for seed in 1..=24u64 {
            let mut rng = XorShift(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
            let canonical = ReplicaState::from_text(1, "héllo wörld\nline two\n");
            let state = canonical.encode_state();
            let editors = [
                ReplicaState::from_encoded(2, &state).unwrap(),
                ReplicaState::from_encoded(3, &state).unwrap(),
            ];
            let mut seen_revision = canonical.text_revision();
            let mut seen_text = canonical.text();
            assert_eq!(
                canonical.text_changes_since(seen_revision),
                Some(Vec::new())
            );
            let (mut answered, mut unanswered) = (0, 0);
            let edit = |replica: &ReplicaState, rng: &mut XorShift| {
                let chars = replica.text().chars().count();
                let offset = rng.below(chars + 1) as u32;
                let delete = if rng.below(3) == 0 {
                    rng.below(4) as u32
                } else {
                    0
                };
                let insert = if rng.below(4) == 0 {
                    ""
                } else {
                    INSERTS[rng.below(INSERTS.len())]
                };
                replica.apply_local_edit(offset, delete, insert);
            };
            for _ in 0..240 {
                let k = rng.below(2);
                match rng.below(6) {
                    0 | 1 => edit(&editors[k], &mut rng),
                    2 | 3 => {
                        let delta = editors[k].diff(&canonical.state_vector()).unwrap();
                        canonical.apply_update(&delta).unwrap();
                    }
                    4 => edit(&canonical, &mut rng),
                    _ => {
                        let delta = canonical.diff(&editors[k].state_vector()).unwrap();
                        editors[k].apply_update(&delta).unwrap();
                    }
                }
                if rng.below(3) == 0 {
                    let now = canonical.text();
                    match canonical.text_changes_since(seen_revision) {
                        Some(splices) => {
                            assert_eq!(apply_splices(&seen_text, &splices), now, "seed={seed}");
                            answered += 1;
                        }
                        None => unanswered += 1,
                    }
                    seen_revision = canonical.text_revision();
                    seen_text = now;
                }
            }
            let mut reference = TextCrdt::new(9);
            reference.apply_delta(&decode_update_ops(&canonical.encode_state()).unwrap());
            assert_eq!(canonical.text(), reference.text(), "seed={seed}");
            assert!(answered > 0, "seed={seed}");
            // Only the first fold into a replica seeded from text (no order
            // yet) re-projects from the graph.
            assert!(
                unanswered <= 1,
                "seed={seed}: {unanswered} unanswered of {}",
                answered + unanswered
            );
        }
    }

    /// A batch delivered ahead of the one it builds on waits unplaced; the
    /// batch that places both journals both as one change.
    #[test]
    fn an_out_of_order_batch_journals_when_it_is_placed() {
        let canonical = ReplicaState::from_text(1, "abc\n");
        canonical.apply_local_edit(0, 0, "");
        let editor = ReplicaState::from_encoded(2, &canonical.encode_state()).unwrap();
        let base = editor.state_vector();
        editor.apply_local_edit(1, 0, "XY");
        let first = editor.diff(&base).unwrap();
        let middle = editor.state_vector();
        editor.apply_local_edit(3, 1, "é");
        let second = editor.diff(&middle).unwrap();

        canonical.apply_local_edit(4, 0, "tail\n");
        let revision = canonical.text_revision();
        let text = canonical.text();
        assert_eq!(canonical.text_changes_since(revision), Some(Vec::new()));
        canonical.apply_update(&second).unwrap();
        canonical.apply_update(&first).unwrap();
        let now = canonical.text();
        assert_eq!(now, "aXYéc\ntail\n");
        let splices = canonical
            .text_changes_since(revision)
            .expect("both batches folded");
        assert_eq!(apply_splices(&text, &splices), now);
    }

    /// A batch the order declines re-projects from the graph: the journal
    /// cannot say what changed, so it restarts there.
    #[test]
    fn a_reprojected_batch_restarts_the_journal() {
        let canonical = ReplicaState::from_text(1, "hello\n");
        canonical.apply_local_edit(0, 0, "> ");
        let revision = canonical.text_revision();
        assert_eq!(canonical.text_changes_since(revision), Some(Vec::new()));
        let mut bulk = TextCrdt::new(4);
        bulk.insert_str(0, &"y".repeat(5_000));
        canonical
            .apply_update(&encode_update_ops(&bulk.delta_since(&TextVersionVector::new())).unwrap())
            .unwrap();
        assert_eq!(canonical.text_changes_since(revision), None);
        let restarted = canonical.text_revision();
        let text = canonical.text();
        canonical.apply_local_edit(0, 1, "Z");
        let splices = canonical.text_changes_since(restarted).unwrap();
        assert_eq!(apply_splices(&text, &splices), canonical.text());
    }
}
