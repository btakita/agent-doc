//! # Module: crdt
//!
//! ## Spec
//! - `CrdtDoc::from_text(content)`: construct a new Yrs document pre-populated with text.
//! - `CrdtDoc::to_text()`: extract current UTF-8 text from the document.
//! - `CrdtDoc::apply_edit(offset, delete_len, insert)`: apply a local delta edit (delete then
//!   insert at byte offset) within a single transaction.
//! - `CrdtDoc::encode_state()`: serialize full document state as a v1 update byte vector for
//!   persistence or cross-doc merge.
//! - `CrdtDoc::decode_state(bytes)`: deserialize a previously encoded state into a new doc.
//! - `merge(base_state, ours_text, theirs_text)`: three-way CRDT merge.
//!   1. Decodes base state (or starts from empty if `None`).
//!   2. Detects stale base: if base shares <50% common prefix with both sides, replaces base
//!      with `ours_text` to prevent duplicate insertions.
//!   3. Advances base to the line-snapped common prefix of ours and theirs when that prefix
//!      extends beyond the current base — prevents duplication of shared new content.
//!   4. Computes `similar`-based line diffs from base → ours and base → theirs.
//!   5. Replays diffs onto two independent Yrs docs (agent=client_id 1, user=client_id 2).
//!   6. Merges by applying theirs' incremental update into the agent doc.
//!   7. Runs `dedup_adjacent_blocks` to remove identical adjacent paragraph-level blocks.
//!   8. Returns the merged string (always conflict-free).
//! - `dedup_adjacent_blocks(text)`: removes duplicate adjacent blocks (separated by `\n\n`)
//!   where a block has ≥1 non-empty line, to clean up CRDT double-insertion artifacts.
//!   Structural blocks (thematic breaks like `---`) are exempt from dedup.
//! - `compact(state)`: decode then re-encode a CRDT state to GC tombstones.
//!
//! ## Agentic Contracts
//! - `merge` is always conflict-free — it never produces conflict markers.
//! - Agent content (client_id 1) appears before user content (client_id 2) at identical
//!   insertion points due to Yrs' deterministic client-ID ordering.
//! - Short-circuit: if `ours_text == theirs_text`, `merge` returns immediately without any
//!   CRDT operations.
//! - Stale base detection prevents duplicate insertions across multiple merge cycles.
//! - Shared common prefix (line-boundary snapped) is never inserted twice.
//! - `dedup_adjacent_blocks` removes blocks with ≥1 non-empty line; structural blocks
//!   (thematic breaks like `---`, `***`, `___`) are exempt to avoid false positives.
//! - `encode_state` / `decode_state` are inverse operations: round-trip preserves all text.
//! - `compact` is idempotent: compacting already-compact state is a no-op in terms of text.
//!
//! ## Evals
//! - `roundtrip_text`: `from_text(s).to_text() == s` for arbitrary content.
//! - `encode_decode_roundtrip`: encode then decode preserves text exactly.
//! - `apply_edit_insert`: insert at offset 0 prepends correctly.
//! - `apply_edit_delete`: delete range removes exact byte count.
//! - `apply_edit_replace`: delete + insert at same offset replaces content.
//! - `merge_both_append`: both sides add different text → both present, no conflict.
//! - `merge_agent_ordering`: agent and user insert at same position → agent content first.
//! - `merge_identical_sides`: ours == theirs → short-circuit, result equals either side.
//! - `merge_no_base_state`: `None` base → valid merged result, both sides present.
//! - `merge_stale_base_no_duplicates`: base is stale (< 50% common prefix) → no duplication.
//! - `merge_shared_prefix_no_duplication`: ours and theirs share new content beyond base →
//!   shared content appears exactly once.
//! - `dedup_adjacent_blocks_removes_duplicate`: two identical adjacent multi-line blocks →
//!   deduplicated to one.
//! - `dedup_adjacent_blocks_preserves_structural`: structural (thematic break) repeated blocks left intact.
//! - `dedup_adjacent_blocks_removes_single_line_content`: single-line content duplicates are removed.
//! - `compact_preserves_text`: compact state → decoded text unchanged.

use anyhow::{Context, Result};
use lazily::TextCrdt;
use std::cell::RefCell;

/// Peer id owning the base text of a [`CrdtDoc`]. Merge forks derive `ours`/`theirs`
/// peers from this (see [`merge_inner`]); a single-doc `CrdtDoc` only ever needs one.
const BASE_PEER: u64 = 0;

/// Convert a byte offset into a char index against `text`. Diff/editor offsets are
/// byte offsets (line-diff boundaries, so always char-aligned); lazily's
/// [`TextCrdt`] is char-indexed. Saturates to the char count if out of range.
fn byte_to_char(text: &str, byte_off: usize) -> usize {
    if byte_off >= text.len() {
        text.chars().count()
    } else {
        text[..byte_off].chars().count()
    }
}

/// CRDT document backed by a lazily [`TextCrdt`] (character-granular sequence CRDT)
/// for conflict-free merging. Replaces the former Yjs `Doc` backend; the document
/// text is authoritative, so state is persisted/rebuilt as UTF-8 text bytes rather
/// than an op-log (`tasks/agent-doc/plan-exchange-tree-seqcrdt-and-ipc-unify.md`).
///
/// `#idedeferredspin`: the [`TextCrdt`] is built on the first operation that needs
/// CRDT identity (an edit, a version vector, a delta, a merge). Until then the
/// document is its seed text, so `from_text(t).encode_state()` and
/// `decode_state(b)?.to_text()` are byte copies. Seeding a `TextCrdt` costs one
/// hash-map element per character and reading the text back walks all of them:
/// about one second per call on a 1 MB document in a release build. A retained
/// write replay over the 990 KB `sdk-dev.md` went through five such round trips per
/// journal intent (base state encode, two decodes, the discarded result state)
/// and held a JetBrains document lane at 100% of a core for about 90 s. The seed
/// is deterministic (`BASE_PEER`, one root chain), so building it later yields the
/// same CRDT the eager constructor built.
pub struct CrdtDoc {
    state: RefCell<CrdtDocState>,
}

/// Either the seed text of a [`CrdtDoc`] or its materialized [`TextCrdt`].
enum CrdtDocState {
    Seed(String),
    Crdt(TextCrdt),
}

thread_local! {
    /// `#idedeferredspin`: number of [`TextCrdt`]s this thread materialized for a
    /// [`CrdtDoc`]. Read through [`crdt_doc_materializations_on_this_thread`].
    static CRDT_DOC_MATERIALIZATIONS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// How many [`CrdtDoc`]s materialized their [`TextCrdt`] on the calling thread
/// since it started. A text-only path (merge base text, encoded state) must not
/// move this count; tests pin that a large-document merge does not.
pub fn crdt_doc_materializations_on_this_thread() -> u64 {
    CRDT_DOC_MATERIALIZATIONS.with(std::cell::Cell::get)
}

impl CrdtDoc {
    /// Create a new CRDT document initialized with the given text content.
    pub fn from_text(content: &str) -> Self {
        CrdtDoc {
            state: RefCell::new(CrdtDocState::Seed(content.to_string())),
        }
    }

    /// The document's [`TextCrdt`], built from the seed text on first use.
    fn crdt_mut(&self) -> std::cell::RefMut<'_, TextCrdt> {
        let mut state = self.state.borrow_mut();
        if let CrdtDocState::Seed(seed) = &*state {
            let crdt = TextCrdt::from_str(BASE_PEER, seed);
            CRDT_DOC_MATERIALIZATIONS.with(|count| count.set(count.get().saturating_add(1)));
            *state = CrdtDocState::Crdt(crdt);
        }
        std::cell::RefMut::map(state, |state| match state {
            CrdtDocState::Crdt(crdt) => crdt,
            CrdtDocState::Seed(_) => unreachable!("CrdtDoc seed was materialized above"),
        })
    }

    /// Shared access to the document's [`TextCrdt`], built on first use.
    fn crdt(&self) -> std::cell::Ref<'_, TextCrdt> {
        drop(self.crdt_mut());
        std::cell::Ref::map(self.state.borrow(), |state| match state {
            CrdtDocState::Crdt(crdt) => crdt,
            CrdtDocState::Seed(_) => unreachable!("CrdtDoc seed was materialized above"),
        })
    }

    /// Extract the current text content from the CRDT document.
    pub fn to_text(&self) -> String {
        match &*self.state.borrow() {
            CrdtDocState::Seed(seed) => seed.clone(),
            CrdtDocState::Crdt(crdt) => crdt.text(),
        }
    }

    /// Apply a local edit: delete `delete_len` bytes at byte `offset`, then insert
    /// `insert` there.
    #[allow(dead_code)] // Used in tests and stream write-back
    pub fn apply_edit(&self, offset: u32, delete_len: u32, insert: &str) {
        let mut t = self.crdt_mut();
        let cur = t.text();
        let start_char = byte_to_char(&cur, offset as usize);
        if delete_len > 0 {
            let end_char = byte_to_char(&cur, offset as usize + delete_len as usize);
            delete_char_range(&mut t, start_char, end_char);
        }
        if !insert.is_empty() {
            t.insert_str(start_char, insert);
        }
    }

    /// Encode the document state for persistence. Rebuild-from-text: the state is
    /// the visible UTF-8 text (the document is the source of truth), not a CRDT
    /// op-log.
    pub fn encode_state(&self) -> Vec<u8> {
        self.to_text().into_bytes()
    }

    /// Decode a previously encoded state (UTF-8 text bytes) into a new CrdtDoc.
    pub fn decode_state(bytes: &[u8]) -> Result<Self> {
        let text = std::str::from_utf8(bytes)
            .map_err(|e| anyhow::anyhow!("failed to decode CRDT state (not UTF-8): {e}"))?;
        Ok(CrdtDoc::from_text(text))
    }

    /// Replication frontier (`#docop-plane`): the compact version vector a partner
    /// sends so [`delta_since`](Self::delta_since) computes exactly the ops this
    /// canonical still lacks. This is the reliable-sync cursor that lets the connected
    /// editor feed the canonical continuously (so it is never frozen-stale).
    pub fn version_vector(&self) -> lazily::TextVersionVector {
        self.crdt().version_vector()
    }

    /// The document-op delta this replica holds that `their_vv` has not observed — the
    /// unit replicated over the reliable-sync document-op channel
    /// (`agent-doc-reliable-sync-io::document_op`).
    pub fn delta_since(&self, their_vv: &lazily::TextVersionVector) -> Vec<lazily::TextOp> {
        self.crdt().delta_since(their_vv)
    }

    /// Fold a replicated document-op delta into the canonical. Commutative,
    /// associative and idempotent (each op carries its own `OpId`), so a redelivered or
    /// reordered delta converges — the same contract the reliable-sync at-least-once
    /// transport relies on. Returns whether the visible text changed. This is the seam
    /// that keeps the canonical continuously fed and never frozen while an editor is
    /// connected.
    pub fn apply_delta(&self, ops: &[lazily::TextOp]) -> bool {
        self.crdt_mut().apply_delta(ops)
    }
}

impl lazily::CrdtTree for CrdtDoc {
    type VersionVector = lazily::TextVersionVector;
    type Delta = Vec<lazily::TextOp>;
    type Value = String;

    fn version_vector(&self) -> Self::VersionVector {
        CrdtDoc::version_vector(self)
    }

    fn delta_since(&self, version: &Self::VersionVector) -> Self::Delta {
        CrdtDoc::delta_since(self, version)
    }

    fn apply_delta(&mut self, delta: &Self::Delta) -> bool {
        CrdtDoc::apply_delta(self, delta)
    }

    fn text(&self) -> String {
        CrdtDoc::to_text(self)
    }

    fn value(&self) -> Self::Value {
        CrdtDoc::to_text(self)
    }

    fn merge_from(&mut self, other: &Self) -> bool {
        let other = other.crdt();
        self.crdt_mut().merge(&other)
    }
}

/// Merge two concurrent text versions against a common base using CRDT.
///
/// Creates three CRDT actors: base, ours, theirs.
/// Applies each side's edits as diffs from the base, then merges updates.
/// Returns the merged text (conflict-free).
///
/// **Stale base detection:** If the CRDT base text doesn't match either ours
/// or theirs as a prefix/substring, the base is stale. In that case, we use
/// `ours_text` as the base to prevent duplicate insertions.
pub fn merge(base_state: Option<&[u8]>, ours_text: &str, theirs_text: &str) -> Result<String> {
    merge_inner(base_state, ours_text, theirs_text, None)
}

/// Op-capture / evented-reflection merge (`#qnodemerge4`).
///
/// Same contract as [`merge`], but when `theirs_editor_ops` carries the
/// editor's *real* operations (captured from `DocumentListener.documentChanged`
/// / `onDidChangeTextDocument` as insert@offset / delete-range), the `theirs`
/// side of the merge is built by replaying those exact ops onto the CRDT
/// instead of reconstructing them from a Myers text diff.
///
/// A Myers diff picks *a* minimal edit script, not necessarily the one the user
/// actually performed — so two same-region edits can be mis-attributed and
/// duplicate. The captured ops are exact and intention-preserving.
///
/// **Safety gate (the acceptance invariant "ops replay equals editor-observed
/// state"):** the captured ops are used *only* if replaying them onto the
/// resolved merge base reproduces `theirs_text` byte-for-byte. If the ops were
/// captured against a different base (stale / advanced base, missed event),
/// replay will not match and the merge transparently falls back to the
/// diff-guess — never worse than today.
pub fn merge_with_editor_ops(
    base_state: Option<&[u8]>,
    ours_text: &str,
    theirs_text: &str,
    theirs_editor_ops: Option<&[EditorOp]>,
) -> Result<String> {
    merge_inner(base_state, ours_text, theirs_text, theirs_editor_ops)
}

fn merge_inner(
    base_state: Option<&[u8]>,
    ours_text: &str,
    theirs_text: &str,
    theirs_editor_ops: Option<&[EditorOp]>,
) -> Result<String> {
    // Short-circuit: if both sides are identical, no merge needed
    if ours_text == theirs_text {
        eprintln!("[crdt] ours == theirs, skipping merge");
        return Ok(ours_text.to_string());
    }

    // Bootstrap base doc from state or empty
    let base_doc = if let Some(bytes) = base_state {
        CrdtDoc::decode_state(bytes).context("failed to decode base CRDT state")?
    } else {
        CrdtDoc::from_text("")
    };
    let mut base_text = base_doc.to_text();
    // `#dupstrike`: the strike guard below counts rows against the caller's
    // base, before stale-base detection or prefix advancement rewrites it.
    let original_base_text = base_text.clone();

    // `#qcellmerge1` op-capture rung (default ON; kill-switch via
    // `AGENT_DOC_CELL_MERGE=0`). When the cell-merge master gate is enabled (the
    // production default) AND the live (theirs) side carries real captured editor
    // ops, route each op to the cell whose span contains it and replay it there,
    // then run the per-cell 3-way join. Ops are absolute offsets against the
    // merge base, so this happens BEFORE any stale-base / prefix-advancement
    // mutation of `base_text`. The op-routed join delegates to `merge_3way`, so
    // it inherits this branch's disjoint-edit `op_level_merge` and
    // conflict-surfacing. On any boundary-crossing / framing op (or stale ops)
    // the cell path signals `fell_back` and we drop through to the existing merge
    // unchanged — where the text-diff `op_level_merge` serves as the degraded
    // fallback. Master-gate explicitly OFF (`=0`) or ops-absent is byte-identical
    // to the legacy path.
    if let Some(ops) = theirs_editor_ops
        && !ops.is_empty()
        && crate::document_cell::document_cell_merge_enabled()
    {
        let outcome =
            crate::document_cell::merge_3way_with_ops(&base_text, ours_text, theirs_text, ops);
        if !outcome.fell_back {
            if !outcome.conflicts.is_empty() {
                let chose_ours = outcome
                    .conflicts
                    .iter()
                    .filter(|conflict| conflict.chosen == conflict.ours)
                    .count();
                eprintln!(
                    "[crdt] cell_merge(op-routed): {} conflict(s) resolved by component authorship (ours={} theirs={})",
                    outcome.conflicts.len(),
                    chose_ours,
                    outcome.conflicts.len() - chose_ours,
                );
            }
            eprintln!(
                "[crdt] cell_merge(op-routed): {} captured op(s) routed to cells and replayed",
                ops.len()
            );
            return guard_merge_growth(outcome.merged_text, ours_text, theirs_text);
        }
        eprintln!(
            "[crdt] cell_merge(op-routed): fell back to legacy merge_inner path (boundary-crossing/framing/stale ops)"
        );
    }

    eprintln!(
        "[crdt] merge: base_len={} ours_len={} theirs_len={}",
        base_text.len(),
        ours_text.len(),
        theirs_text.len()
    );

    // Capture committed assistant response headings from the *original* base,
    // before stale-base detection / prefix advancement can rewrite `base_text`.
    // Committed `### Re:` blocks are append-only history; a stale or divergent
    // `theirs` must not be able to delete them out of the merged result.
    // (#ipc-crdt-response-drift)
    let committed_response_headings = response_headings(&base_text);

    // Stale base detection: if the base text doesn't share enough content
    // with both sides, it's stale. Use ours as the base instead.
    // This prevents duplicate insertions when both sides contain text
    // that the stale base doesn't have.
    //
    // We check both common prefix AND common suffix. Template documents
    // have structural content (frontmatter, component markers, pending
    // sections) that bookend the exchange. When the exchange is short or
    // empty, only checking the prefix classifies a correct base as stale
    // (the suffix — closing markers + pending — goes uncounted).
    let ours_prefix = common_prefix_len(&base_text, ours_text);
    let ours_suffix = common_suffix_len(&base_text, ours_text);
    let theirs_prefix = common_prefix_len(&base_text, theirs_text);
    let theirs_suffix = common_suffix_len(&base_text, theirs_text);
    let base_len = base_text.len();

    // Clamp shared bytes to base_len (prefix + suffix can overlap for short strings)
    let ours_shared = (ours_prefix + ours_suffix).min(base_len);
    let theirs_shared = (theirs_prefix + theirs_suffix).min(base_len);

    if base_len > 0
        && (ours_shared as f64 / base_len as f64) < 0.5
        && (theirs_shared as f64 / base_len as f64) < 0.5
    {
        eprintln!(
            "[crdt] Stale CRDT base detected (shared: ours={}%, theirs={}%). Using ours as base.",
            (ours_shared * 100) / base_len,
            (theirs_shared * 100) / base_len
        );
        base_text = ours_text.to_string();
    }

    // Advance base to the common prefix of ours and theirs when it extends
    // beyond the point where the base diverges from either side.
    //
    // When both ours and theirs independently added the same text beyond the
    // base (e.g., both contain a user prompt that the base doesn't have),
    // the CRDT treats each insertion as independent and includes both, causing
    // duplication. Fix: use the common prefix of ours and theirs as the effective
    // base, so shared additions are not treated as independent insertions.
    //
    // The divergence point (`base_diverge`) is where the base stops matching
    // either side. Content shared by ours and theirs beyond this point was
    // added by both sides independently and must be promoted into the base.
    //
    // This handles two patterns:
    //   Pattern 1 (mutual prefix > base length):
    //     base   = "old content"
    //     ours   = "old content + user prompt + agent response"
    //     theirs = "old content + user prompt + small edit"
    //   Pattern 2 (base has trailing structure beyond divergence):
    //     base   = "header + empty exchange + footer"
    //     ours   = "header + prompt + response + footer"
    //     theirs = "header + prompt + boundary + footer"
    //   Both diverge from base at "header", but share "prompt" beyond it.
    let mutual_prefix = common_prefix_len(ours_text, theirs_text);
    let base_diverge =
        common_prefix_len(&base_text, ours_text).max(common_prefix_len(&base_text, theirs_text));
    if mutual_prefix > base_diverge {
        // Snap to a line boundary to avoid splitting mid-line/mid-word.
        // Without this, the shared prefix can include partial formatting
        // sequences (e.g., a leading `*` from `**bold**`), causing the
        // CRDT merge to separate that character from the rest of the
        // formatting, producing garbled text like `*Soft-bristle brush only**`
        // instead of `**Soft-bristle brush only**`.
        // `mutual_prefix` is a BYTE count from `common_prefix_len`, which walks
        // raw bytes and can stop partway through a multi-byte character when the
        // two sides diverge inside one (for example `❯` vs `❮`, which share
        // their first two bytes). Slicing at that index panics, so floor it to a
        // char boundary first. Flooring cannot lose a line boundary: no UTF-8
        // continuation byte can be `\n`.
        let mutual_prefix = floor_char_boundary(ours_text, mutual_prefix);
        let snap = &ours_text[..mutual_prefix];
        let snapped = match snap.rfind('\n') {
            Some(pos) if pos >= base_diverge => pos + 1,
            _ => base_diverge, // no suitable line boundary — don't advance
        };
        if snapped > base_diverge {
            eprintln!(
                "[crdt] Advancing base to shared prefix (diverge={} → {})",
                base_diverge, snapped
            );
            base_text = ours_text[..snapped].to_string();
        }
    }

    // One side never left the resolved base, so the three-way result is the
    // other side's text. A Myers line diff plus a character CRDT of a 1 MB
    // exchange, only to discover that insert, is the whole-document walk
    // `#idedeferredspin` exists to avoid. The committed-response and strike
    // guards still see the original base.
    if ours_text == base_text || theirs_text == base_text {
        eprintln!(
            "[crdt] one-sided merge: base_len={} unchanged={} other_len={}",
            base_text.len(),
            if ours_text == base_text {
                "ours"
            } else {
                "theirs"
            },
            if ours_text == base_text {
                theirs_text.len()
            } else {
                ours_text.len()
            },
        );
        let merged = if ours_text == base_text {
            theirs_text.to_string()
        } else {
            ours_text.to_string()
        };
        let merged =
            guard_committed_responses(merged, &committed_response_headings, ours_text, theirs_text);
        let merged = collapse_duplicate_concurrent_strikes(
            merged,
            &original_base_text,
            ours_text,
            theirs_text,
        );
        return guard_merge_growth(dedup_adjacent_blocks(&merged), ours_text, theirs_text);
    }

    // Op-capture gate (#qnodemerge4): prefer the editor's real ops for `theirs`
    // when replaying them onto the resolved base reproduces `theirs_text`
    // exactly. Otherwise (no ops, or ops captured against a divergent base) fall
    // back to the diff-guess. Validated against the *resolved* `base_text` so a
    // stale/advanced base correctly disqualifies the captured ops.
    let theirs_replay_ops = match theirs_editor_ops {
        // Conservative offset-safety guard: feed real ops to Yrs only when the
        // base and theirs are ASCII. The op byte-offsets match `apply_ops`'s
        // byte-cursor convention, but Yrs index/offset semantics for non-ASCII
        // text are not asserted here, so unicode regions fall back to the
        // diff-guess (no regression). Per-component merge (#qnodemerge3) means
        // an emoji in `queue` never disables op-replay for ASCII `exchange`
        // prose. (#qnodemerge4)
        Some(ops) if !ops.is_empty() && base_text.is_ascii() && theirs_text.is_ascii() => {
            match replay_editor_ops(&base_text, ops) {
                Some(replayed) if replayed == theirs_text => {
                    eprintln!(
                        "[crdt] editor_ops_replayed: {} captured op(s) reproduce theirs exactly (#qnodemerge4)",
                        ops.len()
                    );
                    Some(ops)
                }
                _ => {
                    eprintln!(
                        "[crdt] editor_ops_fallback: {} captured op(s) do not replay to theirs from the resolved base (stale/misaligned) — using diff-guess (#qnodemerge4)",
                        ops.len()
                    );
                    None
                }
            }
        }
        _ => None,
    };

    // Compute diffs from base to each side
    let ours_ops = compute_edit_ops(&base_text, ours_text);
    let theirs_ops = compute_edit_ops(&base_text, theirs_text);

    // Build the base CRDT from the (possibly stale-detection-rebuilt) base text,
    // then two divergent forks. lazily orders same-origin concurrent inserts by
    // OpId `(counter, peer)` DESCENDING, so at an equal counter the HIGHER peer
    // sorts first. Give `ours` (agent) the higher peer (2) so agent content lands
    // before human content at a shared append boundary — the lazily analogue of
    // the former Yjs lower-client-id-first ordering.
    let base_crdt = TextCrdt::from_str(BASE_PEER, &base_text);

    let mut ours_crdt = base_crdt.fork(2);
    apply_ops_lazily(&mut ours_crdt, &ours_ops);

    // Apply theirs edits — from the editor's real ops when the gate passed,
    // otherwise from the diff-guess (#qnodemerge4).
    let mut theirs_crdt = base_crdt.fork(1);
    match theirs_replay_ops {
        Some(ops) => apply_editor_ops_lazily(&mut theirs_crdt, ops),
        None => apply_ops_lazily(&mut theirs_crdt, &theirs_ops),
    }

    // Merge theirs into ours (conflict-free), then read the merged text.
    ours_crdt.merge(&theirs_crdt);
    let merged = ours_crdt.text();

    // Committed-response protection (#ipc-crdt-response-drift): a stale or
    // divergent `theirs` (e.g. a concurrent foreign supervisor, or a stale
    // editor live-buffer pushed by convergence) can present a document that has
    // *lost* a `### Re:` response block which was already committed (present in
    // `base`) and is still present in `ours`. The line-diff merge would honor
    // that foreign deletion and strip the committed response from the result
    // ("### Re: header missing" / prior response hoisted away). Foreign writers
    // must not delete committed exchange history.
    let merged =
        guard_committed_responses(merged, &committed_response_headings, ours_text, theirs_text);

    // `#dupstrike`: two sides that struck the same row each replaced it, and
    // the line-diff CRDT keeps both replacements.
    let merged =
        collapse_duplicate_concurrent_strikes(merged, &original_base_text, ours_text, theirs_text);

    // Post-merge dedup: remove identical adjacent blocks (#15)
    guard_merge_growth(dedup_adjacent_blocks(&merged), ours_text, theirs_text)
}

/// One node of the per-component document segmentation (`#qcellmerge1`).
///
/// A document is decomposed into an alternating sequence of interstitial text
/// (preamble, gaps between components, trailing residue) and `<!-- agent:* -->`
/// component regions. Each node merges against its own base independently so
/// unrelated nodes (e.g. `exchange` vs `queue`) never contend and content can
/// never splice across components.
#[derive(Debug, Clone)]
enum Node {
    /// Free text outside any component marker (always present between/around
    /// components, possibly empty, to keep ours/theirs node sequences aligned).
    Interstitial(String),
    /// A full `<!-- agent:name -->...<!-- /agent:name -->` region, markers included.
    Component { name: String, text: String },
}

impl Node {
    fn component_name(&self) -> Option<&str> {
        match self {
            Node::Component { name, .. } => Some(name.as_str()),
            Node::Interstitial(_) => None,
        }
    }

    fn text(&self) -> &str {
        match self {
            Node::Interstitial(t) => t,
            Node::Component { text, .. } => text,
        }
    }
}

/// Segment `text` into top-level nodes: `I0 C0 I1 C1 … C(n-1) In`.
///
/// Interstitial slots are always emitted (even when empty) so two documents
/// with the same component-name sequence produce structurally-aligned node
/// vectors that can be paired by index.
fn segment_into_nodes(text: &str) -> Result<Vec<Node>> {
    let comps = agent_doc_element::element::parse(text)?;
    // Top-level components only: a component is top-level if it is not nested
    // inside any other component's span.
    let mut top: Vec<&agent_doc_element::element::Component> = comps
        .iter()
        .filter(|c| {
            !comps.iter().any(|o| {
                !std::ptr::eq(o, *c) && o.open_start <= c.open_start && c.close_end <= o.close_end
            })
        })
        .collect();
    top.sort_by_key(|c| c.open_start);

    let mut nodes = Vec::with_capacity(top.len() * 2 + 1);
    let mut cursor = 0usize;
    for c in top {
        // Interstitial slot before this component (possibly empty).
        nodes.push(Node::Interstitial(text[cursor..c.open_start].to_string()));
        nodes.push(Node::Component {
            name: c.name.clone(),
            text: text[c.open_start..c.close_end].to_string(),
        });
        cursor = c.close_end;
    }
    // Trailing interstitial slot (possibly empty).
    nodes.push(Node::Interstitial(text[cursor..].to_string()));
    Ok(nodes)
}

/// Shared `#qcellmerge1` cell-merge seam used by both the text path
/// ([`merge_by_component`]) and the persistence path
/// ([`MultiNodeState::merge`]) so the two entry points compute byte-identical
/// merged text for the same inputs under the flag.
///
/// Returns `Some(merged_text)` when the per-cell 3-way merge succeeds (the
/// caller should return that text and, on the persistence path, rebuild its
/// advanced state from the SAME text). Returns `None` on `fell_back`, so the
/// caller runs its existing legacy merge path unchanged. The caller is
/// responsible for gating this behind [`document_cell::document_cell_merge_enabled`].
fn try_cell_merge_text(
    base_text: &str,
    ours_text: &str,
    theirs_text: &str,
    site: &str,
) -> Option<String> {
    let outcome = crate::document_cell::merge_3way(base_text, ours_text, theirs_text);
    if outcome.fell_back {
        eprintln!("[crdt] cell_merge: fell back to legacy {site} path");
        return None;
    }
    if !outcome.conflicts.is_empty() {
        let chose_ours = outcome
            .conflicts
            .iter()
            .filter(|conflict| conflict.chosen == conflict.ours)
            .count();
        eprintln!(
            "[crdt] cell_merge: {} conflict(s) resolved by component authorship (ours={} theirs={})",
            outcome.conflicts.len(),
            chose_ours,
            outcome.conflicts.len() - chose_ours,
        );
    }
    Some(outcome.merged_text)
}

/// Component-scoped three-way CRDT merge (`#qcellmerge1`) — the anti-corruption rung.
///
/// Instead of reconciling the whole document as one text blob (which lets
/// unrelated edits contend and content splice across components — e.g. agent
/// console output merged INTO `agent:queue`), this splits ours/theirs/base into
/// per-component nodes and runs [`merge`] on each node against its own base.
///
/// - Nodes are paired by their component-name sequence. Component base text is
///   resolved by name (components are unique per document in practice), so the
///   `exchange` committed-response guard inside [`merge`] still sees its real base.
/// - **Structural divergence** — when ours and theirs disagree on which
///   components exist (a component added/removed on one side) — falls back to the
///   whole-document [`merge`] for the entire document, logged, never silently.
/// - A document with no `agent:*` components (inline mode) delegates directly to
///   [`merge`] with the original base state, preserving legacy behavior exactly.
fn merge_by_component_authoritative(
    base_state: Option<&[u8]>,
    ours_text: &str,
    theirs_text: &str,
) -> Result<String> {
    if ours_text == theirs_text {
        return Ok(ours_text.to_string());
    }

    // `#qcellmerge1` cutover seam (default ON, env kill-switch). Unless
    // `AGENT_DOC_CELL_MERGE` is explicitly falsy, attempt the lazily-`reconcile`-
    // based per-cell 3-way merge first. It signals `fell_back` for any structural
    // divergence; on fallback (or the explicit kill-switch) the existing
    // whole-doc / per-node path below runs unchanged.
    if crate::document_cell::document_cell_merge_enabled() {
        let base_text = match base_state {
            Some(bytes) => CrdtDoc::decode_state(bytes)
                .map(|d| d.to_text())
                .unwrap_or_default(),
            None => String::new(),
        };
        if let Some(merged) =
            try_cell_merge_text(&base_text, ours_text, theirs_text, "merge_by_component")
        {
            return Ok(merged);
        }
    }

    let ours_nodes = match segment_into_nodes(ours_text) {
        Ok(c) => c,
        Err(e) => {
            eprintln!(
                "[crdt] merge_by_component: failed to segment ours ({e}); falling back to whole-doc merge"
            );
            return merge(base_state, ours_text, theirs_text);
        }
    };
    let theirs_nodes = match segment_into_nodes(theirs_text) {
        Ok(c) => c,
        Err(e) => {
            eprintln!(
                "[crdt] merge_by_component: failed to segment theirs ({e}); falling back to whole-doc merge"
            );
            return merge(base_state, ours_text, theirs_text);
        }
    };

    let ours_names: Vec<&str> = ours_nodes.iter().filter_map(Node::component_name).collect();
    let theirs_names: Vec<&str> = theirs_nodes
        .iter()
        .filter_map(Node::component_name)
        .collect();

    // No components on either side (inline-mode doc): preserve exact legacy
    // behavior by delegating to the whole-doc merge with the original state.
    if ours_names.is_empty() && theirs_names.is_empty() {
        return merge(base_state, ours_text, theirs_text);
    }

    // Structural divergence: the set/order of components differs. Model it as
    // component add/remove ops relative to base (#crdt-component-splice case 1):
    // when one side's component set is a clean superset (a component added, none
    // removed or reordered), align by name and merge per-component so the framing
    // stays valid — instead of the whole-doc merge, which cross-splices. Genuine
    // divergence (reorder / both-added-different) still falls back to whole-doc.
    if ours_names != theirs_names {
        let base_text_for_sets = match base_state {
            Some(bytes) => CrdtDoc::decode_state(bytes)
                .map(|d| d.to_text())
                .unwrap_or_default(),
            None => String::new(),
        };
        if let Some(merged) =
            merge_divergent_component_sets(&base_text_for_sets, &ours_nodes, &theirs_nodes)
        {
            // Structural safety net: only emit if the result round-trips cleanly.
            if segment_into_nodes(&merged).is_ok() {
                return Ok(merged);
            }
        }
        eprintln!(
            "[crdt] merge_by_component: structural divergence (ours components {ours_names:?} != theirs {theirs_names:?}); falling back to whole-doc merge"
        );
        return merge(base_state, ours_text, theirs_text);
    }

    // Resolve base text and a name→content map for per-node base alignment.
    let base_text = match base_state {
        Some(bytes) => match CrdtDoc::decode_state(bytes) {
            Ok(doc) => doc.to_text(),
            Err(e) => {
                eprintln!(
                    "[crdt] merge_by_component: failed to decode base state ({e}); merging nodes without a base"
                );
                String::new()
            }
        },
        None => String::new(),
    };
    let base_nodes = segment_into_nodes(&base_text).unwrap_or_default();
    let mut base_by_name: std::collections::HashMap<&str, &str> = std::collections::HashMap::new();
    for node in &base_nodes {
        if let Node::Component { name, text } = node {
            base_by_name.entry(name.as_str()).or_insert(text.as_str());
        }
    }
    // Interstitial base slots, paired positionally with ours/theirs interstitials.
    let base_interstitials: Vec<&str> = base_nodes
        .iter()
        .filter_map(|c| match c {
            Node::Interstitial(t) => Some(t.as_str()),
            Node::Component { .. } => None,
        })
        .collect();

    let merged_nodes = merge_aligned_nodes(&ours_nodes, &theirs_nodes, |name, idx| match name {
        Some(n) => base_by_name.get(n).map(|s| s.to_string()),
        None => base_interstitials.get(idx).map(|s| s.to_string()),
    })?;
    let merged: String = merged_nodes.into_iter().map(|(_, text)| text).collect();

    // Structural safety net (#hap7): a per-node leaf merge can, for some shapes
    // (e.g. a compacted-exchange body whose prose mentions the component markers,
    // or an interstitial carrying a stray heading), reassemble into a document
    // whose top-level component framing no longer round-trips — a duplicated or
    // dropped `<!-- /agent:NAME -->` close, or a changed component-name sequence.
    // That malformed shape would then trip the downstream exchange-tail / boundary
    // repair. Rather than emit it, fall back to the proven whole-doc `merge`
    // (logged, never silent) — the same "never worse than today" contract the
    // op-capture gate and the structural-divergence branch above already honor.
    let merged_names: Vec<String> = match segment_into_nodes(&merged) {
        Ok(nodes) => nodes
            .iter()
            .filter_map(|n| n.component_name().map(str::to_string))
            .collect(),
        Err(e) => {
            eprintln!(
                "[crdt] merge_by_component: merged result failed to re-segment ({e}); falling back to whole-doc merge"
            );
            return merge(base_state, ours_text, theirs_text);
        }
    };
    let names_match = merged_names.len() == ours_names.len()
        && merged_names
            .iter()
            .zip(ours_names.iter())
            .all(|(m, o)| m.as_str() == *o);
    if !names_match {
        eprintln!(
            "[crdt] merge_by_component: merged component framing diverged (ours {ours_names:?} != merged {merged_names:?}); falling back to whole-doc merge"
        );
        return merge(base_state, ours_text, theirs_text);
    }

    Ok(merged)
}

/// Env kill-switch for the lossless-tree merge cutover (`#lzlosstree`). Mirrors
/// `#qcellmerge1`'s `AGENT_DOC_CELL_MERGE`: **default ON**, and only an explicit
/// falsy value (`0`/`false`/`off`/`no`, case/space-insensitive) turns it off.
pub const LOSSLESS_MERGE_ENV: &str = "AGENT_DOC_LOSSLESS_MERGE";

/// Whether the lossless-tree per-component merge is authoritative when it is
/// confident. Default ON with the [`LOSSLESS_MERGE_ENV`] kill-switch.
pub fn lossless_tree_merge_enabled() -> bool {
    match std::env::var(LOSSLESS_MERGE_ENV) {
        Ok(v) => !matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        ),
        Err(_) => true,
    }
}

/// Public per-component 3-way merge. The lossless-tree merge (`#lzlosstree`) is the
/// **authority-of-record for every merge where a structural 3-way is provably
/// sufficient**: when
/// [`merge_via_lossless_tree`](agent_doc_markdown_lossless::merge_via_lossless_tree)
/// is confident (identical framing on all three sides, every component body merging
/// unambiguously) *and* its result is byte-identical to the causality-aware CRDT,
/// the tree's result is returned as the authoritative value.
///
/// The CRDT remains the arbiter for exactly one reason: a pure-text tree merge is
/// causality-blind, so it cannot tell a legitimate forward edit from a **stale-side
/// revert** (a stale replica un-striking a struck queue head, or dropping a
/// committed exchange block). In those cases the CRDT's op history keeps the forward
/// state and the tree would regress it, so the two diverge and the CRDT result wins;
/// the divergence is logged as `lossless_merge_divergence` — the worklist for giving
/// the tree op causality (durable-frontier phase) so it can become authoritative on
/// disagreement too, at which point the CRDT computation can be dropped entirely.
///
/// Default-ON with the [`LOSSLESS_MERGE_ENV`] kill-switch (mirrors `#qcellmerge1`):
/// a single env var reverts to the pure legacy path.
///
/// # Full flip on the additive path
///
/// When the tree is confident **and both sides only *inserted* relative to base**
/// (each is a line-supersequence of base — no line deleted or reordered), no
/// stale-side revert is possible, so a structural 3-way is provably causally safe
/// and **the flat full-document CRDT is not computed at all**. This is the common,
/// perf-critical case (appending an agent response, a new queue line): the tree is
/// the sole authority and the merge cost drops to the edited subtree. Only when a
/// side *deleted* content — where a stale revert could regress a struck head or a
/// committed block — does the CRDT run, as the arbiter of the guarded path.
fn canonicalize_complete_document_replay<'a>(side: &str, text: &'a str) -> Result<&'a str> {
    if let Some(replay) = crate::document_replay::coalesce_exact_document_replay(text) {
        eprintln!(
            "[crdt] merge_by_component: coalesced whole-document replay side={side} copies={} retained_additions={} original_len={} canonical_len={}",
            replay.copies,
            replay.retained_additions,
            text.len(),
            replay.canonical.len(),
        );
        return Ok(replay.canonical);
    }
    if crate::document_replay::has_dual_complete_projection_shape(text) {
        anyhow::bail!(
            "merge_by_component rejected divergent whole-document replay on {side}; refusing unsafe whole-document fallback"
        );
    }
    Ok(text)
}

pub fn merge_by_component(
    base_state: Option<&[u8]>,
    ours_text: &str,
    theirs_text: &str,
) -> Result<String> {
    let ours_text = canonicalize_complete_document_replay("ours", ours_text)?;
    let theirs_text = canonicalize_complete_document_replay("theirs", theirs_text)?;
    if !lossless_tree_merge_enabled() {
        return merge_by_component_authoritative(base_state, ours_text, theirs_text)
            .map(|merged| finish_merged_against_operator(merged, theirs_text));
    }
    let base_text = match base_state {
        Some(bytes) => CrdtDoc::decode_state(bytes)
            .map(|d| d.to_text())
            .unwrap_or_default(),
        None => String::new(),
    };
    let Some(tree_text) =
        agent_doc_markdown_lossless::merge_via_lossless_tree(&base_text, ours_text, theirs_text)
    else {
        // The tree is not confident (conflict / structural or frontmatter divergence
        // / opaque markers): the causality-aware CRDT owns this merge.
        return merge_by_component_authoritative(base_state, ours_text, theirs_text)
            .map(|merged| finish_merged_against_operator(merged, theirs_text));
    };
    // FULL flip: both sides are insertions-only over base ⇒ no deletion ⇒ no stale
    // revert is possible ⇒ the tree is the sole authority and the CRDT never runs.
    if line_supersequence_of(&base_text, ours_text)
        && line_supersequence_of(&base_text, theirs_text)
    {
        eprintln!(
            "[crdt] merge_by_component: lossless-tree authoritative, CRDT skipped (additive merged_len={})",
            tree_text.len()
        );
        return Ok(finish_merged_against_operator(tree_text, theirs_text));
    }
    // GUARDED path: a side deleted content relative to base, so a stale-side revert
    // is possible. Compute the causality-aware CRDT; the tree wins only on byte
    // agreement, otherwise the CRDT arbitrates (struck-head / committed-block cases)
    // and the divergence is logged as the op-causality worklist.
    let authoritative = merge_by_component_authoritative(base_state, ours_text, theirs_text);
    if let Ok(crdt_text) = &authoritative {
        if &tree_text == crdt_text {
            eprintln!(
                "[crdt] merge_by_component: lossless-tree authoritative (agrees, merged_len={})",
                tree_text.len()
            );
            return Ok(finish_merged_against_operator(tree_text, theirs_text));
        }
        eprintln!(
            "[crdt] merge_by_component: lossless_merge_divergence tree_len={} crdt_len={} (keeping CRDT — needs op causality)",
            tree_text.len(),
            crdt_text.len()
        );
    }
    authoritative.map(|merged| finish_merged_against_operator(merged, theirs_text))
}

fn finish_merged_against_operator(merged: String, operator: &str) -> String {
    let finished = finish_component_merge(merged);
    drop_agent_only_comment_leaves(finished, operator)
}

fn finish_component_merge(text: String) -> String {
    let stripped = drop_queue_empty_list_placeholders(text);
    let repaired =
        agent_doc_element_queue::repair_generated_id_before_list_marker(&stripped).into_owned();
    // A trailing reply glyph on an unlabeled packet row is not a new list
    // key. The keyed merge already joined the marked editor line; drop only
    // that token so the operator's words stay.
    let repaired =
        agent_doc_markdown_ast::reply_row::strip_spurious_operator_reply_glyphs(&repaired);
    // A keyed exchange keeps the live cycle's boundary in the preamble and
    // the response branch's boundary after the new `### Re:` block. Those
    // markers are not adjacent, and the singleton guard then rejects the run.
    // The later marker is the response transaction; earlier copies are the
    // previous cycle.
    collapse_extra_exchange_boundaries(repaired)
}

/// Drop every standalone exchange boundary except the last one.
///
/// The surviving marker stays where it is, so an unresolved prompt typed
/// after it remains after it. Fenced copies are document text, not markers.
fn collapse_extra_exchange_boundaries(text: String) -> String {
    // The common merge has no second marker. Parsing a megabyte exchange here
    // would put the unchanged-component path back on the tree-sitter walk this
    // bound exists to avoid.
    if !has_two_boundary_markers(&text) {
        return text;
    }
    let Ok(components) = agent_doc_element::element::parse(&text) else {
        return text;
    };
    let edits = components
        .iter()
        .filter(|component| component.name == "exchange")
        .filter_map(|component| {
            let body = component.content(&text);
            let collapsed = collapse_extra_boundary_lines(body);
            (collapsed != body).then_some((component.open_end, component.close_start, collapsed))
        })
        .collect::<Vec<_>>();
    if edits.is_empty() {
        return text;
    }
    let mut out = text;
    for (start, end, body) in edits.into_iter().rev() {
        out.replace_range(start..end, &body);
    }
    out
}

fn collapse_extra_boundary_lines(body: &str) -> String {
    let mut fence: Option<&'static str> = None;
    let mut markers = Vec::new();
    for (index, line) in body.split_inclusive('\n').enumerate() {
        let core = line.trim_end_matches(['\n', '\r']);
        let trimmed = core.trim();
        if let Some(marker) = fence {
            if trimmed == marker {
                fence = None;
            }
            continue;
        }
        if trimmed.starts_with("```") {
            fence = Some("```");
            continue;
        }
        if trimmed.starts_with("~~~") {
            fence = Some("~~~");
            continue;
        }
        if is_standalone_boundary_line(trimmed) {
            markers.push(index);
        }
    }
    if markers.len() <= 1 {
        return body.to_string();
    }
    let keep = *markers.last().expect("two markers have a last line");
    let mut out = String::with_capacity(body.len());
    for (index, line) in body.split_inclusive('\n').enumerate() {
        if markers.contains(&index) && index != keep {
            continue;
        }
        out.push_str(line);
    }
    out
}

fn is_standalone_boundary_line(trimmed: &str) -> bool {
    trimmed.starts_with("<!-- agent:boundary:") && trimmed.ends_with("-->")
}

fn has_two_boundary_markers(text: &str) -> bool {
    let Some(first) = text.find("<!-- agent:boundary:") else {
        return false;
    };
    text[first + "<!-- agent:boundary:".len()..].contains("<!-- agent:boundary:")
}

/// Drop top-level editor placeholder bullets from queue bodies after a merge.
///
/// An additive tree merge keeps a theirs-only `- ` because it is an
/// insertion. That marker is not queue content. Fenced payload lines stay. An
/// indented blank subitem is a comment leaf (`#blanksubitem`): the operator's
/// copy stays and an agent-only copy is dropped against the operator body.
fn drop_queue_empty_list_placeholders(text: String) -> String {
    let Ok(components) = agent_doc_element::element::parse(&text) else {
        return text;
    };
    let edits = components
        .iter()
        .filter(|component| component.name == "queue")
        .filter_map(|component| {
            let body = component.content(&text);
            let stripped = strip_empty_list_placeholders_outside_fences(body);
            (stripped != body).then_some((component.open_end, component.close_start, stripped))
        })
        .collect::<Vec<_>>();
    if edits.is_empty() {
        return text;
    }
    let mut out = text;
    for (start, end, body) in edits.into_iter().rev() {
        out.replace_range(start..end, &body);
    }
    out
}

fn strip_empty_list_placeholders_outside_fences(body: &str) -> String {
    let mut fence: Option<&'static str> = None;
    let mut out = String::with_capacity(body.len());
    for line in body.split_inclusive('\n') {
        let core = line.trim_end_matches(['\n', '\r']);
        let trimmed = core.trim();
        if let Some(marker) = fence {
            if trimmed == marker {
                fence = None;
            }
            out.push_str(line);
            continue;
        }
        if trimmed.starts_with("```") {
            fence = Some("```");
            out.push_str(line);
            continue;
        }
        if trimmed.starts_with("~~~") {
            fence = Some("~~~");
            out.push_str(line);
            continue;
        }
        if agent_doc_element_queue::subprompts::is_empty_list_placeholder_line(core) {
            continue;
        }
        out.push_str(line);
    }
    out
}

/// Whether every line of `base` appears, in order, within `side` — i.e. `side` was
/// produced from `base` by **insertions only** (no line deleted or reordered). When
/// this holds for both merge sides there is no deletion, hence no stale-side revert
/// to mishandle, so a structural 3-way merge is causally safe without the CRDT.
fn line_supersequence_of(base: &str, side: &str) -> bool {
    let mut base_lines = base.lines();
    let Some(mut want) = base_lines.next() else {
        return true; // empty base ⇒ trivially preserved
    };
    for line in side.lines() {
        if line == want {
            match base_lines.next() {
                Some(next) => want = next,
                None => return true, // consumed every base line in order
            }
        }
    }
    false
}

/// Merge aligned `ours`/`theirs` node vectors (same component-name sequence),
/// resolving each node's base text via `resolve_base`. `resolve_base` is called
/// with `(component_name, interstitial_index)` — `name` is `Some` for a
/// component node (and `interstitial_index` is meaningless), `None` for an
/// interstitial node (paired positionally by `interstitial_index`). Returns the
/// merged `(component_name, text)` per node in document order.
///
/// This is the shared per-node reconciliation loop behind both
/// [`merge_by_component`] (base resolved from a decoded whole-doc state) and
/// [`MultiNodeState::merge`] (base resolved from per-node persisted states).
/// Whether `sub` is a subsequence of `sup` (every name in `sub` appears in `sup`
/// in the same relative order). Used to decide a divergent component set is a
/// clean superset (a component ADDED on one side, none removed or reordered).
fn is_name_subsequence(sub: &[&str], sup: &[&str]) -> bool {
    let mut it = sup.iter();
    sub.iter().all(|name| it.any(|s| s == name))
}

/// Merge two documents whose top-level component SETS differ (structural
/// divergence — operator directive: "structural divergence should send change ops
/// to the document model"). Modeled as component add/remove *ops* relative to
/// base: a component present on only one side is a keep (an add), a component on
/// both sides is merged per-component (framing-safe). Applied only when one side's
/// component-name sequence is a **superset** of the other's (a component added,
/// none removed or reordered) and names are unique — the realistic case. Returns
/// `None` on genuine divergence (reorder / both-added-different) so the caller
/// keeps the whole-doc fallback. Reassembles from the superset side's node stream,
/// so component framing is valid by construction (no cross-splice).
fn merge_divergent_component_sets(
    base_text: &str,
    ours_nodes: &[Node],
    theirs_nodes: &[Node],
) -> Option<String> {
    let names = |nodes: &[Node]| -> Vec<String> {
        nodes
            .iter()
            .filter_map(|n| n.component_name().map(str::to_string))
            .collect()
    };
    let ours_names = names(ours_nodes);
    let theirs_names = names(theirs_nodes);
    let unique = |v: &[String]| {
        let mut s = v.to_vec();
        s.sort();
        s.dedup();
        s.len() == v.len()
    };
    if !unique(&ours_names) || !unique(&theirs_names) {
        return None; // repeated top-level names make name-keyed alignment ambiguous
    }
    let ours_ref: Vec<&str> = ours_names.iter().map(String::as_str).collect();
    let theirs_ref: Vec<&str> = theirs_names.iter().map(String::as_str).collect();

    // The superset side is the one whose name sequence contains the other's.
    let sup_nodes = if is_name_subsequence(&ours_ref, &theirs_ref) {
        theirs_nodes
    } else if is_name_subsequence(&theirs_ref, &ours_ref) {
        ours_nodes
    } else {
        return None; // genuine divergence (reorder / both added different) → whole-doc
    };

    let comp_text_by_name = |nodes: &[Node]| -> std::collections::HashMap<String, String> {
        nodes
            .iter()
            .filter_map(|n| match n {
                Node::Component { name, text } => Some((name.clone(), text.clone())),
                Node::Interstitial(_) => None,
            })
            .collect()
    };
    let ours_map = comp_text_by_name(ours_nodes);
    let theirs_map = comp_text_by_name(theirs_nodes);
    let base_map = segment_into_nodes(base_text)
        .map(|n| comp_text_by_name(&n))
        .unwrap_or_default();

    let mut out = String::new();
    for node in sup_nodes {
        match node {
            Node::Interstitial(t) => out.push_str(t),
            Node::Component { name, text } => {
                let merged = match (ours_map.get(name), theirs_map.get(name)) {
                    // Present on both sides → merge per-component (framing-safe).
                    (Some(o), Some(t)) => {
                        merge_one_component(name, base_map.get(name).map(String::as_str), o, t)
                            .ok()?
                    }
                    // Present on only one side — an ADD (not in base) or the other
                    // side's DELETE (in base). Either way, KEEP the component with
                    // its valid framing: this is conservative (never drops operator
                    // content — the #queue-clear-unrun-items / append-only-exchange
                    // data-loss class) and framing-safe (no cross-splice), which is
                    // strictly better than the whole-doc scrambler. Honoring a
                    // legitimate operator component-delete is a deliberate semantic
                    // deferred to the op-based per-cell model (crdt_sync migration).
                    _ => text.clone(),
                };
                out.push_str(&merged);
            }
        }
    }
    Some(out)
}

fn merge_aligned_nodes<F>(
    ours_nodes: &[Node],
    theirs_nodes: &[Node],
    mut resolve_base: F,
) -> Result<Vec<(Option<String>, String)>>
where
    F: FnMut(Option<&str>, usize) -> Option<String>,
{
    let mut merged = Vec::with_capacity(ours_nodes.len());
    let mut interstitial_idx = 0usize;
    for (ours_node, theirs_node) in ours_nodes.iter().zip(theirs_nodes.iter()) {
        let name = ours_node.component_name();
        let node_base = resolve_base(name, interstitial_idx);
        if name.is_none() {
            interstitial_idx += 1;
        }

        let ours_slice = ours_node.text();
        let theirs_slice = theirs_node.text();

        let merged_text = if let Some(component_name) = name {
            // Phase 3 (#qnodemerge3) + framing-safe fallback (#crdt-component-splice):
            // keyed per-child reconciliation when splittable, else a body-only merge
            // that reframes with valid markers — never a text merge of the framed
            // slice (which could duplicate/drop the component markers).
            merge_one_component(
                component_name,
                node_base.as_deref(),
                ours_slice,
                theirs_slice,
            )?
        } else {
            // Interstitial (no component framing to protect): flat leaf merge.
            let node_base_state = node_base
                .as_deref()
                .map(|t| CrdtDoc::from_text(t).encode_state());
            merge(node_base_state.as_deref(), ours_slice, theirs_slice)?
        };
        merged.push((name.map(str::to_string), merged_text));
    }
    Ok(merged)
}

// ---------------------------------------------------------------------------
// Phase 3 (#qnodemerge3): recursive AST-node keyed reconciliation.
//
// The Phase 1/2 layers reconcile a document into top-level nodes (components +
// interstitials) and run the leaf text `merge` on each whole component. Phase 3
// drills the *same* keyed reconciliation one level deeper, *inside* a component
// whose body is a sequence of keyed children:
//   - `queue`/`backlog`/`review`/`done`: each `- …` list item is a child, keyed
//     by its durable `#id` (the strike paths' identity) or normalized text.
//   - `exchange`: each `### Re:` response block is a child, keyed by its heading.
// Children are matched by key (React-VDOM style): a key present on both sides
// reconciles against its own base child via the leaf `merge`; a key on only one
// side is a pure insert (kept) or delete (honored only on a clean
// delete-vs-unchanged, never for committed `exchange` blocks). Two edits that
// touch different keyed children therefore can never contend, and an in-progress
// edit to one queue item cannot stall or drift another.
// ---------------------------------------------------------------------------

/// Reserved key for the leading text inside a component body before its first
/// keyed child (e.g. the blank line / preamble before the first list item or
/// `### Re:` block). Matched positionally-by-key like any other child.
pub(crate) const PREAMBLE_KEY: &str = "\u{0}::preamble";

/// True for component kinds whose body is a markdown list of keyed items
/// (`queue`/`backlog`/`review`/`done`), reconciled per item in Phase 3.
pub(crate) fn is_list_component(name: &str) -> bool {
    matches!(name, "queue" | "backlog" | "review" | "done")
}

/// True for component kinds whose body is split into keyed list items for the
/// three-way merge: the lifecycle-governed lists ([`is_list_component`]) plus
/// the operator `agent:todo` checklist.
///
/// `agent:todo` is keyed but NOT lifecycle-governed: a matched item whose text
/// differs is leaf-merged, and a delete is honored only against an unchanged
/// base. Before `todo` was keyed it fell through to the flat character merge
/// over a synthetic base, and an edit both sides made to the same checklist
/// line (an operator rewording a todo while the agent's `patch:todo` carried
/// the same rewording) was inserted twice — the duplicated
/// `- [ ] Decide provisional ...` line observed live on 2026-10-15.
pub(crate) fn is_keyed_item_component(name: &str) -> bool {
    is_list_component(name) || name == "todo"
}

/// One keyed child within a component body. `text` is the exact source slice so
/// that `children.iter().map(|c| &c.text).collect::<String>() == body` (lossless
/// segmentation); `key` is the child's durable identity within the component.
pub(crate) struct KeyedChild {
    pub(crate) key: String,
    pub(crate) text: String,
}

/// One list row of a keyed component, in document order.
///
/// `text` is the exact source slice of that row (including its trailing
/// newline and any continuation lines). `key` is the identity
/// [`split_list_children`] gives the merge, so a generated response row is
/// scoped to the row it hangs under (`#responsewrapperlossrootcause`) and a
/// caller can see a row the rebase dropped inside a component that otherwise
/// survived (`#rebasedroppedrowswarning`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyedComponentRow {
    pub key: String,
    pub text: String,
}

/// List rows of a keyed component body (`queue`, `backlog`, `review`, `done`,
/// `todo`). `None` when `component` is not keyed per item, or the body has no
/// list row (the caller then has nothing to compare). The preamble before the
/// first row is not a row.
pub fn keyed_component_rows(component: &str, body: &str) -> Option<Vec<KeyedComponentRow>> {
    if !is_keyed_item_component(component) {
        return None;
    }
    let children = split_list_children(body)?;
    Some(
        children
            .into_iter()
            .filter(|child| child.key != PREAMBLE_KEY)
            .map(|child| KeyedComponentRow {
                key: child.key,
                text: child.text,
            })
            .collect(),
    )
}

/// First `[#id]` token in `s` (e.g. `do [#qnodemerge3]` → `qnodemerge3`), the
/// durable identity the queue/backlog strike paths key off. `None` for a
/// free-text child with no id.
fn first_hash_id(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i + 1 < bytes.len() {
        // `[` and `#` are ASCII, so byte indexing stays on char boundaries.
        if bytes[i] == b'[' && bytes[i + 1] == b'#' {
            let rest = &s[i + 2..];
            if let Some(close) = rest.find(']') {
                let id = &rest[..close];
                if !id.is_empty()
                    && id
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
                {
                    return Some(id.to_string());
                }
            }
        }
        i += 1;
    }
    None
}

/// Normalize a list item's identity line for free-text keying: drop the list
/// marker, checkbox, strike markers, and pin glyphs, and collapse whitespace, so
/// a struck/edited item still keys to the same child.
fn normalize_item_text(item: &str) -> String {
    let first = item.lines().next().unwrap_or("").trim();
    let mut s = first.strip_prefix("- ").unwrap_or(first).trim_start();
    // The active queue head is rendered as a nested Markdown heading
    // (`- ### …`). The heading token is binary navigation projection, not
    // authored work identity, so a live pre-heading editor cut and its
    // projected copy must key to the same row.
    if let Some(rest) = s.strip_prefix("###")
        && rest.chars().next().is_some_and(char::is_whitespace)
    {
        s = rest.trim_start();
    }
    for cb in ["[ ]", "[x]", "[X]", "[/]"] {
        if let Some(r) = s.strip_prefix(cb) {
            s = r.trim_start();
            break;
        }
    }
    // Drop strike wrappers, then strip the FULL leading lifecycle/pin marker set
    // (`:pushpin:`/`📌`/`📍`/`🚧`/`⏭️` + word forms) via the single shared
    // stripper. Keying only on `:pushpin:`/`📌` used to leave the new emoji
    // markers on the identity line, so an agent's `🚧 <free text>` copy and the
    // operator's bare `<free text>` line got DIFFERENT keys — the base-delete
    // guard never matched them and a plainly-deleted free-text queue line was
    // resurrected (`#qdedup-directive-twin` free-text variant).
    let unstruck = s.replace("~~", "");
    agent_doc_element_queue::strip_priority_markers(&unstruck)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Identity of an inbound attributed queue head (`#queueinbound`):
/// `- [from:<source>( key=<key>)?] <text>`, as written by `agent-doc queue add`.
///
/// Such a head is its own queue line, deduped by `source` + `key` (or by its
/// exact text when unkeyed). Its free text routinely names the tracked-work id
/// it hands over (`[from:actionable-review key=stggrafanaowner] do
/// [#stggrafanaowner]`), so keying it by that first `[#id]` would give it the
/// SAME identity as the operator's own `do [#stggrafanaowner]` line. Every
/// keyed merge (deferred-write composition, retained-target rebase, editor-cut
/// rebase) then treats two different queue lines as one cell: the inbound head
/// is dropped by the cell conflict policy, or its bytes are spliced into the
/// operator's line (`- do - [from:...] do [#stggrafanaowner]`,
/// `#fpeseverityparse`). Keying by the attribution tag keeps it distinct from
/// any operator line and stable across strike / progress markers.
fn inbound_head_key(item: &str) -> Option<String> {
    let normalized = normalize_item_text(item);
    let rest = normalized.strip_prefix("[from:")?;
    let tag = &rest[..rest.find(']')?];
    if tag.is_empty() || tag.contains(['#', '[']) {
        return None;
    }
    Some(match tag.split_once(" key=") {
        Some((source, key)) => format!("from:{source}:key={key}"),
        None => format!("txt:{normalized}"),
    })
}

/// Identity of a follow-up row (`#losefollowrows`):
/// `[#<origin>] follow-up: <item> [#q-…]`.
///
/// The leading `[#<origin>]` names the row it follows up, never this row
/// ([`agent_doc_element_queue::is_followup_reference_tail`]). Keying by it
/// gave the origin row and all its follow-ups one identity, so a merge whose
/// base held only the origin read each new follow-up as a second copy of the
/// origin and dropped it, and a marker change on the origin read as an
/// operator edit of the follow-up. The row keys by its own generated id, else
/// by its text. The id-less form is not a `txt:` key: that prefix means
/// operator-typed text, which wins its insertion gap over an agent row.
///
/// A checkbox row (`- [ ] [#id] follow-up: …`) is a tracked item whose
/// `[#id]` is its own, so it is not a follow-up row.
fn followup_row_key(item: &str) -> Option<String> {
    let first = item.lines().next().unwrap_or("").trim();
    let body = first.strip_prefix("- ").unwrap_or(first).trim_start();
    if ["[ ]", "[x]", "[X]", "[/]"]
        .iter()
        .any(|checkbox| body.starts_with(checkbox))
    {
        return None;
    }
    let normalized = normalize_item_text(item);
    let work = agent_doc_element_queue::strip_attempt_projection_prefix(&normalized);
    agent_doc_element_queue::followup_origin_reference(work)?;
    Some(
        match agent_doc_element_queue::struck_generated_prompt_id(first)
            .map(str::to_ascii_lowercase)
            .or_else(|| agent_doc_element_queue::generated_queue_prompt_id(work))
        {
            Some(id) => format!("id:{id}"),
            None => format!(
                "followup:{}",
                agent_doc_element_queue::strip_queue_report_state_annotation(work)
            ),
        },
    )
}

/// Durable key for a list item: an inbound head's attribution tag (see
/// [`inbound_head_key`]), else a follow-up row's own identity (see
/// [`followup_row_key`]), else its `#id` when present (stable across strike /
/// text edits), else its normalized text.
fn list_item_key(item: &str) -> String {
    if let Some(key) = inbound_head_key(item).or_else(|| followup_row_key(item)) {
        return key;
    }
    match first_hash_id(item) {
        Some(id) => format!("id:{id}"),
        None => format!("txt:{}", normalize_item_text(item)),
    }
}

/// The pre-projection identity of a row whose binary-generated trailing q-id
/// promoted its merge key from free text to `id:q-…`.
///
/// Queue admission may add the durable id concurrently with an editor cut. The
/// id-bearing row and its pre-admission copy are the same row for that merge;
/// treating them as two keys duplicates the generated row and can weave the
/// stale copy ahead of operator-owned nested children.
pub(crate) fn generated_id_promotion_alias(item: &str) -> Option<String> {
    let stripped = agent_doc_element_queue::strip_generated_queue_prompt_id_annotation(item);
    (stripped != item).then(|| list_item_key(&stripped))
}

/// `#struckidtrail`: whether a row already carries a generated `[#q-…]` id,
/// either as the trailing annotation or at the end of its strike
/// (`~~work [#q-…]~~`). A struck row is the admitted row completed, not a
/// pre-admission copy, so no merge may treat it as missing its id.
pub(crate) fn carries_generated_id(item: &str) -> bool {
    generated_id_promotion_alias(item).is_some()
        || agent_doc_element_queue::struck_generated_prompt_id(item).is_some()
}

/// A binary-admitted q-id row and the live editor continuation of that row are
/// one occurrence even when the operator appended text after admission took
/// its cut. This relation is deliberately narrow: one side must carry a
/// generated q-id, the other must not, and their normalized work must be a
/// progressive suffix edit rather than merely similar prose. The suffix may
/// continue the last word (`off` / `offline`, at least three characters of
/// that word) as well as start at whitespace or punctuation.
pub(crate) fn generated_id_progressive_revision(promoted: &str, live: &str) -> bool {
    if generated_id_promotion_alias(promoted).is_none() || carries_generated_id(live) {
        return false;
    }
    let promoted = agent_doc_element_queue::strip_generated_queue_prompt_id_annotation(promoted);
    let promoted = normalize_item_text(&promoted);
    let live = normalize_item_text(live);
    let (short, long) = if promoted.len() <= live.len() {
        (promoted.as_str(), live.as_str())
    } else {
        (live.as_str(), promoted.as_str())
    };
    short.len() >= 24
        && long.strip_prefix(short).is_some_and(|suffix| {
            suffix.is_empty()
                || suffix.chars().next().is_some_and(|ch| {
                    ch.is_whitespace()
                        || ch.is_ascii_punctuation()
                        || cut_continues_word(short, suffix)
                })
        })
}

fn align_generated_id_promotions(base: &[KeyedChild], side: &mut [KeyedChild]) {
    let identity = |child: &KeyedChild| {
        generated_id_promotion_alias(&child.text).unwrap_or_else(|| child.key.clone())
    };
    let mut base_by_alias = std::collections::HashMap::<String, Vec<&str>>::new();
    for child in base {
        base_by_alias
            .entry(identity(child))
            .or_default()
            .push(child.key.as_str());
    }
    let mut side_alias_counts = std::collections::HashMap::<String, usize>::new();
    for child in side.iter() {
        *side_alias_counts.entry(identity(child)).or_default() += 1;
    }
    for child in side {
        let alias = identity(child);
        let Some(base_keys) = base_by_alias.get(&alias) else {
            continue;
        };
        if base_keys.len() == 1
            && side_alias_counts.get(&alias) == Some(&1)
            && (generated_id_promotion_alias(&child.text).is_some()
                || base.iter().any(|base_child| {
                    base_child.key == base_keys[0]
                        && generated_id_promotion_alias(&base_child.text).is_some()
                }))
        {
            child.key = base_keys[0].to_string();
        }
    }
}

/// Character-diff floor for a mid-clause reword of an in-flight q-id admission.
///
/// The same floor queue-head edit pairing uses: at or above it, the live row is
/// steering of the admitted row; below it, the replacement is new work.
const ADMISSION_STEERING_SIMILARITY: f32 = 0.5;

/// Work-text length floor for a non-prefix steering match. Strict prefix
/// continuation keeps the floor inside [`generated_id_progressive_revision`].
const ADMISSION_STEERING_MIN_CHARS: usize = 24;

/// Largest work text a steering character ratio may see.
///
/// Same bound as queue-head edit pairing: containment and prefix continuation
/// already matched, and a multi-kilobyte character Myers pinned the controller
/// background tick (`#idedeferredspin`). A longer rewrite is new work.
const ADMISSION_STEERING_MAX_BYTES: usize = 2048;

fn is_free_text_row_key(key: &str) -> bool {
    key.starts_with("txt:") || key.contains(":txt:")
}

fn generated_row_qid(text: &str) -> Option<String> {
    agent_doc_element_queue::queue_prompt_stable_id(text).filter(|id| id.starts_with("q-"))
}

/// Queue work used to compare an admitted row with the live editor cut.
pub(crate) fn admitted_queue_work(text: &str) -> String {
    normalize_item_text(&agent_doc_element_queue::strip_generated_queue_prompt_id_annotation(text))
}

/// A live free-text row is a steering edit of an in-flight q-id admission when
/// the work texts are long enough and either contain one another or their
/// character-diff ratio reaches [`ADMISSION_STEERING_SIMILARITY`].
///
/// A work text longer than [`ADMISSION_STEERING_MAX_BYTES`] is not a clause-level
/// steering edit. Strict prefix continuation stays on
/// [`generated_id_progressive_revision`].
pub(crate) fn generated_id_steering_revision(promoted: &str, live: &str) -> bool {
    if generated_id_promotion_alias(promoted).is_none()
        || carries_generated_id(live)
        || generated_id_progressive_revision(promoted, live)
    {
        return false;
    }
    let promoted_work = admitted_queue_work(promoted);
    let live_work = admitted_queue_work(live);
    if promoted_work.chars().count() < ADMISSION_STEERING_MIN_CHARS
        || live_work.chars().count() < ADMISSION_STEERING_MIN_CHARS
    {
        return false;
    }
    if live_work.contains(promoted_work.as_str()) || promoted_work.contains(live_work.as_str()) {
        return true;
    }
    if promoted_work.len() > ADMISSION_STEERING_MAX_BYTES
        || live_work.len() > ADMISSION_STEERING_MAX_BYTES
    {
        return false;
    }
    similar::TextDiff::from_chars(promoted_work.as_str(), live_work.as_str()).ratio()
        >= ADMISSION_STEERING_SIMILARITY
}

/// One in-flight q-id admission aligned onto the operator's steering edit, plus
/// agent-only copies that must not be reinserted.
pub(crate) struct AdmissionSteeringPlan {
    /// `(theirs_index, ours_key)`. The live row adopts the admitted row's key.
    pub align_theirs: Vec<(usize, String)>,
    /// Ours indexes that are stale copies of a row the operator's cut kept.
    pub drop_ours: Vec<usize>,
}

/// `#editsteer`: prepare projected `[#q-…]` onto an earlier spelling while the
/// operator rewrote that same row. A unique same-gap steering edit becomes that
/// admission. A low-similarity replacement of a base row does not take the
/// q-id, and the removed spelling is not put back. Two settled rows, two live
/// candidates, and a row the operator still has beside a new sibling stay
/// distinct.
pub(crate) fn admission_steering_plan(
    base: &[(String, String)],
    ours: &[(String, String)],
    theirs: &[(String, String)],
) -> AdmissionSteeringPlan {
    let base_keys: std::collections::HashSet<&str> =
        base.iter().map(|(key, _)| key.as_str()).collect();
    let ours_keys: std::collections::HashSet<&str> =
        ours.iter().map(|(key, _)| key.as_str()).collect();
    let theirs_keys: std::collections::HashSet<&str> =
        theirs.iter().map(|(key, _)| key.as_str()).collect();
    let base_qids: std::collections::HashSet<String> = base
        .iter()
        .filter_map(|(_, text)| generated_row_qid(text))
        .collect();
    let shared_anchors: std::collections::HashSet<&str> = ours_keys
        .intersection(&theirs_keys)
        .copied()
        .filter(|key| !is_free_text_row_key(key) || base_keys.contains(key))
        .collect();
    let gap = |rows: &[(String, String)], index: usize| {
        let before = rows[..index]
            .iter()
            .rev()
            .find(|(key, _)| shared_anchors.contains(key.as_str()))
            .map(|(key, _)| key.clone());
        let after = rows[index + 1..]
            .iter()
            .find(|(key, _)| shared_anchors.contains(key.as_str()))
            .map(|(key, _)| key.clone());
        (before, after)
    };
    let operator_has_work = |work: &str| {
        theirs
            .iter()
            .any(|(_, text)| admitted_queue_work(text) == work)
    };

    let mut pairs = Vec::new();
    for (ours_index, (ours_key, promoted)) in ours.iter().enumerate() {
        if generated_id_promotion_alias(promoted).is_none() {
            continue;
        }
        if generated_row_qid(promoted).is_some_and(|qid| base_qids.contains(&qid)) {
            continue;
        }
        if theirs_keys.contains(ours_key.as_str())
            || operator_has_work(&admitted_queue_work(promoted))
        {
            continue;
        }
        let ours_gap = gap(ours, ours_index);
        let matches = theirs
            .iter()
            .enumerate()
            .filter(|(theirs_index, (live_key, live))| {
                if !is_free_text_row_key(live_key) || carries_generated_id(live) {
                    return false;
                }
                if gap(theirs, *theirs_index) != ours_gap {
                    return false;
                }
                // Two rows already in the base are settled. Deleting one is an
                // ordinary operator delete, not a fresh steering alignment.
                if base_keys.contains(live_key.as_str()) && base_keys.contains(ours_key.as_str()) {
                    return false;
                }
                generated_id_steering_revision(promoted, live)
            })
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        if let [theirs_index] = matches.as_slice() {
            pairs.push((ours_index, *theirs_index));
        }
    }
    let mut live_counts = std::collections::HashMap::<usize, usize>::new();
    for (_, theirs_index) in &pairs {
        *live_counts.entry(*theirs_index).or_default() += 1;
    }
    let mut align_theirs = Vec::new();
    let mut aligned_ours = std::collections::HashSet::new();
    for (ours_index, theirs_index) in pairs {
        if live_counts.get(&theirs_index) != Some(&1) {
            continue;
        }
        align_theirs.push((theirs_index, ours[ours_index].0.clone()));
        aligned_ours.insert(ours_index);
    }

    let mut effective_theirs_keys: Vec<&str> = theirs.iter().map(|(key, _)| key.as_str()).collect();
    for (theirs_index, key) in &align_theirs {
        effective_theirs_keys[*theirs_index] = key.as_str();
    }
    let effective_theirs_set: std::collections::HashSet<&str> =
        effective_theirs_keys.iter().copied().collect();

    let mut drop_ours = Vec::new();
    for (ours_index, (ours_key, text)) in ours.iter().enumerate() {
        if aligned_ours.contains(&ours_index)
            || effective_theirs_set.contains(ours_key.as_str())
            || base_keys.contains(ours_key.as_str())
        {
            continue;
        }
        let work = admitted_queue_work(text);
        let ours_gap = gap(ours, ours_index);
        if generated_id_promotion_alias(text).is_some() {
            if generated_row_qid(text).is_some_and(|qid| base_qids.contains(&qid))
                || operator_has_work(&work)
            {
                continue;
            }
            let base_matches = base
                .iter()
                .filter(|(_, base_text)| admitted_queue_work(base_text) == work)
                .count();
            if base_matches != 1 {
                continue;
            }
            let new_live = theirs
                .iter()
                .enumerate()
                .filter(|(theirs_index, (key, _))| {
                    is_free_text_row_key(key)
                        && !base_keys.contains(key.as_str())
                        && gap(theirs, *theirs_index) == ours_gap
                })
                .count();
            // Zero new rows: the operator deleted the admitted spelling.
            // One new row that did not align: it is below the steering floor.
            // Two or more: ambiguous siblings stay, including this admission.
            if new_live <= 1 {
                drop_ours.push(ours_index);
            }
            continue;
        }
        if !is_free_text_row_key(ours_key) {
            continue;
        }
        let kept_same_work = theirs.iter().enumerate().any(|(theirs_index, (_, live))| {
            gap(theirs, theirs_index) == ours_gap && admitted_queue_work(live) == work
        });
        if kept_same_work {
            drop_ours.push(ours_index);
        }
    }
    AdmissionSteeringPlan {
        align_theirs,
        drop_ours,
    }
}

/// When several live rows continue one admitted row, drop an unsettled typing
/// fragment so the longer spelling is the one candidate.
///
/// A shorter work that is absent from `base_works` and is a strict prefix of
/// another candidate, including a cut inside a word, is the stale snapshot of
/// that candidate (`#qidtypingcontinuation`, GH #465). A spelling already in
/// the base stays, and two candidates that are not a prefix pair stay
/// ambiguous. The result is that one survivor, or `None`.
pub(crate) fn sole_unsettled_prefix_continuation(
    matches: &[usize],
    work_at: impl Fn(usize) -> String,
    base_works: &[String],
) -> Option<usize> {
    let works = matches
        .iter()
        .copied()
        .map(|index| (index, work_at(index)))
        .collect::<Vec<_>>();
    let kept = works
        .iter()
        .filter(|(index, work)| {
            let unsettled_fragment = !base_works.iter().any(|base| base == work)
                && works
                    .iter()
                    .any(|(other, longer)| *other != *index && strict_typed_prefix(work, longer));
            !unsettled_fragment
        })
        .map(|(index, _)| *index)
        .collect::<Vec<_>>();
    match kept.as_slice() {
        [index] => Some(*index),
        _ => None,
    }
}

/// Align the unique live/operator continuation of a newly q-id-admitted row.
/// Both rows must occupy the same stable-anchor gap; ambiguous repeats remain
/// separate rather than risking deletion of authored work.
fn align_generated_id_progressive_revisions(
    base: &[KeyedChild],
    ours: &[KeyedChild],
    theirs: &mut [KeyedChild],
) -> std::collections::HashSet<String> {
    let base_works = base
        .iter()
        .map(|child| admitted_queue_work(&child.text))
        .collect::<Vec<_>>();
    let ours_keys = ours
        .iter()
        .map(|child| child.key.as_str())
        .collect::<std::collections::HashSet<_>>();
    let theirs_keys = theirs
        .iter()
        .map(|child| child.key.as_str())
        .collect::<std::collections::HashSet<_>>();
    let shared_anchors = ours_keys
        .intersection(&theirs_keys)
        .copied()
        .collect::<std::collections::HashSet<_>>();

    let mut candidate_pairs = Vec::new();
    for (ours_index, promoted) in ours.iter().enumerate() {
        if generated_id_promotion_alias(&promoted.text).is_none() {
            continue;
        }
        let ours_gap = child_anchor_gap(ours, ours_index, &shared_anchors);
        let matches = theirs
            .iter()
            .enumerate()
            .filter(|(theirs_index, live)| {
                child_anchor_gap(theirs, *theirs_index, &shared_anchors) == ours_gap
                    && generated_id_progressive_revision(&promoted.text, &live.text)
            })
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        let Some(theirs_index) = sole_unsettled_prefix_continuation(
            &matches,
            |index| admitted_queue_work(&theirs[index].text),
            &base_works,
        ) else {
            continue;
        };
        candidate_pairs.push((ours_index, theirs_index));
    }
    let mut live_counts = std::collections::HashMap::<usize, usize>::new();
    for (_, theirs_index) in &candidate_pairs {
        *live_counts.entry(*theirs_index).or_default() += 1;
    }
    let mut aligned = std::collections::HashSet::new();
    for (ours_index, theirs_index) in candidate_pairs {
        if live_counts.get(&theirs_index) != Some(&1) {
            continue;
        }
        let key = ours[ours_index].key.clone();
        theirs[theirs_index].key = key.clone();
        aligned.insert(key);
    }
    aligned
}

/// Keep the live operator spelling while retaining the generated correlation
/// id (and active-head heading) from the admitted projection.
pub(crate) fn project_generated_id_onto_live(promoted: &str, live: &str) -> String {
    agent_doc_element_queue::repair_generated_id_before_list_marker(
        &project_generated_id_onto_live_unrepaired(promoted, live),
    )
    .into_owned()
}

fn project_generated_id_onto_live_unrepaired(promoted: &str, live: &str) -> String {
    let Some(id) = agent_doc_element_queue::queue_prompt_stable_id(promoted) else {
        return live.to_string();
    };
    if agent_doc_element_queue::queue_prompt_stable_id(live).is_some()
        || agent_doc_element_queue::struck_generated_prompt_id(live).is_some()
    {
        return live.to_string();
    }
    // A prefix continuation already carries its own marker. A mid-clause
    // steering edit is the pre-admission line, so the admission's lifecycle
    // marker has to move onto the operator's words with the q-id.
    // `#promptseen`: `👀` is the interval before that emit. When it is the
    // live row's lifecycle and the admitted row carries `📥`, this path
    // replaces only that lifecycle token for an identical spelling and for a
    // steering reword. Pins and operator-action projection stay. `🚧`, `🟡`,
    // and `☑️` stay. A top-level head keeps its `### ` ahead of the glyph
    // (`- ### 📥 <words>`).
    let live_owned = if live_projection_is_seen(live) && promoted_projection_is_pending(promoted) {
        replace_first_line_lifecycle_projection(
            live,
            agent_doc_document::queue_projection::QueueLifecycleMarker::Pending,
        )
    } else if !generated_id_progressive_revision(promoted, live)
        && let Some(projection) = attempt_projection_tokens(promoted)
    {
        paint_attempt_projection(live, &projection)
    } else {
        live.to_string()
    };
    let live = live_owned.as_str();
    let (live_head, tail) = live
        .split_once('\n')
        .map_or((live, None), |(head, tail)| (head, Some(tail)));
    let mut projected_head = live_head.to_string();
    let promoted_head = promoted.lines().next().unwrap_or("").trim_start();
    if promoted_head.starts_with("- ### ") {
        let indent = projected_head.len() - projected_head.trim_start().len();
        if projected_head[indent..].starts_with("- ")
            && !projected_head[indent..].starts_with("- ### ")
        {
            projected_head.insert_str(indent + 2, "### ");
        }
    }
    // An empty head has no work line to annotate. Emitting ` [#q-id]` here is
    // concatenated onto the next list child (` [#q-id]- …`) when this cell has
    // no trailing newline.
    if projected_head.trim().is_empty() {
        return live.to_string();
    }
    let without_report =
        agent_doc_element_queue::strip_queue_report_state_annotation(&projected_head);
    // `#struckidtrail`: never append after a closing `~~`. On a struck head
    // the id goes inside the strike, where every strike writer keeps it.
    let insert_at = match without_report.trim_end().strip_suffix("~~") {
        Some(inner) if inner.contains("~~") => inner.trim_end().len(),
        _ => without_report.len(),
    };
    projected_head.insert_str(insert_at, &format!(" [#{id}]"));
    match tail {
        Some(tail) => format!("{projected_head}\n{tail}"),
        None => projected_head,
    }
}

/// Durable key for an `### Re:` exchange block: its heading line minus the
/// binary-owned ` (HEAD)` annotation and compact `[#r-…]` lookup id.
///
/// `#responseblockmovedtail`: the queue backlink adds the lookup id to a heading
/// that is already in the document. Keying on the literal line made the annotated
/// and plain headings two children, so a rebase over a live cut kept both copies
/// of the response (agent-doc-bugs.md, 2026-11-05 19:31 EST, cycle-1793925083277).
fn exchange_heading_key(block: &str) -> String {
    response_heading_without_binary_annotations(block.lines().next().unwrap_or(""))
}

/// When two exchange blocks are the same response and differ only by the
/// compact `[#r-…]` heading id, keep the block that carries the id.
///
/// A both-sides insert (the editor already has the plain heading, the agent
/// cut has the lookup id) otherwise leaf-merges two full insertions from an
/// empty base and can drop the id (`#responseidemit`).
fn exchange_block_with_lookup_id(ours: &str, theirs: &str) -> Option<String> {
    if without_response_heading_ids(ours) != without_response_heading_ids(theirs) {
        return None;
    }
    let ours_id = first_response_heading_id(ours);
    let theirs_id = first_response_heading_id(theirs);
    match (ours_id, theirs_id) {
        (Some(_), None) => Some(ours.to_string()),
        (None, Some(_)) => Some(theirs.to_string()),
        (Some(ours_id), Some(theirs_id)) if ours_id == theirs_id => Some(ours.to_string()),
        _ => None,
    }
}

fn without_response_heading_ids(text: &str) -> String {
    text.split_inclusive('\n')
        .map(|line| {
            let content_end = line.trim_end_matches(['\n', '\r']).len();
            let ending = &line[content_end..];
            let body = &line[..content_end];
            if agent_doc_markdown_ast::exchange_tree::response_id_from_heading(body.trim())
                .is_some()
            {
                format!(
                    "{}{ending}",
                    agent_doc_markdown_ast::exchange_tree::strip_response_id_from_heading(body)
                )
            } else {
                line.to_string()
            }
        })
        .collect()
}

fn first_response_heading_id(text: &str) -> Option<String> {
    text.lines().find_map(|line| {
        agent_doc_markdown_ast::exchange_tree::response_id_from_heading(line.trim())
            .map(str::to_string)
    })
}

fn response_heading_without_binary_annotations(line: &str) -> String {
    let heading = line.trim();
    let heading = heading
        .strip_suffix(" (HEAD)")
        .unwrap_or(heading)
        .trim_end();
    agent_doc_markdown_ast::exchange_tree::strip_response_id_from_heading(heading)
        .trim_end()
        .to_string()
}

/// Split a markdown-list component body into keyed children, one per `- …` item
/// (continuation lines attach to the preceding item; leading text becomes a
/// [`PREAMBLE_KEY`] child). Returns `None` when the body has no list item, so
/// the caller falls back to the flat whole-component merge.
pub(crate) fn split_list_children(body: &str) -> Option<Vec<KeyedChild>> {
    let mut starts = Vec::new();
    let mut pos = 0usize;
    for line in body.split_inclusive('\n') {
        let trimmed = line.trim_start();
        if trimmed.starts_with("- ") || trimmed.trim_end() == "-" {
            starts.push(pos);
        }
        pos += line.len();
    }
    if starts.is_empty() {
        return None;
    }
    let mut children = segment_by_starts(body, &starts, list_item_key);
    rekey_generated_response_children(body, &mut children);
    Some(children)
}

/// `#responsewrapperlossrootcause`: give each binary-generated response row an
/// identity scoped to the row it hangs under.
///
/// Every list line, at any depth, is its own merge child, and
/// [`list_item_key`] reads a row's first `[#id]` or else its text. That is
/// the right identity for a queue item and the wrong one for a generated row.
/// One response closing several rows renders the same `**Response [#r-…]**`,
/// `**Timestamp:**` and `**Closed by:**` under each of them, every completed
/// tree says `**State:** Complete.`, and a `**Guidance:**` row that names an
/// open parent takes that parent's `[#id]` as its key. These are occurrences
/// of one key, so a merge read an agent-added tree as a replayed duplicate the
/// operator had omitted and dropped it row by row. Only a row with unique text
/// survived: on 2026-11-05 the live document kept `**Summary:**` and lost the
/// five rows around it.
///
/// The enclosing row's key plus the row's own label is stable across both
/// sides and across a re-rendered value. Operator text beneath a generated
/// choice or action is outside the generated ranges and keeps its own key.
///
/// `#waitingonyoukeys`: the same holds for every other binary-rendered tree
/// in a list component. A Waiting-on-you packet renders `**Response:**` and
/// `**Action:**` rows that quote the item's source text, so they carried its
/// `[#id]` (and the operator's `do [#id]` head carries the same one), and
/// every packet renders the same `**Question:**`/`**Next actions:**` rows. A
/// worker hand-back copied onto a row (`**What changed:** <!--
/// agent-doc:response-detail -->` and its sections) repeats under every
/// response, Status rows repeat their labels, and two review prompt blockers
/// can carry identical `**Complete by:**`/`**Evidence:**` rows. Each repeat
/// was a duplicate merge key, so the keyed reconcile declined for every cut
/// of tasks/agent-doc/agent-doc-bugs.md (2026-11-21 08:06Z and 08:16Z) and
/// the whole queue fell to the line-diff merge. Those rows now key under the
/// row they hang under too, and a repeated label inside one scope keys by
/// its rendered text (then by occurrence), so generated rows never collide
/// with each other or with operator rows.
fn rekey_generated_response_children(body: &str, children: &mut [KeyedChild]) {
    let mut generated = agent_doc_markdown_ast::overlay::response_row_child_ranges(body);
    generated.extend(agent_doc_markdown_ast::overlay::response_details_child_ranges(body));
    let lines: Vec<&str> = body.split_inclusive('\n').collect();
    let mut line_at = std::collections::HashMap::<usize, usize>::new();
    let mut line_offset = 0usize;
    for (index, line) in lines.iter().enumerate() {
        line_at.insert(line_offset, index);
        line_offset += line.len();
    }
    let mut enclosing: Vec<(usize, String)> = Vec::new();
    let mut seen_generated = std::collections::HashSet::<String>::new();
    let mut offset = 0usize;
    for child in children.iter_mut() {
        let start = offset;
        offset += child.text.len();
        if child.key == PREAMBLE_KEY {
            continue;
        }
        let indent = child.text.len() - child.text.trim_start_matches([' ', '\t']).len();
        while enclosing.last().is_some_and(|(open, _)| *open >= indent) {
            enclosing.pop();
        }
        let scope = enclosing.last().map_or("", |(_, key)| key.as_str());
        let label = if generated
            .iter()
            .any(|(range_start, range_end)| (*range_start..*range_end).contains(&start))
        {
            Some(generated_row_label(&child.text).to_string())
        } else {
            line_at
                .get(&start)
                .and_then(|&index| generated_tree_row_label(&lines, index, indent, scope))
        };
        if let Some(label) = label {
            let mut key = format!("gen:{scope}:{label}");
            if seen_generated.contains(&key) {
                // A label repeated in one scope (two `**Action:**` rows under
                // one `**Next actions:**`) keys by its rendered row, then by
                // occurrence for byte-identical repeats.
                let row = normalize_item_text(&child.text);
                let by_text = format!("{key}:{row}");
                key = by_text.clone();
                let mut ordinal = 2usize;
                while seen_generated.contains(&key) {
                    key = format!("{by_text}~{ordinal}");
                    ordinal += 1;
                }
            }
            seen_generated.insert(key.clone());
            child.key = key;
        } else if !scope.is_empty()
            && agent_doc_markdown_ast::tree_status_row::status_query_line_kind(
                child.text.lines().next().unwrap_or(""),
            )
            .is_some()
        {
            // A `status?` query typed under several rows is one query per row,
            // and the Status tree answering it hangs under it.
            child.key = format!("{}@{scope}", child.key);
        }
        enclosing.push((indent, child.key.clone()));
    }
}

/// `#waitingonyoukeys`: the scoped label of a binary-rendered row outside the
/// response ranges, or `None` for an ordinary row. `lines` is the component
/// body split inclusively, `index` the row's first line, and `scope` the key of
/// the row it hangs under.
///
/// - the head of a Waiting-on-you item (`<!-- agent-doc:waiting-item -->`) keys
///   by its `[#id]` or its text without the binary `⟦…⟧` counts, so a
///   re-counted head stays one row and never shares the operator's `do [#id]`
///   identity;
/// - a packet reply row (`**Next:**`, `**Response:**`, `**Action:**`, … ending
///   in the reply glyph, under a packet row) keys by its label;
/// - a Status row, and a generated response-structure row (`**Summary:** …`,
///   `**What changed:** <!-- agent-doc:response-detail -->`, and the detail
///   rows beneath it) key by their label or row;
/// - a `**Complete by:**`/`**Prompt:**`/`**Evidence:**` field directly under a
///   `[#prompt-blocker-…]` review head keys by its label.
fn generated_tree_row_label(
    lines: &[&str],
    index: usize,
    indent: usize,
    scope: &str,
) -> Option<String> {
    use agent_doc_markdown_ast::{overlay, reply_row, tree_status_row};
    let line = lines.get(index)?;
    if line.contains(reply_row::WAITING_ITEM_MARKER) {
        let head = line.replace(reply_row::WAITING_ITEM_MARKER, "");
        return Some(match first_hash_id(&without_binary_counts(&head)) {
            Some(id) => format!("wait:id:{id}"),
            None => format!(
                "wait:txt:{}",
                normalize_item_text(agent_doc_element_queue::strip_attempt_projection_prefix(
                    &without_binary_counts(&head)
                ))
            ),
        });
    }
    if reply_row::is_agent_doc_reply_row_at(lines, index)
        || tree_status_row::is_tree_status_row_at(lines, index)
        || overlay::generated_response_structure_row_end(lines, index, indent).is_some()
    {
        return Some(generated_row_label(line).to_string());
    }
    let blocker_field = scope.starts_with("id:prompt-blocker-")
        && ["**Complete by:**", "**Prompt:**", "**Evidence:**"]
            .iter()
            .any(|label| {
                line.trim_start()
                    .trim_start_matches("- ")
                    .starts_with(label)
            });
    blocker_field.then(|| generated_row_label(line).to_string())
}

/// `text` without binary `⟦…⟧` status tokens (`⟦you: 1 · agent: 0 · done: 0⟧`).
fn without_binary_counts(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find('⟦') {
        out.push_str(&rest[..open]);
        match rest[open..].find('⟧') {
            Some(close) => rest = &rest[open + close + '⟧'.len_utf8()..],
            None => {
                rest = &rest[open..];
                break;
            }
        }
    }
    out.push_str(rest);
    out
}

/// A generated row's stable label: the bold lead of `**State:** Complete.`, or
/// the whole row when it has none. The value after the label is excluded so a
/// re-rendered timestamp, state or guidance updates the row in place. A strike
/// wrapper or lifecycle projection painted onto the row is not part of it.
fn generated_row_label(row: &str) -> &str {
    let line = row.lines().next().unwrap_or("").trim();
    let item = line.strip_prefix("- ").unwrap_or(line);
    let item = agent_doc_element_queue::strip_attempt_projection_prefix(item).trim_start();
    let item = item.strip_prefix("~~").unwrap_or(item);
    item.strip_prefix("**")
        .and_then(|rest| rest.split_once("**"))
        .map_or(item, |(label, _)| label)
}

/// Split an `exchange` component body into keyed children, one per `### Re:`
/// block (leading text becomes a [`PREAMBLE_KEY`] child). `None` when there is
/// no `### Re:` heading.
pub(crate) fn split_exchange_children(body: &str) -> Option<Vec<KeyedChild>> {
    let mut starts = Vec::new();
    let mut pos = 0usize;
    for line in body.split_inclusive('\n') {
        if line.trim_start().starts_with("### Re:") {
            starts.push(pos);
        }
        pos += line.len();
    }
    if starts.is_empty() {
        return None;
    }
    Some(segment_by_starts(body, &starts, exchange_heading_key))
}

/// A heading-less exchange body is one preamble node, not a reason to diff the
/// whole component as flat text.
fn split_exchange_or_preamble(body: &str) -> Vec<KeyedChild> {
    split_exchange_children(body).unwrap_or_else(|| {
        vec![KeyedChild {
            key: PREAMBLE_KEY.to_string(),
            text: body.to_string(),
        }]
    })
}

/// Repeated `### Re:` headings are still separate response nodes. The first
/// keeps the bare heading key so it matches a side that has that response
/// once. Later copies take an occurrence suffix, in document order, so the
/// nth copy lines up with the nth copy on the other side. Without this, one
/// repeated heading makes the exchange unsplittable and the merge Myers-diffs
/// the entire history (`agent-doc-bugs.md`, 565 responses, one heading × 90).
fn disambiguate_duplicate_exchange_keys(children: &mut [KeyedChild]) {
    let mut totals: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for child in children.iter() {
        if child.key == PREAMBLE_KEY {
            continue;
        }
        *totals.entry(child.key.clone()).or_insert(0) += 1;
    }
    let mut seen: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for child in children.iter_mut() {
        if totals.get(&child.key).copied().unwrap_or(0) <= 1 {
            continue;
        }
        let bare = child.key.clone();
        let occurrence = seen.entry(bare.clone()).or_insert(0);
        if *occurrence > 0 {
            child.key = format!("{bare}\u{0}{}", *occurrence);
        }
        *occurrence += 1;
    }
}

/// Build lossless keyed children from child-start byte offsets: a preamble child
/// for any leading text, then one child per `[start, next_start)` slice keyed by
/// `key_of`.
fn segment_by_starts(body: &str, starts: &[usize], key_of: fn(&str) -> String) -> Vec<KeyedChild> {
    let mut children = Vec::with_capacity(starts.len() + 1);
    if starts[0] > 0 {
        children.push(KeyedChild {
            key: PREAMBLE_KEY.to_string(),
            text: body[..starts[0]].to_string(),
        });
    }
    for (i, &s) in starts.iter().enumerate() {
        let e = starts.get(i + 1).copied().unwrap_or(body.len());
        let slice = &body[s..e];
        children.push(KeyedChild {
            key: key_of(slice),
            text: slice.to_string(),
        });
    }
    children
}

/// True when every child key is unique. Keyed reconciliation is only sound with
/// unique keys; a duplicate (e.g. two identical free-text queue items) makes the
/// caller fall back to the flat whole-component merge.
fn keys_unique(children: &[KeyedChild]) -> bool {
    let mut seen = std::collections::HashSet::new();
    children.iter().all(|c| seen.insert(c.key.as_str()))
}

/// Detect the ambiguous id-less queue-edit shape where the agent projection has
/// base-unbacked free-text children absent from the live/editor cut in the same
/// anchored insertion gap as a live base-unbacked child. The live child may be
/// editor-only (a progressive rewrite) or shared with ours (the operator deleted
/// one stale revision but retained another). Text-derived keys cannot distinguish
/// those revisions from independent additions. Queue text is operator-authored,
/// so the live/editor (`theirs`) run owns that gap; agent-authored durable work
/// must carry a `#id`.
fn operator_free_text_revision_gaps(
    base: &[KeyedChild],
    ours: &[KeyedChild],
    theirs: &[KeyedChild],
) -> std::collections::HashSet<(Option<String>, Option<String>)> {
    let ours_keys: std::collections::HashSet<&str> =
        ours.iter().map(|child| child.key.as_str()).collect();
    let theirs_keys: std::collections::HashSet<&str> =
        theirs.iter().map(|child| child.key.as_str()).collect();
    let base_keys: std::collections::HashSet<&str> =
        base.iter().map(|child| child.key.as_str()).collect();
    let shared_anchors: std::collections::HashSet<&str> = ours_keys
        .intersection(&theirs_keys)
        .copied()
        .filter(|key| !key.starts_with("txt:") || base_keys.contains(key))
        .collect();

    theirs
        .iter()
        .enumerate()
        .filter(|(_, child)| {
            child.key.starts_with("txt:") && !base_keys.contains(child.key.as_str())
        })
        .map(|(index, _)| child_anchor_gap(theirs, index, &shared_anchors))
        .collect()
}

fn child_anchor_gap(
    children: &[KeyedChild],
    index: usize,
    anchors: &std::collections::HashSet<&str>,
) -> (Option<String>, Option<String>) {
    let before = children[..index]
        .iter()
        .rev()
        .find(|child| anchors.contains(child.key.as_str()))
        .map(|child| child.key.clone());
    let after = children[index + 1..]
        .iter()
        .find(|child| anchors.contains(child.key.as_str()))
        .map(|child| child.key.clone());
    (before, after)
}

/// Whether queue reconciliation must apply the operator-authoritative id-less
/// revision rule. Exposed to the document-cell seam so both production merge
/// paths use the same policy owner instead of independently interpreting keys.
pub(crate) fn has_operator_free_text_queue_revision(
    base_body: Option<&str>,
    ours_body: &str,
    theirs_body: &str,
) -> bool {
    let Some(ours) = split_list_children(ours_body) else {
        return false;
    };
    let Some(theirs) = split_list_children(theirs_body) else {
        return false;
    };
    let base = base_body.and_then(split_list_children).unwrap_or_default();
    let gaps = operator_free_text_revision_gaps(&base, &ours, &theirs);
    if gaps.is_empty() {
        return false;
    }
    let theirs_keys: std::collections::HashSet<&str> =
        theirs.iter().map(|child| child.key.as_str()).collect();
    let base_keys: std::collections::HashSet<&str> =
        base.iter().map(|child| child.key.as_str()).collect();
    let shared_anchors: std::collections::HashSet<&str> = ours
        .iter()
        .map(|child| child.key.as_str())
        .filter(|key| theirs_keys.contains(key))
        .filter(|key| !key.starts_with("txt:") || base_keys.contains(key))
        .collect();
    ours.iter().enumerate().any(|(index, child)| {
        child.key.starts_with("txt:")
            && !base_keys.contains(child.key.as_str())
            && !theirs_keys.contains(child.key.as_str())
            && gaps.contains(&child_anchor_gap(&ours, index, &shared_anchors))
    })
}

/// Frame a single-component node `text` into `(open_marker, body, close_marker)`
/// where `body` is the content between the markers. `None` when the text does
/// not parse as a component (caller falls back to flat merge).
fn component_framing(text: &str) -> Option<(&str, &str, &str)> {
    let comps = agent_doc_element::element::parse(text).ok()?;
    let comp = comps.iter().min_by_key(|c| c.open_start)?;
    Some((
        &text[..comp.open_end],
        &text[comp.open_end..comp.close_start],
        &text[comp.close_start..],
    ))
}

/// Recursive keyed reconciliation of one component (`#qnodemerge3`). Splits the
/// component body into keyed children, three-way reconciles them by key, and
/// reassembles the body inside ours' marker framing. Returns `None` to signal
/// "fall back to the flat whole-component `merge`" — for an unsplittable
/// component, malformed framing, or ambiguous (duplicate) keys.
fn reconcile_component(
    name: &str,
    base_text: Option<&str>,
    ours_text: &str,
    theirs_text: &str,
) -> Option<String> {
    if name != "exchange" && !is_keyed_item_component(name) {
        return None;
    }
    let (ours_open, ours_body, ours_close) = component_framing(ours_text)?;
    let (theirs_open, theirs_body, theirs_close) = component_framing(theirs_text)?;
    let base_framing = base_text.and_then(component_framing);
    let base_body = base_framing.map(|(_, b, _)| b);
    // `#qmarkerauth` / `#keepqueueitems`: the marker is operator-owned, and a
    // `keep` or `loop` marker means the operator's rows are not agent-deletable.
    // Resolve the marker before the body so an empty agent body cannot flat-merge
    // those rows away.
    let merged_open = reconcile_marker_operator_authoritative(
        base_framing.map(|(o, _, _)| o),
        ours_open,
        theirs_open,
    );
    let merged_close = reconcile_marker_operator_authoritative(
        base_framing.map(|(_, _, c)| c),
        ours_close,
        theirs_close,
    );
    let retain_operator_items = name == "queue" && marker_retains_queue_items(merged_open);
    if retain_operator_items && split_list_children(ours_body).is_none() {
        // An empty agent body does not split, so the flat merge would treat the
        // omission as a deletion. Rebuild from the operator body instead.
        let body = project_retained_operator_body(base_body, theirs_body);
        return Some(format!("{merged_open}{body}{merged_close}"));
    }

    let merged_body = reconcile_component_body(
        name,
        base_body,
        ours_body,
        theirs_body,
        retain_operator_items,
    )?;
    Some(format!("{merged_open}{merged_body}{merged_close}"))
}

/// Whether this queue marker forbids agent-doc from deleting rows
/// (`#keepqueueitems`).
///
/// Same presence rule as
/// [`agent_doc_queue::queue_schedule::queue_retains_struck_heads`]: bare `keep`
/// or `loop`, including `keep=true`. `keeps` is not `keep`. `marker_or_attrs`
/// may be a full opener (a heading-anchored `<!-- agent:run … -->` line
/// included) or the attribute blob alone.
pub(crate) fn marker_retains_queue_items(marker_or_attrs: &str) -> bool {
    let attrs = agent_doc_element::element::parse_attrs(marker_attr_text(marker_or_attrs));
    if attrs.contains_key("keep") || attrs.contains_key("loop") {
        return true;
    }
    // `<!-- agent:loop -->` retains by its component spelling. The overlay
    // injects a `loop` attribute; the raw opener often has none. `keeps` is
    // not `keep` and is not this name.
    marker_component_name(marker_or_attrs) == Some("loop")
}

fn marker_attr_text(marker_or_attrs: &str) -> &str {
    let line = marker_or_attrs.lines().next().unwrap_or(marker_or_attrs);
    let comment = line
        .find("<!--")
        .map(|start| &line[start..])
        .unwrap_or(line);
    let comment = comment.trim();
    let Some(inner) = comment
        .strip_prefix("<!--")
        .and_then(|rest| rest.trim().strip_suffix("-->"))
    else {
        return line.trim();
    };
    let rest = inner.trim().strip_prefix("agent:").unwrap_or(inner.trim());
    rest.split_once(char::is_whitespace)
        .map(|(_, attrs)| attrs.trim())
        .unwrap_or("")
}

fn marker_component_name(marker_or_attrs: &str) -> Option<&str> {
    let line = marker_or_attrs.lines().next().unwrap_or(marker_or_attrs);
    let comment = line
        .find("<!--")
        .map(|start| &line[start..])
        .unwrap_or(line);
    let inner = comment
        .trim()
        .strip_prefix("<!--")?
        .trim()
        .strip_suffix("-->")?
        .trim();
    let rest = inner.strip_prefix("agent:")?.trim();
    let name = rest
        .split_once(char::is_whitespace)
        .map(|(name, _)| name)
        .unwrap_or(rest);
    let name = name.strip_prefix('/').unwrap_or(name);
    (!name.is_empty()).then_some(name)
}

/// Text to keep when the agent omitted a queue row on a `keep` or `loop` queue.
///
/// Byte-identical operator text is the row. A stale lifecycle projection of a
/// struck base row is not an operator delete: the struck base row stays. A bare
/// unstrike and a decoration-only re-key (GH #74) return `None` so the ordinary
/// rules still apply. Only the operator may delete a kept row.
pub(crate) fn retained_queue_row_after_agent_omission<'a>(
    base: &'a str,
    theirs: &'a str,
) -> Option<&'a str> {
    if theirs == base {
        return Some(theirs);
    }
    if stale_lifecycle_projection_of_struck_row(theirs, base) {
        return Some(base);
    }
    None
}

/// Whether `theirs` is an unstruck lifecycle projection of the struck row `base`
/// (`#queuerowworkidentity`). A bare unstrike has no projection prefix and does
/// not match, so a real operator revive stays an operator edit.
fn stale_lifecycle_projection_of_struck_row(theirs: &str, base: &str) -> bool {
    let base_lines: Vec<&str> = base.lines().collect();
    let theirs_lines: Vec<&str> = theirs.lines().collect();
    let (Some(base_line), Some(theirs_line)) = (base_lines.first(), theirs_lines.first()) else {
        return false;
    };
    if base_lines.get(1..) != theirs_lines.get(1..) {
        return false;
    }
    let base_payload = list_payload(base_line);
    let theirs_payload = list_payload(theirs_line);
    let base_body = strip_queue_heading_token(base_payload);
    let (base_struck, base_inner) = split_strike_wrapper(base_body);
    if !base_struck {
        return false;
    }
    let base_inner = strip_queue_heading_token(base_inner);
    let theirs_body = strip_queue_heading_token(theirs_payload);
    let (theirs_struck, _) = split_strike_wrapper(theirs_body);
    if theirs_struck {
        return false;
    }
    let theirs_work = agent_doc_element_queue::strip_attempt_projection_prefix(theirs_body);
    if theirs_work == theirs_body.trim() {
        return false;
    }
    let base_work = agent_doc_element_queue::strip_attempt_projection_prefix(base_inner.trim());
    theirs_work.trim() == base_work.trim()
}

fn list_payload(line: &str) -> &str {
    let trimmed = line.trim();
    trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))
        .unwrap_or(trimmed)
        .trim()
}

fn strip_queue_heading_token(body: &str) -> &str {
    let body = body.trim();
    match body.strip_prefix("###") {
        Some(rest) if rest.chars().next().is_some_and(char::is_whitespace) => rest.trim(),
        _ => body,
    }
}

/// `(struck, inner)` for a bare `~~text~~` row or an annotated
/// `~~text~~ — auto-struck: …` row. Heading tokens are stripped by the caller.
fn split_strike_wrapper(body: &str) -> (bool, &str) {
    let Some(inner_with_tail) = body.strip_prefix("~~") else {
        return (false, body);
    };
    if let Some(inner) = inner_with_tail.strip_suffix("~~")
        && !inner.is_empty()
    {
        return (true, inner.trim());
    }
    let needle = format!(
        "~~{}",
        agent_doc_markdown_ast::overlay::STRUCK_ANNOTATION_SEPARATOR
    );
    if let Some(close) = inner_with_tail.find(&needle) {
        let inner = inner_with_tail[..close].trim();
        if !inner.is_empty() {
            return (true, inner);
        }
    }
    (false, body)
}

/// Operator body to keep when the agent side does not split into list rows.
///
/// Each operator row the base still has is kept when
/// [`retained_queue_row_after_agent_omission`] says so (byte-identical, or the
/// struck base under a stale unstrike). A real operator edit or add is kept as
/// the operator wrote it. A row the operator removed is absent here, so it stays
/// deleted.
fn project_retained_operator_body(base_body: Option<&str>, theirs_body: &str) -> String {
    let Some(theirs_children) = split_list_children(theirs_body) else {
        return theirs_body.to_string();
    };
    let base_children = base_body.and_then(split_list_children).unwrap_or_default();
    if !keys_unique(&theirs_children) || !keys_unique(&base_children) {
        return theirs_body.to_string();
    }
    let base_by_key: std::collections::HashMap<&str, &str> = base_children
        .iter()
        .map(|child| (child.key.as_str(), child.text.as_str()))
        .collect();
    let mut out = String::new();
    for child in &theirs_children {
        match base_by_key.get(child.key.as_str()) {
            Some(base) => {
                let kept = retained_queue_row_after_agent_omission(base, &child.text)
                    .unwrap_or(&child.text);
                out.push_str(kept);
            }
            None => out.push_str(&child.text),
        }
    }
    out
}

/// Merge one aligned component (`ours`/`theirs` are the full framed slices).
/// The framing-safe per-component ladder (`#crdt-component-splice`): identical →
/// as-is; keyed per-child reconciliation ([`reconcile_component`]) when
/// splittable; otherwise leaf-merge ONLY the body between the markers and reframe
/// with operator-authoritative markers so the component framing is valid by
/// construction (never a duplicated/dropped `<!-- /agent:NAME -->`); flat
/// whole-slice merge only when the framing does not parse.
pub(crate) fn merge_one_component(
    name: &str,
    base_text: Option<&str>,
    ours_text: &str,
    theirs_text: &str,
) -> Result<String> {
    if ours_text == theirs_text {
        return Ok(ours_text.to_string());
    }
    if let Some(merged) = reconcile_component(name, base_text, ours_text, theirs_text) {
        return Ok(finish_merged_component(name, merged));
    }
    if let (
        Some((ours_open, ours_body, ours_close)),
        Some((theirs_open, theirs_body, theirs_close)),
    ) = (component_framing(ours_text), component_framing(theirs_text))
    {
        let base_framing = base_text.and_then(component_framing);
        let base_body = base_framing.map(|(_, b, _)| b);
        let base_body_state = base_body.map(|b| CrdtDoc::from_text(b).encode_state());
        let merged_body = merge(base_body_state.as_deref(), ours_body, theirs_body)?;
        let open = reconcile_marker_operator_authoritative(
            base_framing.map(|(o, _, _)| o),
            ours_open,
            theirs_open,
        );
        let close = reconcile_marker_operator_authoritative(
            base_framing.map(|(_, _, c)| c),
            ours_close,
            theirs_close,
        );
        return Ok(finish_merged_component(
            name,
            format!("{open}{merged_body}{close}"),
        ));
    }
    let base_state = base_text.map(|t| CrdtDoc::from_text(t).encode_state());
    merge(base_state.as_deref(), ours_text, theirs_text)
        .map(|merged| finish_merged_component(name, merged))
}

/// An exchange merge may keep the previous cycle's boundary and the response
/// cycle's boundary. The run guard rejects that pair. The later marker is the
/// response transaction.
fn finish_merged_component(name: &str, merged: String) -> String {
    if name == "exchange" {
        collapse_extra_exchange_boundaries(merged)
    } else {
        merged
    }
}

/// Reconcile one component marker line operator-authoritatively (`#qmarkerauth`).
///
/// The marker (`<!-- agent:name attrs -->` / `<!-- /agent:name -->`) is
/// operator-authored configuration, so `theirs` (the live editor / disk side) wins
/// over `ours` (the agent / snapshot side) whenever the operator changed it; an
/// agent-side change is honored only when the operator left the marker untouched
/// relative to base. With no base, `theirs` (operator) is authoritative. This is
/// the marker analogue of the frontmatter field-wise merge (`#fmreset`): an
/// operator edit is never reverted by the CRDT/snapshot path.
fn reconcile_marker_operator_authoritative<'a>(
    base: Option<&str>,
    ours: &'a str,
    theirs: &'a str,
) -> &'a str {
    if ours == theirs {
        return ours;
    }
    match base {
        // Operator changed the marker relative to base → operator edit wins.
        Some(b) if theirs != b => theirs,
        // Operator left it as base; only the agent changed it → agent change wins.
        Some(_) => ours,
        // No base epoch: the operator/editor side is authoritative for markers.
        None => theirs,
    }
}

/// Three-way reconcile a component body's keyed children. `None` falls back to
/// the flat whole-component merge.
fn reconcile_component_body(
    name: &str,
    base_body: Option<&str>,
    ours_body: &str,
    theirs_body: &str,
    retain_operator_items: bool,
) -> Option<String> {
    let split = |b: &str| -> Option<Vec<KeyedChild>> {
        if name == "exchange" {
            split_exchange_children(b)
        } else {
            split_list_children(b)
        }
    };
    // Exchange nodes are the `### Re:` blocks. A heading-less side is one
    // preamble node. A repeated heading stays one node per occurrence.
    // Falling through to a flat Myers diff of the whole exchange is what pegs
    // a controller on `agent-doc-bugs.md`.
    let (mut ours_children, mut theirs_children, mut base_children) = if name == "exchange" {
        let mut ours_children = split_exchange_or_preamble(ours_body);
        let mut theirs_children = split_exchange_or_preamble(theirs_body);
        let mut base_children = base_body
            .map(split_exchange_or_preamble)
            .unwrap_or_default();
        disambiguate_duplicate_exchange_keys(&mut ours_children);
        disambiguate_duplicate_exchange_keys(&mut theirs_children);
        disambiguate_duplicate_exchange_keys(&mut base_children);
        (ours_children, theirs_children, base_children)
    } else {
        (
            split(ours_body)?,
            split(theirs_body)?,
            base_body.and_then(split).unwrap_or_default(),
        )
    };

    if name == "queue" {
        // `#nestedfreetextkey`: `txt:#review` under two pull requests is two
        // rows. One shared key makes keyed reconcile decline, and the flat
        // merge then writes the agent's extra copy of a different row back.
        // Scope before admission alignment so the keys those passes record are
        // the keys the join looks up.
        scope_free_text_keys_by_parent(&mut base_children);
        scope_free_text_keys_by_parent(&mut ours_children);
        scope_free_text_keys_by_parent(&mut theirs_children);
    }

    // A generated q-id is identity promotion, not insertion of another row.
    // Align both cuts to the base key before choosing the operator order spine;
    // otherwise the stale pre-id key is unanchored and `order_union` prepends it.
    let mut progressive_promotion_keys = std::collections::HashSet::new();
    if name != "exchange" {
        align_generated_id_promotions(&base_children, &mut ours_children);
        align_generated_id_promotions(&base_children, &mut theirs_children);
        progressive_promotion_keys = align_generated_id_progressive_revisions(
            &base_children,
            &ours_children,
            &mut theirs_children,
        );
        if name == "queue" {
            let rows = |children: &[KeyedChild]| {
                children
                    .iter()
                    .map(|child| (child.key.clone(), child.text.clone()))
                    .collect::<Vec<_>>()
            };
            let steering = admission_steering_plan(
                &rows(&base_children),
                &rows(&ours_children),
                &rows(&theirs_children),
            );
            for (theirs_index, key) in steering.align_theirs {
                theirs_children[theirs_index].key = key.clone();
                progressive_promotion_keys.insert(key);
            }
            if !steering.drop_ours.is_empty() {
                let drop = steering
                    .drop_ours
                    .iter()
                    .copied()
                    .collect::<std::collections::HashSet<_>>();
                let mut index = 0usize;
                ours_children.retain(|_| {
                    let keep = !drop.contains(&index);
                    index += 1;
                    keep
                });
            }
        }
    }

    // An id-less queue child's text is its fallback key. While the operator is
    // progressively rewriting a newly-added line, a stale base can therefore
    // make each spelling look like an independent insert and retain every
    // intermediate draft. Within the same shared-anchor gap, prefer the live
    // operator run and discard only OURS-only, base-unbacked free-text keys.
    // Explicit `#id` children and additions in different gaps remain independent.
    //
    // Do this before the uniqueness gate. A mid-typing editor replay can carry
    // the final spelling twice beside OURS' stale draft (`#adtypingdupsiblings`).
    // That duplicate key used to make keyed reconciliation decline, after which
    // the flat merge materialized all three rows. When the stale draft proves
    // this is one operator revision gap, collapse only repeated live spellings
    // that are absent from the base. An intentional duplicate already present
    // in the base, or one without stale-revision evidence, still takes the
    // conservative duplicate-key fallback.
    if name == "queue" {
        // `#claimtypingprefix`: a claim painted while the line is still being
        // typed shares the finished row's free-text key. Drop the strict prefix
        // fragment, and the extra copy of that row, before the unique-key gate.
        collapse_queue_typing_fragments(&base_children, &mut ours_children, &mut theirs_children);
        let gaps =
            operator_free_text_revision_gaps(&base_children, &ours_children, &theirs_children);
        let theirs_keys: std::collections::HashSet<&str> = theirs_children
            .iter()
            .map(|child| child.key.as_str())
            .collect();
        let base_keys: std::collections::HashSet<&str> = base_children
            .iter()
            .map(|child| child.key.as_str())
            .collect();
        let shared_anchors: std::collections::HashSet<&str> = ours_children
            .iter()
            .map(|child| child.key.as_str())
            .filter(|key| theirs_keys.contains(key))
            .filter(|key| !key.starts_with("txt:") || base_keys.contains(key))
            .collect();
        let stale_revision_keys: std::collections::HashSet<String> = ours_children
            .iter()
            .enumerate()
            .filter(|(index, child)| {
                child.key.starts_with("txt:")
                    && !base_keys.contains(child.key.as_str())
                    && !theirs_keys.contains(child.key.as_str())
                    && gaps.contains(&child_anchor_gap(&ours_children, *index, &shared_anchors))
            })
            .map(|(_, child)| child.key.clone())
            .collect();
        if !stale_revision_keys.is_empty() {
            let mut seen_live_revision_keys = std::collections::HashSet::<String>::new();
            let duplicate_live_revision_indexes = theirs_children
                .iter()
                .enumerate()
                .filter_map(|(index, child)| {
                    let is_live_revision = child.key.starts_with("txt:")
                        && !base_keys.contains(child.key.as_str())
                        && gaps.contains(&child_anchor_gap(
                            &theirs_children,
                            index,
                            &shared_anchors,
                        ));
                    (is_live_revision && !seen_live_revision_keys.insert(child.key.clone()))
                        .then_some(index)
                })
                .collect::<std::collections::HashSet<_>>();
            ours_children.retain(|child| !stale_revision_keys.contains(&child.key));
            if !duplicate_live_revision_indexes.is_empty() {
                let mut index = 0usize;
                theirs_children.retain(|_| {
                    let keep = !duplicate_live_revision_indexes.contains(&index);
                    index += 1;
                    keep
                });
            }
        }
    }

    if name == "queue" {
        // Every top-level empty bullet shares one `txt:` key, and a keyed or
        // flat merge would otherwise write `- ` back into the queue. Drop the
        // placeholder before the uniqueness gate. An indented blank subitem is
        // a comment leaf and is handled with them below (`#blanksubitem`).
        let keep = |child: &KeyedChild| !queue_list_child_is_empty_placeholder(&child.text);
        ours_children.retain(&keep);
        theirs_children.retain(&keep);
        base_children.retain(keep);
        // `#agentexcesstwin`: after placeholders are gone, an agent replica
        // must not keep a second free-text copy of a row the operator already
        // has once (the claimed `#addres` line written beside itself).
        drop_agent_excess_identical_free_text(&base_children, &mut ours_children, &theirs_children);
        // `#commentleaf` / `#blanksubitem`: an empty Obsidian comment or a
        // blank subitem is a hold only while the operator still has it. Drop
        // agent copies the operator lacks before the uniqueness gate, so a
        // duplicate `%% %%` or `  - ` cannot decline keyed reconcile and come
        // back through the flat merge.
        retain_ours_comment_leaves(&mut ours_children, theirs_body);
    }

    if !keys_unique(&ours_children)
        || !keys_unique(&theirs_children)
        || !keys_unique(&base_children)
    {
        return None;
    }

    let ours_map: std::collections::HashMap<&str, &KeyedChild> =
        ours_children.iter().map(|c| (c.key.as_str(), c)).collect();
    let theirs_map: std::collections::HashMap<&str, &KeyedChild> = theirs_children
        .iter()
        .map(|c| (c.key.as_str(), c))
        .collect();
    let base_map: std::collections::HashMap<&str, &KeyedChild> =
        base_children.iter().map(|c| (c.key.as_str(), c)).collect();
    let ours_generated_parents = if name == "queue" {
        generated_response_parent_keys(&ours_children)
    } else {
        Default::default()
    };
    let theirs_generated_parents = if name == "queue" {
        generated_response_parent_keys(&theirs_children)
    } else {
        Default::default()
    };

    let ours_keys: Vec<&str> = ours_children.iter().map(|c| c.key.as_str()).collect();
    let theirs_keys: Vec<&str> = theirs_children.iter().map(|c| c.key.as_str()).collect();
    let ours_rows = ours_children
        .iter()
        .map(|child| (child.key.as_str(), child.text.as_str()))
        .collect::<Vec<_>>();
    let theirs_rows = theirs_children
        .iter()
        .map(|child| (child.key.as_str(), child.text.as_str()))
        .collect::<Vec<_>>();
    let ours_parents_required = if name == "queue" {
        queue_parent_anchors_for_surviving_descendants(&ours_rows, &theirs_rows)
    } else {
        Default::default()
    };
    let theirs_parents_required = if name == "queue" {
        queue_parent_anchors_for_surviving_descendants(&theirs_rows, &ours_rows)
    } else {
        Default::default()
    };
    // Spine selection (#hap7/#qauthorder): for `exchange`, `ours` (the agent side)
    // carries the append-only committed-response history, so it stays the order
    // spine. For the operator-ordered list components (queue/backlog/review/done),
    // `theirs` — the live editor / disk side — carries the operator-authored order,
    // which is authoritative; using it as the spine lets an operator reorder (e.g.
    // moving an interspersed priority prompt to the queue tail) survive the merge
    // instead of being reverted to the snapshot order. Agent-only keys weave in
    // after their nearest preceding placed key either way.
    let order = if name == "exchange" {
        order_union(&ours_keys, &theirs_keys)
    } else {
        let theirs_order = theirs_children
            .iter()
            .map(|child| (child.key.as_str(), child.text.as_str()))
            .collect::<Vec<_>>();
        let ours_order = ours_children
            .iter()
            .map(|child| (child.key.as_str(), child.text.as_str()))
            .collect::<Vec<_>>();
        order_list_children(&theirs_order, &ours_order)
    };

    // `exchange` is append-only committed history: a `### Re:` block present in
    // the base must never be dropped by a stale/divergent side (the
    // #ipc-crdt-response-drift guard, applied here per block).
    let protect_deletes = name == "exchange";

    // `#queuestatemachine2`/`#qheadresidue`: the operator-ordered list components
    // carry per-item strike lifecycle. Route each matched item through the per-item
    // lifecycle JOIN so a stale persisted-CRDT side cannot un-strike (resurrect) a
    // head that another side already retired. `exchange` blocks are not list items
    // and keep the leaf merge.
    let lifecycle_governed = is_list_component(name);

    let mut out = String::new();
    let mut resolved_keys = std::collections::HashSet::new();
    for key in &order {
        let in_o = ours_map.get(key.as_str());
        let in_t = theirs_map.get(key.as_str());
        let in_b = base_map.get(key.as_str());
        let resolved: Option<String> = match (in_o, in_t) {
            (Some(o), Some(t)) => {
                if o.text == t.text {
                    Some(o.text.clone())
                } else if name == "queue" && progressive_promotion_keys.contains(key.as_str()) {
                    // Admission projected the q-id while the operator continued
                    // typing on the live cut. The live work text is authority;
                    // retain only the binary correlation projection from ours.
                    Some(project_generated_id_onto_live(&o.text, &t.text))
                } else if name == "queue"
                    && o.key != PREAMBLE_KEY
                    && in_b.is_some_and(|base| {
                        queue_instruction_text(&t.text) != queue_instruction_text(&base.text)
                            && queue_instruction_text(&o.text) == queue_instruction_text(&base.text)
                    })
                {
                    // Completion/selection belongs to the observed instruction
                    // revision. A live operator edit supersedes that revision;
                    // joining its lifecycle with the stale strike would discard
                    // the correction before the steering projection can see it.
                    Some(t.text.clone())
                } else if name == "exchange"
                    && let Some(kept) = exchange_block_with_lookup_id(&o.text, &t.text)
                {
                    Some(kept)
                } else if lifecycle_governed {
                    // Drive the matched item to its lawful state via the per-item
                    // lifecycle lattice (`Live < Struck`), exactly as the
                    // orchestration `transition_queue_item` join specifies. The
                    // highest-ranked side's rendered text governs, so a stale
                    // un-strike from the persisted `.yrs` base/agent side can never
                    // resurrect a head another side already struck.
                    Some(reconcile_list_item_lifecycle(o, t, in_b.copied()))
                } else {
                    // Matched-but-different child: leaf text merge against its
                    // own base child. A leaf merge error falls the whole
                    // component back to the flat merge (returns None).
                    let base_state = in_b.map(|b| CrdtDoc::from_text(&b.text).encode_state());
                    Some(merge(base_state.as_deref(), &o.text, &t.text).ok()?)
                }
            }
            // Present only in ours: insert by ours, or delete by theirs. For list
            // components, theirs is the live/operator side, so its delete is
            // authoritative even when ours concurrently updated or struck the item.
            // An empty Obsidian comment the operator never had is not inserted:
            // it is not a prompt, and inventing one would hold the parent.
            (Some(o), None) => match in_b {
                _ if ours_parents_required.contains_key(key) => Some(o.text.clone()),
                None if queue_list_child_is_comment_leaf(&o.text) => None,
                None => Some(o.text.clone()),
                Some(_) if lifecycle_governed => None,
                Some(b) if protect_deletes || o.text != b.text => Some(o.text.clone()),
                Some(_) => None,
            },
            // Present only in theirs: insert by theirs, or delete by ours.
            (None, Some(t)) => match in_b {
                _ if theirs_parents_required.contains_key(key) => Some(t.text.clone()),
                None => Some(t.text.clone()),
                // `#keepqueueitems`: the operator still has this row. An agent
                // omission is not a deletion on a `keep` or `loop` queue.
                Some(b)
                    if retain_operator_items
                        && let Some(kept) =
                            retained_queue_row_after_agent_omission(&b.text, &t.text) =>
                {
                    Some(kept.to_string())
                }
                // `#commentleaf`: an empty Obsidian comment the operator still
                // has is a hold, not decoration the agent may delete by omitting
                // the row. Operator deletion (the row absent from theirs) stays
                // authoritative on the ours-only arm above.
                Some(_) if queue_list_child_is_comment_leaf(&t.text) => Some(t.text.clone()),
                // GH #74: a list child whose theirs-side change is decoration
                // only (a priority/pin marker or strike, same instruction text)
                // carries no operator content, so it cannot veto ours' delete.
                // An operator edit of an agent-annotated free-text item re-keys
                // it (delete-old + insert-new on the side carrying the edit);
                // resurrecting the decorated old child forked the item into two
                // divergent copies. A byte-identical kept row is handled above
                // and is not this re-key.
                Some(b)
                    if lifecycle_governed
                        && queue_instruction_text(&t.text) == queue_instruction_text(&b.text) =>
                {
                    None
                }
                Some(b) if protect_deletes || t.text != b.text => Some(t.text.clone()),
                Some(_) => None,
            },
            (None, None) => None,
        };
        if let Some(text) = resolved {
            // `#responsechildowner`: a generated response row is part of its
            // owning queue row's
            // projection, not an independent insertion. If the live/operator
            // side deleted that owner while a retained response target added
            // children beneath it, the normal list merge lawfully drops the
            // owner and would otherwise promote the new children into an
            // orphaned component prefix. Keep the deletion authoritative and
            // drop only the detached generated subtree. The saved completion
            // cell and receipt remain the recovery source.
            let generated_parent = ours_generated_parents
                .get(key)
                .or_else(|| theirs_generated_parents.get(key));
            if generated_parent.is_some_and(|parent| !resolved_keys.contains(parent)) {
                continue;
            }
            if !out.is_empty() && !out.ends_with('\n') && text.trim_start().starts_with("- ") {
                out.push('\n');
            }
            out.push_str(&text);
            resolved_keys.insert(key.clone());
        }
    }
    Some(out)
}

/// Direct structural parents of generated response rows in one keyed cut.
///
/// Response keys encode their scope for identity, but that encoding is not a
/// safe parser boundary because both queue keys and generated labels contain
/// colons. Derive the relationship from Markdown indentation while the exact
/// ordered cut is still available instead.
fn generated_response_parent_keys(
    children: &[KeyedChild],
) -> std::collections::HashMap<String, String> {
    let rows = children
        .iter()
        .filter(|child| child.key != PREAMBLE_KEY)
        .map(|child| (child.key.as_str(), child.text.as_str()))
        .collect::<Vec<_>>();
    generated_response_parent_keys_for_rows(&rows)
}

pub(crate) fn generated_response_parent_keys_for_rows(
    rows: &[(&str, &str)],
) -> std::collections::HashMap<String, String> {
    let generated_key = |key: &str| {
        key.starts_with("gen:")
            || key
                .split_once(':')
                .and_then(|(_, rest)| rest.split_once(':'))
                .is_some_and(|(occurrence, item)| {
                    occurrence.bytes().all(|byte| byte.is_ascii_digit()) && item.starts_with("gen:")
                })
    };
    let indent = |text: &str| {
        let first = text.lines().next().unwrap_or_default();
        first.len() - first.trim_start_matches([' ', '\t']).len()
    };
    let mut stack: Vec<(usize, &str)> = Vec::new();
    let mut parents = std::collections::HashMap::new();
    for (key, text) in rows {
        let child_indent = indent(text);
        while stack.last().is_some_and(|(open, _)| *open >= child_indent) {
            stack.pop();
        }
        if generated_key(key)
            && let Some((_, parent)) = stack.last()
        {
            parents.insert((*key).to_string(), (*parent).to_string());
        }
        stack.push((child_indent, key));
    }
    parents
}

fn queue_list_child_is_empty_placeholder(text: &str) -> bool {
    let mut saw_placeholder = false;
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if !agent_doc_element_queue::subprompts::is_empty_list_placeholder_line(line) {
            return false;
        }
        saw_placeholder = true;
    }
    saw_placeholder
}

/// A keyed list child whose every line is a comment leaf: an empty Obsidian
/// comment or a blank subitem (`#commentleaf`, `#blanksubitem`).
fn queue_list_child_is_comment_leaf(text: &str) -> bool {
    let mut saw_comment = false;
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if !agent_doc_element_queue::subprompts::is_comment_leaf_line(line) {
            return false;
        }
        saw_comment = true;
    }
    saw_comment
}

fn comment_row_indent(line: &str) -> usize {
    line.chars()
        .take_while(|ch| *ch == ' ' || *ch == '\t')
        .count()
}

fn comment_parent_instruction(line: &str) -> String {
    let stripped = agent_doc_element_queue::strip_generated_queue_prompt_id_annotation(line);
    queue_instruction_text(&stripped)
}

/// How many empty Obsidian comment leaves the operator holds under each parent.
///
/// The parent key is the nearest shallower list row, with generated `[#q-…]`
/// annotations removed, so a projection on the parent does not look like a
/// different hold.
fn comment_leaf_allowance(body: &str) -> std::collections::HashMap<Option<String>, usize> {
    let mut counts = std::collections::HashMap::new();
    let mut stack: Vec<(usize, String)> = Vec::new();
    let mut fence: Option<&str> = None;
    for line in body.lines() {
        let trimmed = line.trim();
        if let Some(marker) = fence {
            if trimmed == marker {
                fence = None;
            }
            continue;
        }
        if trimmed.starts_with("```") {
            fence = Some("```");
            continue;
        }
        if trimmed.starts_with("~~~") {
            fence = Some("~~~");
            continue;
        }
        if agent_doc_element_queue::subprompts::list_item_content(line).is_none() {
            continue;
        }
        let indent = comment_row_indent(line);
        while stack.last().is_some_and(|(open, _)| *open >= indent) {
            stack.pop();
        }
        if agent_doc_element_queue::subprompts::is_comment_leaf_line(line) {
            let parent = stack.last().map(|(_, key)| key.clone());
            *counts.entry(parent).or_insert(0) += 1;
        }
        stack.push((indent, comment_parent_instruction(line)));
    }
    counts
}

/// Drop empty Obsidian comment rows from `ours` that the operator body lacks.
fn retain_ours_comment_leaves(ours: &mut Vec<KeyedChild>, operator_body: &str) {
    let mut allowance = comment_leaf_allowance(operator_body);
    let mut stack: Vec<(usize, String)> = Vec::new();
    let mut drop_indexes = std::collections::HashSet::new();
    for (index, child) in ours.iter().enumerate() {
        let Some(first) = child.text.lines().next() else {
            continue;
        };
        if agent_doc_element_queue::subprompts::list_item_content(first).is_none() {
            continue;
        }
        let indent = comment_row_indent(first);
        while stack.last().is_some_and(|(open, _)| *open >= indent) {
            stack.pop();
        }
        if queue_list_child_is_comment_leaf(&child.text) {
            let parent = stack.last().map(|(_, key)| key.clone());
            let allow = allowance.entry(parent).or_insert(0);
            if *allow == 0 {
                drop_indexes.insert(index);
                continue;
            }
            *allow -= 1;
        }
        stack.push((indent, comment_parent_instruction(first)));
    }
    if drop_indexes.is_empty() {
        return;
    }
    let mut index = 0usize;
    ours.retain(|_| {
        let keep = !drop_indexes.contains(&index);
        index += 1;
        keep
    });
}

/// `#commentleaf` / `#blanksubitem`: after whichever merge path won, remove
/// comment leaves (empty Obsidian comments and blank subitems) the operator
/// document does not hold. A leaf the operator still has stays. Tree and CRDT
/// can agree on an agent-only `%% %%` or `  - ` because neither row is an
/// editor placeholder any more.
fn drop_agent_only_comment_leaves(text: String, operator: &str) -> String {
    let Ok(components) = agent_doc_element::element::parse(&text) else {
        return text;
    };
    let Ok(operator_components) = agent_doc_element::element::parse(operator) else {
        return text;
    };
    let operator_queues = operator_components
        .iter()
        .filter(|component| component.name == "queue")
        .collect::<Vec<_>>();
    let mut claimed = vec![false; operator_queues.len()];
    let edits = components
        .iter()
        .filter(|component| component.name == "queue")
        .filter_map(|component| {
            let matched = component
                .attrs
                .get("id")
                .filter(|id| !id.is_empty())
                .and_then(|id| {
                    operator_queues.iter().position(|other| {
                        other.attrs.get("id").is_some_and(|other_id| other_id == id)
                    })
                })
                .or_else(|| {
                    operator_queues
                        .iter()
                        .enumerate()
                        .find_map(|(index, other)| {
                            (!claimed[index] && !other.attrs.contains_key("id")).then_some(index)
                        })
                })?;
            claimed[matched] = true;
            let body = component.content(&text);
            let operator_body = operator_queues[matched].content(operator);
            let stripped = strip_comment_leaves_absent_from(body, operator_body);
            (stripped != body).then_some((component.open_end, component.close_start, stripped))
        })
        .collect::<Vec<_>>();
    if edits.is_empty() {
        return text;
    }
    let mut out = text;
    for (start, end, body) in edits.into_iter().rev() {
        out.replace_range(start..end, &body);
    }
    out
}

fn strip_comment_leaves_absent_from(body: &str, operator_body: &str) -> String {
    let mut allowance = comment_leaf_allowance(operator_body);
    let mut stack: Vec<(usize, String)> = Vec::new();
    let mut fence: Option<&str> = None;
    let mut out = String::with_capacity(body.len());
    for line in body.split_inclusive('\n') {
        let core = line.trim_end_matches(['\n', '\r']);
        let trimmed = core.trim();
        if let Some(marker) = fence {
            if trimmed == marker {
                fence = None;
            }
            out.push_str(line);
            continue;
        }
        if trimmed.starts_with("```") {
            fence = Some("```");
            out.push_str(line);
            continue;
        }
        if trimmed.starts_with("~~~") {
            fence = Some("~~~");
            out.push_str(line);
            continue;
        }
        if agent_doc_element_queue::subprompts::list_item_content(core).is_some() {
            let indent = comment_row_indent(core);
            while stack.last().is_some_and(|(open, _)| *open >= indent) {
                stack.pop();
            }
            if agent_doc_element_queue::subprompts::is_comment_leaf_line(core) {
                let parent = stack.last().map(|(_, key)| key.clone());
                let allow = allowance.entry(parent).or_insert(0);
                if *allow == 0 {
                    continue;
                }
                *allow -= 1;
            }
            stack.push((indent, comment_parent_instruction(core)));
        }
        out.push_str(line);
    }
    out
}

/// Complete queue instruction revision, excluding lifecycle decoration.
pub(crate) fn queue_instruction_text(text: &str) -> String {
    let mut lines = text.lines();
    let first = normalize_item_text(lines.next().unwrap_or_default());
    std::iter::once(first)
        .chain(lines.map(|line| line.trim_end().to_string()))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Free-text work of a `txt:` row. Id-backed rows are not typing fragments.
pub(crate) fn free_text_instruction(key: &str, text: &str) -> Option<String> {
    key.starts_with("txt:")
        .then(|| queue_instruction_text(text))
}

/// True when the row's first line carries a lifecycle or attempt projection
/// (`🚧`, `[#subagent:…#N]`, a lost glyph, …) ahead of its work text.
pub(crate) fn line_carries_attempt_projection(text: &str) -> bool {
    let first = text.lines().next().unwrap_or("");
    let mut body = first.trim();
    if let Some(rest) = body.strip_prefix("- ") {
        body = rest.trim_start();
    }
    if let Some(rest) = body.strip_prefix("###")
        && rest.chars().next().is_some_and(char::is_whitespace)
    {
        body = rest.trim_start();
    }
    agent_doc_element_queue::strip_attempt_projection_prefix(body) != body
}

/// A same-instruction queue edit whose only difference is an attempt projection.
///
/// Keeps the marked rendering. When `base` already showed that projection and
/// the operator side (`theirs`) removed it, the bare operator line wins. Callers
/// use this only after a same-lifecycle join, so a strike still outranks a live
/// copy.
pub(crate) fn projection_only_queue_line<'a>(
    ours: &'a str,
    theirs: &'a str,
    base: Option<&str>,
) -> Option<&'a str> {
    if queue_instruction_text(ours) != queue_instruction_text(theirs) {
        return None;
    }
    let ours_marked = line_carries_attempt_projection(ours);
    let theirs_marked = line_carries_attempt_projection(theirs);
    if ours_marked == theirs_marked {
        return None;
    }
    if let Some(base) = base
        && line_carries_attempt_projection(base)
        && !theirs_marked
        && queue_instruction_text(base) == queue_instruction_text(theirs)
    {
        return Some(theirs);
    }
    Some(if ours_marked { ours } else { theirs })
}

/// The boundary between `shorter` and `rest` sits inside a word, and at least
/// three characters of that word are already typed.
///
/// `off` cut from `offline` is one row. A two-character stem is not: `squash
/// and me` stays beside `squash and merge` and `squash and merge after CI`.
fn cut_continues_word(shorter: &str, rest: &str) -> bool {
    let stem = shorter
        .chars()
        .rev()
        .take_while(|ch| ch.is_alphanumeric())
        .count();
    stem >= 3
        && rest
            .chars()
            .next()
            .is_some_and(|after| after.is_alphanumeric())
}

fn strict_typed_prefix(shorter: &str, longer: &str) -> bool {
    if shorter.chars().count() < 8 || shorter.len() >= longer.len() {
        return false;
    }
    if !shorter.contains(char::is_whitespace) {
        return false;
    }
    longer.strip_prefix(shorter).is_some_and(|rest| {
        rest.starts_with(char::is_whitespace) || cut_continues_word(shorter, rest)
    })
}

/// Keep-masks for one queue merge. A strict typed prefix is dropped only when
/// that shorter work is absent from `base`. The prefix may end on a whitespace
/// boundary or inside a word after at least three characters of that word
/// (`off` cut out of `offline`, GH #465). A settled
/// base row stays when a longer sibling, nested step, or lost-row continuation
/// appears. When a fragment is dropped, extra copies of the longer work collapse
/// to one row,
/// preferring the copy that carries an attempt projection. Identical repeats
/// with no prefix fragment stay.
///
/// Typing is not append-only. When the longer work is a `base`
/// row that a side carrying the shorter work no longer holds, that side
/// deleted the tail of the settled row: the shorter work is its newest
/// revision, not an unfinished fragment of the base row. Dropping it as a
/// fragment while the same side's deletion of the base row also lands lost the
/// operator's row outright (tasks/agent-doc/agent-doc-bugs.md 2026-11-21:
/// `… Including lazily-spec + lazily` edited to `… Including lazily-spec`),
/// and every recovery path then re-added stale spellings as sibling rows.
pub(crate) fn typing_fragment_keep_masks(
    base_free: &[Option<String>],
    ours_free: &[Option<String>],
    theirs_free: &[Option<String>],
    ours_marked: &[bool],
    theirs_marked: &[bool],
) -> (Vec<bool>, Vec<bool>) {
    let mut union: Vec<&str> = Vec::new();
    for work in ours_free.iter().chain(theirs_free.iter()).flatten() {
        if !union.contains(&work.as_str()) {
            union.push(work.as_str());
        }
    }
    let base_works: Vec<&str> = base_free.iter().flatten().map(String::as_str).collect();
    let mut dropped = std::collections::HashSet::<&str>::new();
    for shorter in &union {
        // Settled work already in the base is not an in-progress fragment.
        if base_works.contains(shorter) {
            continue;
        }
        let holds = |side: &[Option<String>], work: &str| {
            side.iter().flatten().any(|candidate| candidate == work)
        };
        let replaced_base_tail = |longer: &str| {
            base_works.contains(&longer)
                && [ours_free, theirs_free]
                    .iter()
                    .any(|side| holds(side, shorter) && !holds(side, longer))
        };
        let continued = union
            .iter()
            .any(|longer| strict_typed_prefix(shorter, longer) && !replaced_base_tail(longer));
        if continued {
            dropped.insert(*shorter);
        }
    }
    (
        typing_fragment_keep_mask(ours_free, ours_marked, &dropped, &union),
        typing_fragment_keep_mask(theirs_free, theirs_marked, &dropped, &union),
    )
}

fn typing_fragment_keep_mask(
    free: &[Option<String>],
    marked: &[bool],
    dropped: &std::collections::HashSet<&str>,
    union: &[&str],
) -> Vec<bool> {
    let mut keep = vec![true; free.len()];
    for (index, work) in free.iter().enumerate() {
        if work.as_deref().is_some_and(|work| dropped.contains(work)) {
            keep[index] = false;
        }
    }
    for longer in union {
        if dropped.contains(longer) {
            continue;
        }
        let has_fragment = dropped
            .iter()
            .any(|shorter| strict_typed_prefix(shorter, longer));
        if !has_fragment {
            continue;
        }
        let indexes = free
            .iter()
            .enumerate()
            .filter(|(index, work)| keep[*index] && work.as_deref() == Some(*longer))
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        if indexes.len() <= 1 {
            continue;
        }
        let chosen = indexes
            .iter()
            .copied()
            .find(|index| marked.get(*index).copied().unwrap_or(false))
            .unwrap_or(indexes[0]);
        for index in indexes {
            if index != chosen {
                keep[index] = false;
            }
        }
    }
    keep
}

/// Leading attempt-projection tokens on a row (`🚧 [#subagent:…#N]`), without
/// the work text that follows them.
pub(crate) fn attempt_projection_tokens(text: &str) -> Option<String> {
    let first = text.lines().next().unwrap_or("");
    let mut content = first.trim().strip_prefix("- ").unwrap_or(first.trim());
    if let Some(rest) = content.strip_prefix("###")
        && rest.chars().next().is_some_and(char::is_whitespace)
    {
        content = rest.trim_start();
    }
    let stripped = agent_doc_element_queue::strip_attempt_projection_prefix(content);
    let projection = content.trim_start().strip_suffix(stripped)?.trim();
    if projection.is_empty() {
        None
    } else {
        Some(projection.to_string())
    }
}

/// True when the row's lifecycle projection is the seen glyph `👀`.
/// Priority pins and the operator-action marker may surround that lifecycle.
fn live_projection_is_seen(text: &str) -> bool {
    projection_has_lifecycle(
        text,
        agent_doc_document::queue_projection::QueueLifecycleMarker::Seen,
    )
}

/// True when the admitted row's lifecycle projection is pending `📥`.
fn promoted_projection_is_pending(text: &str) -> bool {
    projection_has_lifecycle(
        text,
        agent_doc_document::queue_projection::QueueLifecycleMarker::Pending,
    )
}

fn projection_has_lifecycle(
    text: &str,
    marker: agent_doc_document::queue_projection::QueueLifecycleMarker,
) -> bool {
    let first = text.lines().next().unwrap_or("");
    let content = first.trim_start();
    let (_, projected) = split_list_heading(content);
    agent_doc_document::queue_projection::lifecycle_marker(projected) == Some(marker)
}

/// List marker and active-head `### `, then the projection or work that follows.
///
/// `### ` is navigation on a top-level queue head, not work text. Strip and
/// paint have to leave it in front of the lifecycle glyph. A nested row has
/// no heading token, so its prefix stays `- `.
fn split_list_heading(content: &str) -> (&str, &str) {
    let (marker, after_marker) = if let Some(rest) = content.strip_prefix("- ") {
        ("- ", rest)
    } else {
        ("", content)
    };
    let trimmed = after_marker.trim_start();
    if let Some(rest) = trimmed.strip_prefix("###")
        && rest.chars().next().is_some_and(char::is_whitespace)
    {
        let prefix = if marker.is_empty() { "### " } else { "- ### " };
        (prefix, rest.trim_start())
    } else {
        (marker, after_marker)
    }
}

/// Replace only the first line's lifecycle token, preserving pins,
/// operator-action projection, list indentation, and the active-head heading.
fn replace_first_line_lifecycle_projection(
    text: &str,
    marker: agent_doc_document::queue_projection::QueueLifecycleMarker,
) -> String {
    let (first, newline_rest) = match text.split_once('\n') {
        Some((first, rest)) => (first, Some(rest)),
        None => (text, None),
    };
    let indent_len = first.len() - first.trim_start().len();
    let (indent, content) = first.split_at(indent_len);
    let (prefix, projected) = split_list_heading(content);
    let replaced = agent_doc_document::queue_projection::apply_lifecycle_marker(projected, marker);
    let first = format!("{indent}{prefix}{replaced}");
    match newline_rest {
        Some(rest) => format!("{first}\n{rest}"),
        None => first,
    }
}

/// Insert `projection` after the list marker on the first line. A row that
/// already carries an attempt projection is left unchanged, and the rest of
/// the line (the operator's longer words) stays in place. A leading `### `
/// stays ahead of the projection. Painting the glyph first would make the
/// heading token work text (`- 📥 ### <words>`).
pub(crate) fn paint_attempt_projection(text: &str, projection: &str) -> String {
    if projection.is_empty() || line_carries_attempt_projection(text) {
        return text.to_string();
    }
    let (first, newline_rest) = match text.split_once('\n') {
        Some((first, rest)) => (first, Some(rest)),
        None => (text, None),
    };
    let indent_len = first.len() - first.trim_start().len();
    let (indent, content) = first.split_at(indent_len);
    let (prefix, work) = split_list_heading(content);
    let painted_content = if prefix.is_empty() {
        format!("{projection} {content}")
    } else {
        format!("{prefix}{projection} {work}")
    };
    let painted = format!("{indent}{painted_content}");
    match newline_rest {
        Some(rest) => format!("{painted}\n{rest}"),
        None => painted,
    }
}

/// Repair one binary-owned attempt projection that a concurrent operator
/// insertion displaced into the middle of its queue row.
///
/// A controller write and an editor edit can both insert at the first work-text
/// character of the same CRDT row. The character union is lossless, but its
/// deterministic peer ordering may materialize `- When 📥 work` instead of
/// `- 📥 When work`. This repair is deliberately evidence-bound: the
/// controller's pre-union row must carry the projection, the editor's observed
/// before row must be that exact row without it, the editor must have changed
/// that row, and removing the displaced token from the union must reproduce the
/// editor's exact after row. Otherwise no repair is authorized.
pub fn repair_displaced_attempt_projection(
    canonical_before: &str,
    union_after: &str,
    editor_before: &str,
    editor_after: &str,
) -> Option<String> {
    let canonical_lines = canonical_before.split('\n').collect::<Vec<_>>();
    let editor_before_lines = editor_before.split('\n').collect::<Vec<_>>();
    let editor_after_lines = editor_after.split('\n').collect::<Vec<_>>();
    if editor_before_lines.len() != editor_after_lines.len() {
        return None;
    }

    let mut repaired = union_after
        .split('\n')
        .map(str::to_string)
        .collect::<Vec<_>>();
    let mut changed = false;
    for canonical_line in canonical_lines {
        if !canonical_line.trim_start().starts_with("- ") {
            continue;
        }
        let Some(projection) = attempt_projection_tokens(canonical_line) else {
            continue;
        };
        let Some(unprojected) = remove_leading_attempt_projection(canonical_line) else {
            continue;
        };
        let editor_matches = editor_before_lines
            .iter()
            .enumerate()
            .filter(|(_, line)| **line == unprojected)
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        let [editor_index] = editor_matches.as_slice() else {
            continue;
        };
        let editor_target = editor_after_lines[*editor_index];
        if editor_target == editor_before_lines[*editor_index]
            || line_carries_attempt_projection(editor_target)
        {
            continue;
        }

        let union_matches = repaired
            .iter()
            .enumerate()
            .filter_map(|(index, line)| {
                (!line_carries_attempt_projection(line)
                    && remove_displaced_projection(line, &projection)
                        .is_some_and(|without| without == editor_target))
                .then_some(index)
            })
            .collect::<Vec<_>>();
        let [union_index] = union_matches.as_slice() else {
            continue;
        };
        repaired[*union_index] = paint_attempt_projection(editor_target, &projection);
        changed = true;
    }
    changed.then(|| repaired.join("\n"))
}

fn remove_leading_attempt_projection(line: &str) -> Option<String> {
    let indent_len = line.len() - line.trim_start().len();
    let (indent, content) = line.split_at(indent_len);
    let (list, mut body) = content
        .strip_prefix("- ")
        .map_or(("", content), |rest| ("- ", rest));
    let (heading, work) = if let Some(rest) = body.strip_prefix("###")
        && rest.chars().next().is_some_and(char::is_whitespace)
    {
        ("### ", rest.trim_start())
    } else {
        ("", body)
    };
    body = agent_doc_element_queue::strip_attempt_projection_prefix(work);
    (body != work).then(|| format!("{indent}{list}{heading}{body}"))
}

fn remove_displaced_projection(line: &str, projection: &str) -> Option<String> {
    if projection.is_empty() {
        return None;
    }
    for (start, _) in line.match_indices(projection) {
        let end = start + projection.len();
        let before_is_space = line[..start]
            .chars()
            .next_back()
            .is_some_and(char::is_whitespace);
        let after_is_space = line[end..].chars().next().is_some_and(char::is_whitespace);
        if !before_is_space || !after_is_space {
            continue;
        }
        let after_space = line[end..].chars().next().map(char::len_utf8).unwrap_or(0);
        let mut candidate = String::with_capacity(line.len() - projection.len() - after_space);
        candidate.push_str(&line[..start]);
        candidate.push_str(&line[end + after_space..]);
        return Some(candidate);
    }
    None
}

/// Projection to copy onto `survivor_work`. The dropped marked row must be the
/// only marked source, and exactly one longer continuation may survive.
pub(crate) fn continuation_attempt_projection(
    survivor_work: &str,
    dropped_marked: &[(String, String)],
    surviving_works: &[String],
) -> Option<String> {
    let mut sources: Vec<&(String, String)> = dropped_marked
        .iter()
        .filter(|(work, _)| strict_typed_prefix(work, survivor_work))
        .collect();
    sources.sort();
    sources.dedup();
    let [(work, projection)] = sources.as_slice() else {
        return None;
    };
    let mut longers: Vec<&str> = surviving_works
        .iter()
        .map(String::as_str)
        .filter(|longer| strict_typed_prefix(work, longer))
        .collect();
    longers.sort_unstable();
    longers.dedup();
    (longers.len() == 1 && longers[0] == survivor_work).then(|| (*projection).clone())
}

pub(crate) fn typing_projection_state(
    ours_free: &[Option<String>],
    theirs_free: &[Option<String>],
    ours_keep: &[bool],
    theirs_keep: &[bool],
    ours_projection: &[Option<String>],
    theirs_projection: &[Option<String>],
) -> (Vec<(String, String)>, Vec<String>) {
    let mut dropped_marked = Vec::new();
    let mut surviving = Vec::new();
    for (free, keep, projection) in [
        (ours_free, ours_keep, ours_projection),
        (theirs_free, theirs_keep, theirs_projection),
    ] {
        for (index, work) in free.iter().enumerate() {
            let Some(work) = work else {
                continue;
            };
            let kept = keep.get(index).copied().unwrap_or(true);
            if kept {
                if !surviving.iter().any(|seen: &String| seen == work) {
                    surviving.push(work.clone());
                }
                continue;
            }
            if let Some(projection) = projection.get(index).and_then(Option::as_ref) {
                let pair = (work.clone(), projection.clone());
                if !dropped_marked.contains(&pair) {
                    dropped_marked.push(pair);
                }
            }
        }
    }
    (dropped_marked, surviving)
}

pub(crate) fn continuation_paints(
    free: &[Option<String>],
    keep: &[bool],
    marked: &[bool],
    dropped_marked: &[(String, String)],
    surviving: &[String],
) -> Vec<Option<String>> {
    free.iter()
        .enumerate()
        .map(|(index, work)| {
            if !keep.get(index).copied().unwrap_or(true) {
                return None;
            }
            if marked.get(index).copied().unwrap_or(false) {
                return None;
            }
            let work = work.as_deref()?;
            continuation_attempt_projection(work, dropped_marked, surviving)
        })
        .collect()
}

fn collapse_queue_typing_fragments(
    base: &[KeyedChild],
    ours: &mut Vec<KeyedChild>,
    theirs: &mut Vec<KeyedChild>,
) {
    let free = |children: &[KeyedChild]| {
        children
            .iter()
            .map(|child| free_text_instruction(&child.key, &child.text))
            .collect::<Vec<_>>()
    };
    let marked = |children: &[KeyedChild]| {
        children
            .iter()
            .map(|child| line_carries_attempt_projection(&child.text))
            .collect::<Vec<_>>()
    };
    let projection = |children: &[KeyedChild], marked: &[bool]| {
        children
            .iter()
            .enumerate()
            .map(|(index, child)| {
                marked
                    .get(index)
                    .copied()
                    .unwrap_or(false)
                    .then(|| attempt_projection_tokens(&child.text))
                    .flatten()
            })
            .collect::<Vec<_>>()
    };
    let base_free = free(base);
    let ours_free = free(ours);
    let theirs_free = free(theirs);
    let ours_marked = marked(ours);
    let theirs_marked = marked(theirs);
    let ours_projection = projection(ours, &ours_marked);
    let theirs_projection = projection(theirs, &theirs_marked);
    let (ours_keep, theirs_keep) = typing_fragment_keep_masks(
        &base_free,
        &ours_free,
        &theirs_free,
        &ours_marked,
        &theirs_marked,
    );
    let (dropped_marked, surviving) = typing_projection_state(
        &ours_free,
        &theirs_free,
        &ours_keep,
        &theirs_keep,
        &ours_projection,
        &theirs_projection,
    );
    let ours_paint = continuation_paints(
        &ours_free,
        &ours_keep,
        &ours_marked,
        &dropped_marked,
        &surviving,
    );
    let theirs_paint = continuation_paints(
        &theirs_free,
        &theirs_keep,
        &theirs_marked,
        &dropped_marked,
        &surviving,
    );
    for (child, paint) in ours.iter_mut().zip(&ours_paint) {
        if let Some(projection) = paint {
            child.text = paint_attempt_projection(&child.text, projection);
        }
    }
    for (child, paint) in theirs.iter_mut().zip(&theirs_paint) {
        if let Some(projection) = paint {
            child.text = paint_attempt_projection(&child.text, projection);
        }
    }
    retain_indexed(ours, &ours_keep);
    retain_indexed(theirs, &theirs_keep);
}

/// Scope a nested `txt:` key by its parent so the same instruction under two
/// parents is not one merge cell.
///
/// The suffix is the parent's key before this pass, so every side derives the
/// same scope from the same parent identity. Top-level rows and same-parent
/// repeats stay unscoped and still fail the uniqueness gate.
fn scope_free_text_keys_by_parent(children: &mut [KeyedChild]) {
    fn indent(text: &str) -> usize {
        let first = text.lines().next().unwrap_or("");
        first.len() - first.trim_start_matches([' ', '\t']).len()
    }
    let scoped: Vec<Option<String>> = children
        .iter()
        .enumerate()
        .map(|(index, child)| {
            if !child.key.starts_with("txt:") {
                return None;
            }
            let row_indent = indent(&child.text);
            let parent = children[..index].iter().rev().find(|earlier| {
                indent(&earlier.text) < row_indent && earlier.key != PREAMBLE_KEY
            })?;
            Some(format!("{}@parent:{}", child.key, parent.key))
        })
        .collect();
    for (child, key) in children.iter_mut().zip(scoped) {
        if let Some(key) = key {
            child.key = key;
        }
    }
}

/// Drop agent-only extra copies of one free-text row under the same parent.
///
/// The operator's copy count is the ceiling when the row exists in the base
/// or on the operator side. A row neither side had settled still keeps one
/// agent copy. Identical operator repeats are not agent copies and stay.
fn drop_agent_excess_identical_free_text(
    base: &[KeyedChild],
    ours: &mut Vec<KeyedChild>,
    theirs: &[KeyedChild],
) {
    fn indent(text: &str) -> usize {
        let first = text.lines().next().unwrap_or("");
        first.len() - first.trim_start_matches([' ', '\t']).len()
    }
    fn scopes(children: &[KeyedChild]) -> Vec<Option<(Option<String>, String)>> {
        children
            .iter()
            .enumerate()
            .map(|(index, child)| {
                let work = free_text_instruction(&child.key, &child.text)?;
                let row_indent = indent(&child.text);
                let parent = children[..index].iter().rev().find_map(|earlier| {
                    (indent(&earlier.text) < row_indent)
                        .then(|| queue_instruction_text(&earlier.text))
                });
                Some((parent, work))
            })
            .collect()
    }
    fn counts(
        scoped: &[Option<(Option<String>, String)>],
    ) -> std::collections::HashMap<(Option<String>, String), usize> {
        let mut counts = std::collections::HashMap::new();
        for scope in scoped.iter().flatten() {
            *counts.entry(scope.clone()).or_insert(0) += 1;
        }
        counts
    }
    let base_counts = counts(&scopes(base));
    let theirs_counts = counts(&scopes(theirs));
    let ours_scopes = scopes(ours);
    let mut groups: std::collections::HashMap<(Option<String>, String), Vec<usize>> =
        std::collections::HashMap::new();
    for (index, scope) in ours_scopes.iter().enumerate() {
        if let Some(scope) = scope {
            groups.entry(scope.clone()).or_default().push(index);
        }
    }
    let base_keys: std::collections::HashSet<&str> =
        base.iter().map(|child| child.key.as_str()).collect();
    let theirs_keys: std::collections::HashSet<&str> =
        theirs.iter().map(|child| child.key.as_str()).collect();
    let mut drop_indexes = std::collections::HashSet::new();
    for (scope, indexes) in groups {
        let base_n = base_counts.get(&scope).copied().unwrap_or(0);
        let theirs_n = theirs_counts.get(&scope).copied().unwrap_or(0);
        let allow = if base_n == 0 && theirs_n == 0 {
            1
        } else {
            base_n.max(theirs_n)
        };
        if indexes.len() <= allow {
            continue;
        }
        let mut ranked = indexes;
        ranked.sort_by_key(|index| {
            let key = ours[*index].key.as_str();
            let anchored = base_keys.contains(key) || theirs_keys.contains(key);
            (anchored, *index)
        });
        let excess = ranked.len() - allow;
        drop_indexes.extend(ranked.into_iter().take(excess));
    }
    if drop_indexes.is_empty() {
        return;
    }
    let mut index = 0usize;
    ours.retain(|_| {
        let keep = !drop_indexes.contains(&index);
        index += 1;
        keep
    });
}

fn retain_indexed<T>(items: &mut Vec<T>, keep: &[bool]) {
    let mut index = 0usize;
    items.retain(|_| {
        let kept = keep.get(index).copied().unwrap_or(true);
        index += 1;
        kept
    });
}

/// Merge the narrow retained-registration case where the operator changed only
/// by deleting queue rows that were already visibly struck in `base`.
///
/// `captured_splice::rebase` normally refuses whenever canonical changed a base
/// line the operator deleted. That is the right default: the missing anchor
/// cannot be moved onto unrelated operator text. A struck queue row is a
/// stronger, domain-owned tombstone, though. Once the settled editor shadow
/// already carries the strike, deleting that row is terminal-debris pruning,
/// and the queue cell policy says the operator deletion outranks a concurrent
/// lifecycle decoration of the same durable item.
///
/// This helper deliberately accepts no other operator edit: component markers,
/// interstitial text, non-queue components, surviving queue rows, and queue
/// order must be byte-identical to `base`. Canonical may advance independently;
/// its bytes are the output spine and only the proven struck-row keys are
/// removed. A missing/ambiguous key fails closed by returning `None`.
pub(crate) fn merge_operator_deleted_struck_queue_items(
    base: &str,
    operator: &str,
    canonical: &str,
) -> Option<String> {
    use agent_doc_element_queue::QueueItemLifecycle;

    fn children_including_empty(body: &str) -> Vec<KeyedChild> {
        split_list_children(body).unwrap_or_else(|| {
            if body.is_empty() {
                Vec::new()
            } else {
                vec![KeyedChild {
                    key: PREAMBLE_KEY.to_string(),
                    text: body.to_string(),
                }]
            }
        })
    }

    fn list_indent(child: &KeyedChild) -> usize {
        child
            .text
            .lines()
            .next()
            .unwrap_or_default()
            .chars()
            .take_while(|ch| matches!(ch, ' ' | '\t'))
            .count()
    }

    /// The operator's struck-tree deletion inside one queue component: each
    /// removed struck root with its indent, and the base text of every row the
    /// deletion covered (roots and their subtrees), keyed like the rows.
    #[derive(Default)]
    struct RemovedStruckTrees {
        roots: Vec<(String, usize)>,
        base_rows: std::collections::HashMap<String, String>,
    }

    fn removed_struck_roots(base_body: &str, operator_body: &str) -> Option<RemovedStruckTrees> {
        let base_children = split_list_children(base_body)?;
        let operator_children = children_including_empty(operator_body);
        if !keys_unique(&base_children) || !keys_unique(&operator_children) {
            return None;
        }
        let operator_map: std::collections::HashMap<&str, &KeyedChild> = operator_children
            .iter()
            .map(|child| (child.key.as_str(), child))
            .collect();
        let mut expected_operator_keys = Vec::new();
        let mut roots = Vec::new();
        let mut base_rows = std::collections::HashMap::new();
        let mut removed_parent_indent = None;
        for base_child in &base_children {
            let indent = list_indent(base_child);
            if removed_parent_indent.is_some_and(|parent| indent <= parent) {
                removed_parent_indent = None;
            }
            if let Some(operator_child) = operator_map.get(base_child.key.as_str()) {
                // A descendant cannot survive after its parent tree was
                // deleted. Any other operator change is outside this narrow
                // semantic merge and must take the normal conflict path.
                if removed_parent_indent.is_some() || operator_child.text != base_child.text {
                    return None;
                }
                expected_operator_keys.push(base_child.key.as_str());
            } else if removed_parent_indent.is_some_and(|parent| indent > parent) {
                // The whole subtree under a struck prompt is operator-deleted;
                // response metadata need not itself carry a strike marker.
                base_rows.insert(base_child.key.clone(), base_child.text.clone());
            } else {
                if base_child.key == PREAMBLE_KEY
                    || QueueItemLifecycle::classify(&base_child.text) != QueueItemLifecycle::Struck
                {
                    return None;
                }
                roots.push((base_child.key.clone(), indent));
                base_rows.insert(base_child.key.clone(), base_child.text.clone());
                removed_parent_indent = Some(indent);
            }
        }
        let actual_operator_keys: Vec<&str> = operator_children
            .iter()
            .map(|child| child.key.as_str())
            .collect();
        (actual_operator_keys == expected_operator_keys)
            .then_some(RemovedStruckTrees { roots, base_rows })
    }

    let base_nodes = segment_into_nodes(base).ok()?;
    let operator_nodes = segment_into_nodes(operator).ok()?;
    if base_nodes.len() != operator_nodes.len() {
        return None;
    }

    let mut removed_by_node = Vec::with_capacity(base_nodes.len());
    let mut removed_any = false;
    for (base_node, operator_node) in base_nodes.iter().zip(&operator_nodes) {
        let removed = match (base_node, operator_node) {
            (Node::Interstitial(base_text), Node::Interstitial(operator_text))
                if base_text == operator_text =>
            {
                RemovedStruckTrees::default()
            }
            (
                Node::Component {
                    name: base_name,
                    text: base_text,
                },
                Node::Component {
                    name: operator_name,
                    text: operator_text,
                },
            ) if base_name == operator_name
                && base_name != "queue"
                && base_text == operator_text =>
            {
                RemovedStruckTrees::default()
            }
            (
                Node::Component {
                    name: base_name,
                    text: base_text,
                },
                Node::Component {
                    name: operator_name,
                    text: operator_text,
                },
            ) if base_name == "queue" && operator_name == "queue" => {
                let (base_open, base_body, base_close) = component_framing(base_text)?;
                let (operator_open, operator_body, operator_close) =
                    component_framing(operator_text)?;
                if base_open != operator_open || base_close != operator_close {
                    return None;
                }
                let removed = removed_struck_roots(base_body, operator_body)?;
                removed_any |= !removed.roots.is_empty();
                removed
            }
            _ => return None,
        };
        removed_by_node.push(removed);
    }
    if !removed_any {
        return None;
    }

    let canonical_nodes = segment_into_nodes(canonical).ok()?;
    if canonical_nodes.len() != base_nodes.len() {
        return None;
    }
    let mut merged = String::with_capacity(canonical.len());
    for (((base_node, operator_node), canonical_node), removed) in base_nodes
        .iter()
        .zip(&operator_nodes)
        .zip(&canonical_nodes)
        .zip(&removed_by_node)
    {
        match (base_node, operator_node, canonical_node) {
            (Node::Interstitial(_), Node::Interstitial(_), Node::Interstitial(text)) => {
                merged.push_str(text);
            }
            (
                Node::Component {
                    name: base_name, ..
                },
                Node::Component {
                    name: operator_name,
                    ..
                },
                Node::Component {
                    name: canonical_name,
                    text: canonical_text,
                },
            ) if base_name == operator_name
                && operator_name == canonical_name
                && base_name != "queue" =>
            {
                merged.push_str(canonical_text);
            }
            (
                Node::Component {
                    name: base_name,
                    text: base_text,
                },
                Node::Component {
                    name: operator_name,
                    ..
                },
                Node::Component {
                    name: canonical_name,
                    text: canonical_text,
                },
            ) if base_name == "queue" && operator_name == "queue" && canonical_name == "queue" => {
                let (base_open, _, base_close) = component_framing(base_text)?;
                let (canonical_open, canonical_body, canonical_close) =
                    component_framing(canonical_text)?;
                if canonical_open != base_open || canonical_close != base_close {
                    return None;
                }
                let canonical_children = children_including_empty(canonical_body);
                if !keys_unique(&canonical_children) {
                    return None;
                }
                merged.push_str(canonical_open);
                // GH #492: the operator's deletion
                // tombstones the base bytes of the struck trees, not the span
                // canonical now holds there. Canonical rows and lines that were
                // never in that base subtree are not the operator's deletion:
                // generated response metadata (`gen:` keys) still goes with its
                // struck row, but operator text typed into the span survives.
                let mut removed_parent_indent = None;
                let mut kept_novel_indent = None;
                for child in canonical_children {
                    let indent = list_indent(&child);
                    if removed_parent_indent.is_some_and(|parent| indent <= parent) {
                        removed_parent_indent = None;
                    }
                    if kept_novel_indent.is_some_and(|novel| indent <= novel) {
                        kept_novel_indent = None;
                    }
                    if let Some((_, root_indent)) =
                        removed.roots.iter().find(|(key, _)| key == &child.key)
                    {
                        removed_parent_indent = Some(*root_indent);
                        kept_novel_indent = None;
                        merged.push_str(&struck_row_novel_lines(
                            removed.base_rows.get(&child.key).map(String::as_str),
                            &child.text,
                        ));
                        continue;
                    }
                    if removed_parent_indent.is_none() || kept_novel_indent.is_some() {
                        merged.push_str(&child.text);
                    } else if let Some(base_row) = removed.base_rows.get(&child.key) {
                        merged.push_str(&struck_row_novel_lines(Some(base_row), &child.text));
                    } else if !is_generated_metadata_row(&child) {
                        kept_novel_indent = Some(indent);
                        merged.push_str(&child.text);
                    }
                }
                merged.push_str(canonical_close);
            }
            _ => return None,
        }
    }
    Some(merged)
}

/// Whether a canonical row under a deleted struck tree is binary-rendered
/// response metadata rather than operator text (GH #492): a
/// generated `gen:` row, a row carrying an `agent-doc:` marker, or a bold-label
/// row (`**Response:** …`, `**State:** Complete.`). Re-rendered metadata does
/// not always keep its base key, so its shape decides.
fn is_generated_metadata_row(child: &KeyedChild) -> bool {
    if child.key.starts_with("gen:") || child.text.contains("<!-- agent-doc:") {
        return true;
    }
    let line = child.text.lines().next().unwrap_or("").trim();
    let item = line.strip_prefix("- ").unwrap_or(line);
    let item = agent_doc_element_queue::strip_attempt_projection_prefix(item).trim_start();
    let item = item.strip_prefix("~~").unwrap_or(item);
    item.starts_with("**")
}

/// The lines canonical added inside one row the operator deleted as part of a
/// struck tree (GH #492). The row's first line is the
/// struck item itself, so a lifecycle decoration painted on it is deleted with
/// it; a continuation line canonical carries that the base row never had is
/// text typed into the deleted span after the operator's view, and survives.
fn struck_row_novel_lines(base_row: Option<&str>, canonical_row: &str) -> String {
    let base_lines: Vec<&str> = base_row
        .map(|row| row.split_inclusive('\n').skip(1).collect())
        .unwrap_or_default();
    let mut novel = String::new();
    for line in canonical_row.split_inclusive('\n').skip(1) {
        if !base_lines.contains(&line) {
            novel.push_str(line);
        }
    }
    novel
}

thread_local! {
    /// `#unstrikelost`: queue items the operator's own captured editor ops
    /// re-armed for the merge running on this thread (see
    /// [`with_operator_rearmed_queue_items`]). Empty outside such a scope.
    static OPERATOR_REARMED_QUEUE_ITEMS: RefCell<std::collections::HashSet<String>> =
        RefCell::new(std::collections::HashSet::new());
}

/// Run `f` with `keys` as the operator re-arm evidence consulted by the per-item
/// queue lifecycle join (`#unstrikelost`). The previous evidence is restored on
/// return (and on unwind), so scopes nest and never leak into unrelated merges.
pub fn with_operator_rearmed_queue_items<R>(
    keys: std::collections::HashSet<String>,
    f: impl FnOnce() -> R,
) -> R {
    struct Restore(Option<std::collections::HashSet<String>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            if let Some(previous) = self.0.take() {
                OPERATOR_REARMED_QUEUE_ITEMS.with(|cell| *cell.borrow_mut() = previous);
            }
        }
    }
    let previous = OPERATOR_REARMED_QUEUE_ITEMS.with(|cell| cell.replace(keys));
    let _restore = Restore(Some(previous));
    f()
}

/// [`merge_by_component`] with operator re-arm evidence (`#unstrikelost`); see
/// [`operator_rearmed_queue_item_keys`].
pub fn merge_by_component_with_operator_rearmed(
    base_state: Option<&[u8]>,
    ours_text: &str,
    theirs_text: &str,
    operator_rearmed: std::collections::HashSet<String>,
) -> Result<String> {
    with_operator_rearmed_queue_items(operator_rearmed, || {
        merge_by_component(base_state, ours_text, theirs_text)
    })
}

/// Runnable component bodies (`agent:run`, including the `agent:queue` alias)
/// in document order.
fn queue_component_bodies(text: &str) -> Vec<&str> {
    agent_doc_element::element::parse(text)
        .unwrap_or_default()
        .into_iter()
        .filter(|component| component.name == "queue")
        .map(|component| component.content(text))
        .collect()
}

/// Queue items struck in `base_text`: list-child key -> instruction text.
fn base_struck_queue_items(base_text: &str) -> std::collections::HashMap<String, String> {
    use agent_doc_element_queue::QueueItemLifecycle;
    queue_component_bodies(base_text)
        .into_iter()
        .filter_map(split_list_children)
        .flatten()
        .filter(|child| {
            child.key != PREAMBLE_KEY
                && QueueItemLifecycle::classify(&child.text) == QueueItemLifecycle::Struck
        })
        .map(|child| (child.key.clone(), queue_instruction_text(&child.text)))
        .collect()
}

/// `#unstrikelost` (unreadable evidence): whether `base_text` holds a struck
/// queue item. [`operator_rearmed_queue_item_keys`] only ever names such items,
/// so when this is false the re-arm evidence is empty for every operator cut
/// and cannot change a merge over this base. A caller may then skip reading the
/// evidence; when it is true, a caller that cannot read the evidence must fail
/// closed instead of merging as if it were absent.
pub fn base_holds_struck_queue_item(base_text: &str) -> bool {
    !base_struck_queue_items(base_text).is_empty()
}

/// `#unstrikelost`: queue items struck in `base_text` that are live in
/// `operator_cut`, keyed by [`queue_instruction_text`].
///
/// `operator_cut` must be the replay of the operator's OWN captured editor ops
/// onto `base_text` (`replay_editor_ops`), never an observed editor buffer: a
/// stale buffer flush is not an operator op, so it can never appear here and
/// still loses to the struck side (`#qeditdupguard`).
pub fn operator_rearmed_queue_item_keys(
    base_text: &str,
    operator_cut: &str,
) -> std::collections::HashSet<String> {
    use agent_doc_element_queue::QueueItemLifecycle;
    let base_struck = base_struck_queue_items(base_text);
    if base_struck.is_empty() {
        return std::collections::HashSet::new();
    }
    queue_component_bodies(operator_cut)
        .into_iter()
        .filter_map(split_list_children)
        .flatten()
        .filter(|child| {
            child.key != PREAMBLE_KEY
                && QueueItemLifecycle::classify(&child.text) == QueueItemLifecycle::Live
        })
        .filter_map(|child| {
            let instruction = queue_instruction_text(&child.text);
            base_struck
                .get(&child.key)
                .filter(|base_instruction| **base_instruction == instruction)
                .map(|_| instruction)
        })
        .collect()
}

/// `#unstrikelost`: the operator re-arm override of the `Live < Struck` join.
///
/// Returns the live side's text when the base holds the item struck, the struck
/// side is still that same instruction (it did not re-answer a revised head),
/// and the live side is an item the operator's own ops un-struck in this merge's
/// evidence scope. `None` keeps the anti-resurrection join.
pub(crate) fn operator_rearm_override(
    ours: &str,
    theirs: &str,
    base: Option<&str>,
) -> Option<String> {
    use agent_doc_element_queue::QueueItemLifecycle;
    let base = base?;
    if QueueItemLifecycle::classify(base) != QueueItemLifecycle::Struck {
        return None;
    }
    let (live, struck) = match (
        QueueItemLifecycle::classify(ours),
        QueueItemLifecycle::classify(theirs),
    ) {
        (QueueItemLifecycle::Live, QueueItemLifecycle::Struck) => (ours, theirs),
        (QueueItemLifecycle::Struck, QueueItemLifecycle::Live) => (theirs, ours),
        _ => return None,
    };
    let instruction = queue_instruction_text(live);
    if queue_instruction_text(struck) != queue_instruction_text(base)
        || instruction != queue_instruction_text(base)
    {
        return None;
    }
    OPERATOR_REARMED_QUEUE_ITEMS
        .with(|cell| cell.borrow().contains(&instruction))
        .then(|| live.to_string())
}

/// Reconcile a matched-but-different list item through the per-item lifecycle
/// lattice (`#queuestatemachine2`/`#qheadresidue`).
///
/// `ours`/`theirs` are the two live sides; `base` is the merge base child (the
/// persisted-CRDT view), if any. Their *visible* lifecycle states
/// ([`QueueItemLifecycle`]) are joined (`Live < Struck`): the merged item takes the
/// rendered text of the side whose lifecycle equals the join, so a stale un-strike
/// can never resurrect a head another side already struck.
///
/// Tie-break within the same lifecycle rank (e.g. both `Live` but differing text —
/// an operator finishing a free-text line while the agent appends) preserves the
/// historical behavior by falling back to the Yrs leaf merge against the base, so
/// genuine concurrent edits at the same lifecycle level still reconcile losslessly.
fn reconcile_list_item_lifecycle(
    ours: &KeyedChild,
    theirs: &KeyedChild,
    base: Option<&KeyedChild>,
) -> String {
    use agent_doc_element_queue::QueueItemLifecycle;

    // The preamble child (leading text before the first list item) carries no
    // item lifecycle — reconcile it as a plain leaf merge.
    if ours.key == PREAMBLE_KEY {
        let base_state = base.map(|b| CrdtDoc::from_text(&b.text).encode_state());
        return merge(base_state.as_deref(), &ours.text, &theirs.text)
            .unwrap_or_else(|_| ours.text.clone());
    }

    // `#unstrikelost`: an operator un-strike proven by the operator's own ops
    // is a re-arm, not a stale re-emit, and outranks the unchanged struck side.
    if let Some(rearmed) =
        operator_rearm_override(&ours.text, &theirs.text, base.map(|b| b.text.as_str()))
    {
        return rearmed;
    }
    let ours_state = QueueItemLifecycle::classify(&ours.text);
    let theirs_state = QueueItemLifecycle::classify(&theirs.text);
    let joined = ours_state.join(theirs_state);

    match (ours_state == joined, theirs_state == joined) {
        // Only one side is at the lawful (joined) lifecycle — that side's rendered
        // text governs. This is the anti-resurrection rung: a struck side beats a
        // stale live side regardless of which input carried it.
        (true, false) => ours.text.clone(),
        (false, true) => theirs.text.clone(),
        // Both sides share the lawful lifecycle level (both Live or both Struck)
        // but differ in text — a genuine concurrent edit at the same level. Fall
        // back to the leaf merge against the base so the edit reconciles losslessly.
        _ => {
            // Same lifecycle. A claim marker on an otherwise identical instruction
            // is not a second edit (`#claimtypingprefix`).
            if let Some(kept) = projection_only_queue_line(
                &ours.text,
                &theirs.text,
                base.map(|child| child.text.as_str()),
            ) {
                return kept.to_string();
            }
            let base_state = base.map(|b| CrdtDoc::from_text(&b.text).encode_state());
            merge(base_state.as_deref(), &ours.text, &theirs.text)
                .unwrap_or_else(|_| ours.text.clone())
        }
    }
}

/// Merge two ordered key sequences into a supersequence: ours' order is the
/// spine, and each theirs-only key is woven in immediately after its nearest
/// preceding theirs key that is already placed (or at the front). Deterministic
/// and order-preserving for the common append/insert-on-one-side cases.
fn order_union(ours_keys: &[&str], theirs_keys: &[&str]) -> Vec<String> {
    let ours_set: std::collections::HashSet<&str> = ours_keys.iter().copied().collect();
    let mut result: Vec<String> = ours_keys.iter().map(|s| s.to_string()).collect();
    for (i, &k) in theirs_keys.iter().enumerate() {
        if ours_set.contains(k) || result.iter().any(|r| r == k) {
            continue;
        }
        let mut insert_pos = 0usize;
        for j in (0..i).rev() {
            if let Some(p) = result.iter().position(|r| r == theirs_keys[j]) {
                insert_pos = p + 1;
                break;
            }
        }
        result.insert(insert_pos, k.to_string());
    }
    result
}

/// Keep the live/operator list order as the spine while weaving agent-only
/// children into it. Generated response rows are different from ordinary
/// agent children: they are presentation metadata for an enclosing row and
/// therefore append after that row's complete live descendant subtree.
pub(crate) fn order_list_children(spine: &[(&str, &str)], weave: &[(&str, &str)]) -> Vec<String> {
    let mut result = spine
        .iter()
        .map(|(key, _)| (*key).to_string())
        .collect::<Vec<_>>();
    let mut present = result
        .iter()
        .cloned()
        .collect::<std::collections::HashSet<_>>();
    let text_by_key = spine
        .iter()
        .chain(weave.iter())
        .map(|(key, text)| (*key, *text))
        .collect::<std::collections::HashMap<_, _>>();
    let indent = |text: &str| text.len() - text.trim_start_matches([' ', '\t']).len();

    for (index, &(key, text)) in weave.iter().enumerate() {
        if present.contains(key) {
            continue;
        }

        // The legacy component seam passes the raw `gen:` key; the persisted
        // document-cell seam wraps it as `component:occurrence:gen:...`.
        let generated = key.starts_with("gen:") || key.contains(":gen:");
        let insert_pos = if generated {
            let item_indent = indent(text);
            let parent = (0..index)
                .rev()
                .find(|&prior| indent(weave[prior].1) < item_indent)
                .map(|prior| weave[prior].0);
            parent
                .and_then(|parent_key| {
                    result
                        .iter()
                        .position(|placed| placed == parent_key)
                        .map(|parent_pos| {
                            let parent_indent = text_by_key
                                .get(parent_key)
                                .map_or(0, |parent_text| indent(parent_text));
                            let mut subtree_end = parent_pos + 1;
                            while subtree_end < result.len() {
                                let placed_indent = text_by_key
                                    .get(result[subtree_end].as_str())
                                    .map_or(0, |placed_text| indent(placed_text));
                                if placed_indent <= parent_indent {
                                    break;
                                }
                                subtree_end += 1;
                            }
                            subtree_end
                        })
                })
                .unwrap_or(result.len())
        } else {
            let mut insert_pos = 0usize;
            for prior in (0..index).rev() {
                if let Some(placed) = result.iter().position(|item| item == weave[prior].0) {
                    insert_pos = placed + 1;
                    break;
                }
            }
            insert_pos
        };

        result.insert(insert_pos, key.to_string());
        present.insert(key.to_string());
    }
    result
}

/// Queue parents in `reference` whose omission from `other` (the other merge
/// side's rows) would leave at least one of their descendants behind.
///
/// Queue rows are merged as independently keyed cells, but Markdown nesting is
/// structural: removing a parent without removing its entire descendant span
/// promotes those indented rows into an orphaned component prefix. Treat a
/// subtree as the deletion unit. A parent omission is accepted only when none
/// of the rows beneath it survive on the other side.
///
/// `#dupwrite2`: a parent the other side REWROTE is not omitted. When the
/// surviving descendant sits, on the other side, under a parent row at the
/// same depth that `reference` does not hold (the operator typed on a row
/// that has children), the descendant has its parent there; requiring the old
/// parent kept both copies of the row.
pub(crate) fn queue_parent_anchors_for_surviving_descendants(
    reference: &[(&str, &str)],
    other: &[(&str, &str)],
) -> std::collections::HashMap<String, String> {
    let indent = |text: &str| {
        let first = text.lines().next()?.trim_end();
        let body = first.trim_start_matches([' ', '\t']);
        (body.starts_with("- ") || body == "-").then(|| first.len().saturating_sub(body.len()))
    };
    let surviving_keys: std::collections::HashSet<&str> =
        other.iter().map(|(key, _)| *key).collect();
    let reference_keys: std::collections::HashSet<&str> =
        reference.iter().map(|(key, _)| *key).collect();
    // The other side's parent of its row `at`, at depth `depth`: the nearest
    // row above it at that depth, when every row between is deeper.
    let other_parent_at = |at: usize, depth: usize| {
        other[..at]
            .iter()
            .rev()
            .find(|(_, text)| indent(text).is_none_or(|value| value <= depth))
            .filter(|(_, text)| indent(text) == Some(depth))
            .map(|(key, _)| *key)
    };
    let mut required = std::collections::HashMap::new();
    for (index, (key, text)) in reference.iter().enumerate() {
        if surviving_keys.contains(key) {
            continue;
        }
        let Some(parent_indent) = indent(text) else {
            continue;
        };
        let surviving_descendant = reference[index + 1..]
            .iter()
            .take_while(|(_, child)| indent(child).is_some_and(|value| value > parent_indent))
            .find(|(child_key, _)| surviving_keys.contains(child_key));
        let Some((child_key, _)) = surviving_descendant else {
            continue;
        };
        let rewritten = other
            .iter()
            .position(|(other_key, _)| other_key == child_key)
            .and_then(|at| other_parent_at(at, parent_indent))
            .is_some_and(|parent| !reference_keys.contains(parent));
        if !rewritten {
            required.insert((*key).to_string(), (*child_key).to_string());
        }
    }
    required
}

/// Encode `text` as a persisted node state. With the lazily rebuild-from-text
/// backend the state is simply the UTF-8 text bytes, which is inherently
/// deterministic (identical text → identical bytes) — suitable for stable per-node
/// persistence and no-change detection.
fn encode_text_deterministic(text: &str) -> Vec<u8> {
    text.as_bytes().to_vec()
}

/// Magic prefix identifying a [`MultiNodeState`] container on disk, so a per-node
/// state file (`<hash>.nodes.yrs`) is unambiguously distinguishable from a legacy
/// whole-doc Yrs update blob (`<hash>.yrs`), whose first bytes are a Yrs v1
/// update header rather than this ASCII tag.
const MULTINODE_MAGIC: &[u8; 4] = b"ADN1";

/// A document's CRDT merge state split into one independent Yrs state per
/// top-level node — the durable per-node base of `#qnodemerge2`.
///
/// The legacy whole-doc `<hash>.yrs` blob reconciles every node against one
/// shared base, so a node's base can never advance independently and unrelated
/// edits share a single Yrs clock. `MultiNodeState` instead persists one Yrs
/// state per node (each `agent:*` component plus the interstitial text around
/// them) in document order, serialized into a single structured container file
/// (`<hash>.nodes.yrs`). Each node therefore carries its own stable base across
/// cycles: a node untouched this cycle re-encodes to byte-identical state while a
/// changed node's state advances on its own, with no cross-node contention.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MultiNodeState {
    nodes: Vec<PersistedNode>,
}

/// One persisted node within a [`MultiNodeState`], in document order.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PersistedNode {
    /// `Some(name)` for an `agent:*` component node; `None` for interstitial text.
    name: Option<String>,
    /// This node's own independent Yrs state (a [`CrdtDoc`] encoded state).
    state: Vec<u8>,
}

impl MultiNodeState {
    /// Build a per-node state by segmenting `text` into top-level nodes and
    /// encoding each node's text as its own independent Yrs state.
    pub fn from_text(text: &str) -> Result<Self> {
        let nodes = segment_into_nodes(text)?
            .iter()
            .map(|node| PersistedNode {
                name: node.component_name().map(str::to_string),
                state: encode_text_deterministic(node.text()),
            })
            .collect();
        Ok(MultiNodeState { nodes })
    }

    /// Build a per-node state directly from already-merged `(name, text)` nodes.
    fn from_merged_nodes(merged: &[(Option<String>, String)]) -> Self {
        MultiNodeState {
            nodes: merged
                .iter()
                .map(|(name, text)| PersistedNode {
                    name: name.clone(),
                    state: encode_text_deterministic(text),
                })
                .collect(),
        }
    }

    /// Decode a single node's persisted Yrs state back to its text.
    fn node_text(node: &PersistedNode) -> Result<String> {
        Ok(CrdtDoc::decode_state(&node.state)?.to_text())
    }

    /// Reconstruct the full document text by concatenating node texts in order.
    pub fn to_text(&self) -> Result<String> {
        let mut text = String::new();
        for node in &self.nodes {
            text.push_str(&Self::node_text(node)?);
        }
        Ok(text)
    }

    /// Resolve this state's per-node base into a `name → text` map (components)
    /// and an ordered list of interstitial texts, mirroring the alignment
    /// [`merge_aligned_nodes`] expects.
    fn base_lookup(&self) -> Result<(std::collections::HashMap<String, String>, Vec<String>)> {
        let mut by_name = std::collections::HashMap::new();
        let mut interstitials = Vec::new();
        for node in &self.nodes {
            let text = Self::node_text(node)?;
            match &node.name {
                Some(name) => {
                    by_name.entry(name.clone()).or_insert(text);
                }
                None => interstitials.push(text),
            }
        }
        Ok((by_name, interstitials))
    }

    /// Serialize into the `<hash>.nodes.yrs` container format:
    /// `MAGIC(4) | version(1) | node_count(u32 LE)` then per node
    /// `name_len(u32 LE) | name bytes | state_len(u32 LE) | state bytes`,
    /// where `name_len == u32::MAX` marks an interstitial node (no name).
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(MULTINODE_MAGIC);
        out.push(1u8); // container version
        out.extend_from_slice(&(self.nodes.len() as u32).to_le_bytes());
        for node in &self.nodes {
            match &node.name {
                Some(name) => {
                    let bytes = name.as_bytes();
                    out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
                    out.extend_from_slice(bytes);
                }
                None => out.extend_from_slice(&u32::MAX.to_le_bytes()),
            }
            out.extend_from_slice(&(node.state.len() as u32).to_le_bytes());
            out.extend_from_slice(&node.state);
        }
        out
    }

    /// Decode a `<hash>.nodes.yrs` container. Returns an error (never a panic) on
    /// a missing magic tag or any truncation, so callers can fall back to
    /// migration via [`MultiNodeState::decode_or_migrate`].
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let mut cursor = 0usize;
        let take = |cursor: &mut usize, n: usize| -> Result<&[u8]> {
            let end = cursor
                .checked_add(n)
                .filter(|end| *end <= bytes.len())
                .ok_or_else(|| anyhow::anyhow!("multinode state truncated"))?;
            let slice = &bytes[*cursor..end];
            *cursor = end;
            Ok(slice)
        };
        let read_u32 = |cursor: &mut usize| -> Result<u32> {
            let b = take(cursor, 4)?;
            Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        };

        if take(&mut cursor, 4)? != MULTINODE_MAGIC {
            anyhow::bail!("not a multinode state container (magic mismatch)");
        }
        let version = take(&mut cursor, 1)?[0];
        if version != 1 {
            anyhow::bail!("unsupported multinode state version {version}");
        }
        let count = read_u32(&mut cursor)? as usize;
        // `#netadv7` fuzz crasher: `count` is untrusted durable input. Trusting
        // it as a capacity hint made a 9-byte file request a ~100 GB
        // allocation (an abort, not an unwind, on allocation failure). Every
        // node occupies at least two u32 length words, so the remaining bytes
        // bound the real count.
        let max_nodes = (bytes.len() - cursor) / 8;
        let mut nodes = Vec::with_capacity(count.min(max_nodes));
        for _ in 0..count {
            let name_len = read_u32(&mut cursor)?;
            let name = if name_len == u32::MAX {
                None
            } else {
                let bytes = take(&mut cursor, name_len as usize)?;
                Some(
                    std::str::from_utf8(bytes)
                        .map_err(|e| anyhow::anyhow!("invalid node name UTF-8: {e}"))?
                        .to_string(),
                )
            };
            let state_len = read_u32(&mut cursor)? as usize;
            let state = take(&mut cursor, state_len)?.to_vec();
            nodes.push(PersistedNode { name, state });
        }
        Ok(MultiNodeState { nodes })
    }

    /// Decode `bytes` as a per-node container, migrating older formats:
    /// 1. A `<hash>.nodes.yrs` container decodes directly.
    /// 2. Otherwise treat `bytes` as a legacy whole-doc `<hash>.yrs` Yrs state,
    ///    decode it to text, and split into per-node states.
    /// 3. If neither works, fall back to `fallback_text`.
    ///
    /// Never panics; logs the migration path it took.
    pub fn decode_or_migrate(bytes: &[u8], fallback_text: &str) -> Self {
        match Self::decode(bytes) {
            Ok(state) => return state,
            Err(_) => {
                // Not a per-node container — try the legacy whole-doc blob.
                if let Ok(doc) = CrdtDoc::decode_state(bytes)
                    && let Ok(state) = Self::from_text(&doc.to_text())
                {
                    eprintln!(
                        "[crdt] MultiNodeState: migrated legacy whole-doc state into per-node state"
                    );
                    return state;
                }
            }
        }
        eprintln!(
            "[crdt] MultiNodeState: state unreadable; rebuilding per-node state from fallback text"
        );
        Self::from_text(fallback_text).unwrap_or_default()
    }

    /// Per-node component-scoped three-way merge (`#qnodemerge2`).
    ///
    /// Like [`merge_by_component`] but each node reconciles against **its own
    /// persisted base** (carried in `base`) rather than a slice of one decoded
    /// whole-doc base, and the merged result is returned as a fresh
    /// `MultiNodeState` where each node's base has advanced independently. An
    /// unchanged node re-encodes to byte-identical state.
    ///
    /// Falls back to the whole-document [`merge`] (against `base`'s projected
    /// text) on structural divergence or a component-less document, preserving
    /// the same safety net as [`merge_by_component`].
    pub fn merge(
        base: Option<&MultiNodeState>,
        ours_text: &str,
        theirs_text: &str,
    ) -> Result<(String, MultiNodeState)> {
        let whole_doc_fallback = |reason: &str| -> Result<(String, MultiNodeState)> {
            let base_text = match base {
                Some(b) => b.to_text().unwrap_or_default(),
                None => String::new(),
            };
            let base_state = base.map(|_| CrdtDoc::from_text(&base_text).encode_state());
            if !reason.is_empty() {
                eprintln!(
                    "[crdt] MultiNodeState::merge: {reason}; falling back to whole-doc merge"
                );
            }
            let merged = merge(base_state.as_deref(), ours_text, theirs_text)?;
            let state = MultiNodeState::from_text(&merged)?;
            Ok((merged, state))
        };

        if ours_text == theirs_text {
            return Ok((ours_text.to_string(), MultiNodeState::from_text(ours_text)?));
        }

        // `#qcellmerge1` persistence-path seam (default ON, env kill-switch).
        // Unless the flag is explicitly falsy, route through the SAME per-cell
        // merge as the text path ([`merge_by_component`]) and rebuild the
        // persisted per-node state from the cell-merged text via
        // [`MultiNodeState::from_text`]. This keeps the returned text and the
        // persisted base round-trip consistent (the persisted base reflects the
        // cell-merge winner, not the legacy per-node winner). On `fell_back` (or
        // the explicit kill-switch) the existing per-node path below runs
        // byte-identically to legacy behavior.
        if crate::document_cell::document_cell_merge_enabled() {
            let base_text = match base {
                Some(b) => b.to_text().unwrap_or_default(),
                None => String::new(),
            };
            if let Some(merged) =
                try_cell_merge_text(&base_text, ours_text, theirs_text, "MultiNodeState::merge")
            {
                let state = MultiNodeState::from_text(&merged)?;
                return Ok((merged, state));
            }
        }

        let ours_nodes = match segment_into_nodes(ours_text) {
            Ok(c) => c,
            Err(e) => return whole_doc_fallback(&format!("failed to segment ours ({e})")),
        };
        let theirs_nodes = match segment_into_nodes(theirs_text) {
            Ok(c) => c,
            Err(e) => return whole_doc_fallback(&format!("failed to segment theirs ({e})")),
        };

        let ours_names: Vec<&str> = ours_nodes.iter().filter_map(Node::component_name).collect();
        let theirs_names: Vec<&str> = theirs_nodes
            .iter()
            .filter_map(Node::component_name)
            .collect();

        if ours_names.is_empty() && theirs_names.is_empty() {
            return whole_doc_fallback("");
        }
        if ours_names != theirs_names {
            return whole_doc_fallback(&format!(
                "structural divergence (ours {ours_names:?} != theirs {theirs_names:?})"
            ));
        }

        let (base_by_name, base_interstitials) = match base {
            Some(b) => b.base_lookup()?,
            None => (std::collections::HashMap::new(), Vec::new()),
        };

        let merged_nodes =
            merge_aligned_nodes(&ours_nodes, &theirs_nodes, |name, idx| match name {
                Some(n) => base_by_name.get(n).cloned(),
                None => base_interstitials.get(idx).cloned(),
            })?;

        let merged_text: String = merged_nodes.iter().map(|(_, text)| text.as_str()).collect();
        let new_state = MultiNodeState::from_merged_nodes(&merged_nodes);
        Ok((merged_text, new_state))
    }
}

/// True for transient/structural lines that must not count as "new content"
/// introduced by `theirs` (boundary markers carry per-cycle ids and `(HEAD)`
/// annotations are working-tree-only artifacts).
fn is_transient_merge_line(line: &str) -> bool {
    let t = line.trim();
    t.starts_with("<!-- agent:boundary:")
}

/// Collect normalized `### Re:` heading lines from a document, ignoring the
/// binary-owned ` (HEAD)` annotation, the `[#r-…]` lookup id, and surrounding
/// whitespace. Matches how the rest of the binary treats committed response
/// headings.
fn response_headings(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|l| l.starts_with("### Re:"))
        .map(response_heading_without_binary_annotations)
        .collect()
}

/// Restore committed response history when a stale/divergent `theirs` deleted
/// it. If the merge dropped a `### Re:` heading that exists in both `base` and
/// `ours`, and `theirs` contributed no new non-transient content beyond what
/// `ours` already has (i.e. `theirs` is a stale subset that only *lost*
/// committed content), the foreign view is stale — return `ours` so the
/// committed response is preserved. If `theirs` did introduce genuinely new
/// content, keep the merged result (never drop real user input) but log a
/// forensic warning. (#ipc-crdt-response-drift)
fn guard_committed_responses(
    merged: String,
    committed_response_headings: &[String],
    ours_text: &str,
    theirs_text: &str,
) -> String {
    if committed_response_headings.is_empty() {
        return merged;
    }
    let ours_headings = response_headings(ours_text);
    let merged_headings = response_headings(&merged);
    let lost: Vec<&String> = committed_response_headings
        .iter()
        .filter(|h| ours_headings.contains(h) && !merged_headings.contains(h))
        .collect();
    if lost.is_empty() {
        return merged;
    }

    // Does `theirs` introduce any new non-empty, non-transient line that `ours`
    // does not already contain? If so, it carries real user input we must keep.
    let ours_lines: std::collections::HashSet<&str> = ours_text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let theirs_adds_new = theirs_text
        .lines()
        .map(str::trim)
        .any(|l| !l.is_empty() && !is_transient_merge_line(l) && !ours_lines.contains(l));

    if theirs_adds_new {
        eprintln!(
            "[crdt] WARNING: merge dropped committed response heading(s) {:?} while theirs added new content; keeping merge (#ipc-crdt-response-drift)",
            lost
        );
        merged
    } else {
        eprintln!(
            "[crdt] stale theirs dropped committed response heading(s) {:?}; preferring ours (#ipc-crdt-response-drift)",
            lost
        );
        ours_text.to_string()
    }
}

/// `#dupstrike`: a list row's identity for the strike guard: its indentation
/// plus its text without the outer strike wrapper, and whether it is struck.
/// `None` for a line that is not a list row.
fn strike_row_identity(line: &str) -> Option<((&str, &str), bool)> {
    let line = line.trim_end();
    let body_start = line.len() - line.trim_start_matches([' ', '\t']).len();
    let (indent, rest) = line.split_at(body_start);
    let body = rest.strip_prefix("- ")?.trim();
    match body
        .strip_prefix("~~")
        .and_then(|inner| inner.strip_suffix("~~"))
        .map(str::trim)
    {
        Some(inner) if !inner.is_empty() => Some(((indent, inner), true)),
        _ => (!body.is_empty()).then_some(((indent, body), false)),
    }
}

fn strike_row_identity_counts(text: &str) -> std::collections::HashMap<(&str, &str), usize> {
    let mut counts = std::collections::HashMap::new();
    for line in text.lines() {
        if let Some((identity, _)) = strike_row_identity(line) {
            *counts.entry(identity).or_insert(0) += 1;
        }
    }
    counts
}

fn line_indent(line: &str) -> usize {
    line.len() - line.trim_start_matches([' ', '\t']).len()
}

/// `#dupstrike`: make a strike idempotent per row in a line-diff merge.
///
/// Striking a row replaces its line. When both sides struck the same row
/// (a retained strike composed with the same strike re-derived over a newer
/// cut, 2026-11-21 08:09Z), the CRDT receives two independent deletes of the
/// base line, which coincide, and two independent inserts of the struck line,
/// which do not: the struck row lands twice. A merge can never hold more rows
/// of one identity than its base or either side holds, so a struck row beyond
/// that count is a duplicate of the concurrent strike, not a row anyone wrote.
/// Remove exactly that excess, only as exact copies of another kept struck
/// row at the same depth, and only when the removed copy has no remaining
/// children, so no operator line is reparented or dropped. Rows that an input
/// accounts for (two base rows with the same text, each struck by one side)
/// stay.
fn collapse_duplicate_concurrent_strikes(
    merged: String,
    base_text: &str,
    ours_text: &str,
    theirs_text: &str,
) -> String {
    let merged_counts = strike_row_identity_counts(&merged);
    let base_counts = strike_row_identity_counts(base_text);
    let ours_counts = strike_row_identity_counts(ours_text);
    let theirs_counts = strike_row_identity_counts(theirs_text);
    let mut excess: std::collections::HashMap<(&str, &str), usize> = merged_counts
        .iter()
        .filter_map(|(identity, merged_count)| {
            let allowed = [&base_counts, &ours_counts, &theirs_counts]
                .iter()
                .map(|counts| counts.get(identity).copied().unwrap_or(0))
                .max()
                .unwrap_or(0);
            (*merged_count > allowed).then(|| (*identity, merged_count - allowed))
        })
        .collect();
    if excess.is_empty() {
        return merged;
    }

    let lines: Vec<&str> = merged.split_inclusive('\n').collect();
    let mut keep = vec![true; lines.len()];
    // Walk from the end so a duplicated subtree (a struck parent followed by
    // its own duplicated struck child) sheds the child first; the parent copy
    // then has no children left and can go too.
    for index in (0..lines.len()).rev() {
        let Some((identity, true)) = strike_row_identity(lines[index]) else {
            continue;
        };
        let Some(remaining) = excess.get_mut(&identity).filter(|n| **n > 0) else {
            continue;
        };
        let text = lines[index].trim_end();
        let has_other_copy = (0..lines.len())
            .any(|other| other != index && keep[other] && lines[other].trim_end() == text);
        let has_children = (index + 1..lines.len())
            .find(|later| keep[*later] && !lines[*later].trim().is_empty())
            .is_some_and(|later| line_indent(lines[later]) > line_indent(lines[index]));
        if has_other_copy && !has_children {
            keep[index] = false;
            *remaining -= 1;
        }
    }
    if keep.iter().all(|kept| *kept) {
        return merged;
    }
    eprintln!(
        "[crdt] dupstrike: collapsed {} duplicate concurrent strike row(s) (#dupstrike)",
        keep.iter().filter(|kept| !**kept).count()
    );
    lines
        .iter()
        .zip(&keep)
        .filter_map(|(line, kept)| kept.then_some(*line))
        .collect()
}

/// Remove identical adjacent text blocks separated by blank lines.
///
/// After a CRDT merge, both sides may independently append the same content
/// (e.g., a `### Re:` section), resulting in duplicate adjacent blocks.
/// This pass deduplicates blocks with ≥1 non-empty line, exempting structural
/// blocks (thematic breaks like `---`) that may legitimately repeat.
pub fn dedup_adjacent_blocks(text: &str) -> String {
    let blocks: Vec<&str> = text.split("\n\n").collect();
    if blocks.len() < 2 {
        return text.to_string();
    }

    let mut result: Vec<&str> = Vec::with_capacity(blocks.len());
    for block in &blocks {
        let trimmed = block.trim();
        let non_empty_lines = trimmed.lines().filter(|l| !l.trim().is_empty()).count();
        if non_empty_lines >= 1
            && !is_structural_block(trimmed)
            && let Some(prev) = result.last()
            && prev.trim() == trimmed
        {
            eprintln!(
                "[crdt] dedup: removed duplicate block ({} lines)",
                non_empty_lines
            );
            continue;
        }
        result.push(*block);
    }

    result.join("\n\n")
}

/// Returns true for blocks that may legitimately repeat adjacent to themselves.
/// Currently covers thematic break markers (`---`, `***`, `___`).
fn is_structural_block(trimmed: &str) -> bool {
    let mut lines = trimmed.lines();
    let first = match lines.next() {
        Some(l) => l.trim(),
        None => return false,
    };
    if lines.next().is_some() {
        return false;
    }
    first.len() >= 3 && first.chars().all(|c| c == '-' || c == '*' || c == '_')
}

/// `#crdtmergeguard` — bytes below which [`guard_merge_growth`] never trips, so
/// small documents (where framing/whitespace deltas are proportionally large)
/// are unaffected. The runaway-duplicate wedge grew the buffer into the
/// megabytes/gigabytes, far above this floor.
const CRDT_MERGE_GROWTH_FLOOR_BYTES: usize = 64 * 1024;

/// `#crdtmergeguard` — slack added to the `ours + theirs` upper bound so a
/// legitimately content-adding merge (plus minor framing normalization) is never
/// mistaken for runaway duplication.
const CRDT_MERGE_GROWTH_MARGIN_BYTES: usize = 4 * 1024;

/// `#crdtmergeguard` — fail closed when a merge output is pathologically larger
/// than its inputs, the signature of runaway duplicate accumulation.
///
/// A conflict-free 3-way merge is `base + ours_additions + theirs_additions`,
/// which can never legitimately exceed `len(ours) + len(theirs)` (each side
/// already contains the base). An output beyond that bound means duplicates are
/// accreting — the non-adjacent / mirror-ordered duplicates that
/// [`dedup_adjacent_blocks`] cannot collapse. Adopting such a result balloons the
/// CRDT buffer merge-after-merge and pegs the merge authority's CPU (the observed
/// 1.7 GB / 111% controller wedge). Failing closed keeps the prior authoritative
/// text and routes the caller to its fallback, so the buffer cannot grow
/// unbounded even if a new divergence slips past the upstream (baseline / cell
/// identity) fixes.
fn guard_merge_growth(merged: String, ours_text: &str, theirs_text: &str) -> Result<String> {
    let bound = ours_text
        .len()
        .saturating_add(theirs_text.len())
        .saturating_add(CRDT_MERGE_GROWTH_MARGIN_BYTES);
    if merged.len() > CRDT_MERGE_GROWTH_FLOOR_BYTES && merged.len() > bound {
        eprintln!(
            "[crdt] merge growth guard tripped (#crdtmergeguard): merged {} bytes > bound {} bytes (ours={}, theirs={})",
            merged.len(),
            bound,
            ours_text.len(),
            theirs_text.len(),
        );
        anyhow::bail!(
            "crdt merge growth guard tripped (#crdtmergeguard): merged {} bytes exceeds bound {} bytes (ours={}, theirs={}); refusing a runaway-duplicate merge that would balloon the buffer",
            merged.len(),
            bound,
            ours_text.len(),
            theirs_text.len(),
        );
    }
    Ok(merged)
}

/// Compact a CRDT state by re-encoding (GC tombstones where possible).
pub fn compact(state: &[u8]) -> Result<Vec<u8>> {
    let doc = CrdtDoc::decode_state(state)?;
    Ok(doc.encode_state())
}

/// Count the number of bytes in the common prefix of two strings.
fn common_prefix_len(a: &str, b: &str) -> usize {
    a.bytes().zip(b.bytes()).take_while(|(x, y)| x == y).count()
}

/// Round `idx` down to the nearest UTF-8 character boundary in `s`.
///
/// `common_prefix_len` counts raw bytes, so its result can land inside a
/// multi-byte character whenever the two sides diverge mid-character. Any
/// caller that uses such a count as a slice index must floor it first, or the
/// slice panics.
fn floor_char_boundary(s: &str, idx: usize) -> usize {
    if idx >= s.len() {
        return s.len();
    }
    let mut idx = idx;
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

/// Count the number of bytes in the common suffix of two strings.
fn common_suffix_len(a: &str, b: &str) -> usize {
    a.bytes()
        .rev()
        .zip(b.bytes().rev())
        .take_while(|(x, y)| x == y)
        .count()
}

/// Edit operation for replaying diffs onto a CRDT text.
#[derive(Debug)]
enum EditOp {
    Retain(u32),
    Delete(u32),
    Insert(String),
}

/// Bytes past which a differing component body is one exact span splice.
///
/// A line Myers of a changed queue stays intact. A megabyte exchange keeps
/// the shared prefix and suffix and replaces only the changed middle. That
/// still transforms `from` into `to`. It is not a character Myers. Replacing
/// the whole body would insert both full copies when two replicas edit
/// different regions.
const COMPONENT_BODY_MYERS_MAX_BYTES: usize = 64 * 1024;

/// Compute edit operations to transform `from` into `to`.
///
/// A large document with the same top-level component sequence retains each
/// unchanged component and line-diffs only a small changed body. Anything
/// else keeps the line Myers. The script is exact either way.
fn compute_edit_ops(from: &str, to: &str) -> Vec<EditOp> {
    if (from.len() > COMPONENT_BODY_MYERS_MAX_BYTES || to.len() > COMPONENT_BODY_MYERS_MAX_BYTES)
        && let Some(ops) = component_scoped_edit_ops(from, to)
    {
        return ops;
    }
    line_myers_edit_ops(from, to)
}

/// Per-component edit script when both sides name the same components in order.
///
/// An unstructured buffer (no `<!-- agent: -->` node) returns `None` so a
/// large deletion keeps the line Myers that `#sessionactorspin` asserts.
fn component_scoped_edit_ops(from: &str, to: &str) -> Option<Vec<EditOp>> {
    let from_nodes = segment_into_nodes(from).ok()?;
    let to_nodes = segment_into_nodes(to).ok()?;
    if from_nodes.len() != to_nodes.len() {
        return None;
    }
    if !from_nodes
        .iter()
        .any(|node| node.component_name().is_some())
    {
        return None;
    }
    if from_nodes
        .iter()
        .zip(&to_nodes)
        .any(|(left, right)| left.component_name() != right.component_name())
    {
        return None;
    }
    let mut ops = Vec::new();
    for (left, right) in from_nodes.iter().zip(&to_nodes) {
        append_span_ops(&mut ops, left.text(), right.text())?;
    }
    Some(ops)
}

/// Exact ops for one component or interstitial span.
fn append_span_ops(ops: &mut Vec<EditOp>, from: &str, to: &str) -> Option<()> {
    if from == to {
        push_edit_op(ops, EditOp::Retain(u32::try_from(from.len()).ok()?));
        return Some(());
    }
    if from.len() <= COMPONENT_BODY_MYERS_MAX_BYTES && to.len() <= COMPONENT_BODY_MYERS_MAX_BYTES {
        for op in line_myers_edit_ops(from, to) {
            push_edit_op(ops, op);
        }
        return Some(());
    }
    append_changed_span_ops(ops, from, to)
}

/// Retain the shared ends of a large body and replace only the middle.
///
/// Prefix and suffix are byte lengths on UTF-8 boundaries in both strings,
/// and the suffix is taken from what the prefix did not already cover.
fn append_changed_span_ops(ops: &mut Vec<EditOp>, from: &str, to: &str) -> Option<()> {
    let prefix = shared_boundary_prefix(from, to);
    let from_rest = &from[prefix..];
    let to_rest = &to[prefix..];
    let suffix = shared_boundary_suffix(from_rest, to_rest);
    let from_mid = &from_rest[..from_rest.len() - suffix];
    let to_mid = &to_rest[..to_rest.len() - suffix];
    if prefix > 0 {
        push_edit_op(ops, EditOp::Retain(u32::try_from(prefix).ok()?));
    }
    if !from_mid.is_empty() {
        push_edit_op(ops, EditOp::Delete(u32::try_from(from_mid.len()).ok()?));
    }
    if !to_mid.is_empty() {
        push_edit_op(ops, EditOp::Insert(to_mid.to_string()));
    }
    if suffix > 0 {
        push_edit_op(ops, EditOp::Retain(u32::try_from(suffix).ok()?));
    }
    Some(())
}

fn shared_boundary_prefix(from: &str, to: &str) -> usize {
    let mut prefix = common_prefix_len(from, to);
    loop {
        let next = floor_char_boundary(from, floor_char_boundary(to, prefix));
        if next == prefix {
            return prefix;
        }
        prefix = next;
    }
}

fn shared_boundary_suffix(from: &str, to: &str) -> usize {
    let mut suffix = common_suffix_len(from, to);
    loop {
        let next = suffix_on_char_boundary(from, suffix_on_char_boundary(to, suffix));
        if next == suffix {
            return suffix;
        }
        suffix = next;
    }
}

/// Largest suffix of `s` no longer than `suffix` that starts on a char boundary.
fn suffix_on_char_boundary(s: &str, mut suffix: usize) -> usize {
    if suffix > s.len() {
        suffix = s.len();
    }
    while suffix > 0 && !s.is_char_boundary(s.len() - suffix) {
        suffix -= 1;
    }
    suffix
}

fn push_edit_op(ops: &mut Vec<EditOp>, op: EditOp) {
    match (ops.last_mut(), op) {
        (Some(EditOp::Retain(len)), EditOp::Retain(add)) => *len += add,
        (Some(EditOp::Delete(len)), EditOp::Delete(add)) => *len += add,
        (Some(EditOp::Insert(existing)), EditOp::Insert(add)) => existing.push_str(&add),
        (_, op) => ops.push(op),
    }
}

/// Line Myers folded into retain, delete, and insert runs.
fn line_myers_edit_ops(from: &str, to: &str) -> Vec<EditOp> {
    use similar::{ChangeTag, TextDiff};

    let diff = TextDiff::from_lines(from, to);
    let mut ops = Vec::new();
    for change in diff.iter_all_changes() {
        match change.tag() {
            ChangeTag::Equal => {
                push_edit_op(&mut ops, EditOp::Retain(change.value().len() as u32));
            }
            ChangeTag::Delete => {
                push_edit_op(&mut ops, EditOp::Delete(change.value().len() as u32));
            }
            ChangeTag::Insert => {
                push_edit_op(&mut ops, EditOp::Insert(change.value().to_string()));
            }
        }
    }
    ops
}

/// A real editor operation captured from the editor's change event
/// (`DocumentListener.documentChanged` / `onDidChangeTextDocument`),
/// expressed as an absolute-offset mutation in **byte** units — consistent
/// with the byte-offset cursor convention used throughout this module's Yrs
/// apply path ([`apply_ops`]).
///
/// A replacement (the editor reports an old fragment + a new fragment at the
/// same offset) is captured as a [`EditorOp::Delete`] of the old length
/// followed by an [`EditorOp::Insert`] of the new text at the same offset; the
/// reporter is responsible for that split so replay stays a flat, ordered
/// sequence. Ops are recorded and replayed in the order the editor performed
/// them, so each op's offset is absolute against the document state *after* all
/// prior ops in the sequence (exactly how the editor's own events behave).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum EditorOp {
    /// Insert `text` at byte `offset`.
    Insert { offset: usize, text: String },
    /// Delete `len` bytes starting at byte `offset`.
    Delete { offset: usize, len: usize },
}

/// Byte-level `ops.log` summary for an ordered editor-op burst.
///
/// One vocabulary, two receipts (`#opcaptureliveread`): the batch producer
/// (`agent_doc_record_editor_ops_json`) and the merge consumer
/// (`editor_ops_for_base accepted=true`) both render their burst through this, so
/// `verify-op-capture --expect-cafe-demo` can read the non-ASCII byte contract off
/// either. Before this was shared, only the ONE-OP producer carried per-op bytes,
/// which made cafe-demo mode unsatisfiable on the batch path the JetBrains
/// `TypingTracker` actually drives — the same false negative
/// `#opcaptureverifybatchproducer` fixed for plain mode, left in place here.
///
/// Byte counts and an `insert_non_ascii` flag only; never inserted text.
pub fn summarize_editor_ops_for_log(ops: &[EditorOp]) -> String {
    let mut offsets = Vec::new();
    let mut delete_bytes = 0usize;
    let mut insert_bytes = 0usize;
    let mut insert_non_ascii = false;
    for op in ops {
        match op {
            EditorOp::Insert { offset, text } => {
                offsets.push(offset.to_string());
                insert_bytes = insert_bytes.saturating_add(text.len());
                insert_non_ascii |= !text.is_ascii();
            }
            EditorOp::Delete { offset, len } => {
                offsets.push(offset.to_string());
                delete_bytes = delete_bytes.saturating_add(*len);
            }
        }
    }
    format!(
        "offsets={} delete_bytes={delete_bytes} insert_bytes={insert_bytes} insert_non_ascii={insert_non_ascii}",
        offsets.join(","),
    )
}

/// Replay captured editor ops onto `base`, reconstructing the editor's final
/// text. Ops apply in sequence with each offset absolute against the running
/// buffer (matching the editor's own event semantics).
///
/// Returns `None` if any op is out of bounds or would land on a non-UTF-8
/// char boundary — the caller treats `None` as "these ops are stale or
/// misaligned, fall back to the text diff" (the `#qnodemerge4` safety gate).
/// Returning the reconstructed text lets the merge assert it equals the
/// editor-observed `theirs` before trusting the ops.
pub fn replay_editor_ops(base: &str, ops: &[EditorOp]) -> Option<String> {
    let mut buf = base.to_string();
    for op in ops {
        apply_editor_op_to_text(&mut buf, op)?;
    }
    Some(buf)
}

/// Visit every replay state of `ops` from `base`: `base` itself, then the text
/// after each op, in order (`#keylogrebase`). `visit` returns `false` to stop
/// early. Returns `false` when an op does not apply (stale or misaligned ops),
/// in which case the states already visited are the valid prefix.
pub fn for_each_editor_replay_state(
    base: &str,
    ops: &[EditorOp],
    visit: &mut dyn FnMut(&str) -> bool,
) -> bool {
    let mut buf = base.to_string();
    if !visit(&buf) {
        return true;
    }
    for op in ops {
        if apply_editor_op_to_text(&mut buf, op).is_none() {
            return false;
        }
        if !visit(&buf) {
            return true;
        }
    }
    true
}

/// Replay work [`editor_ops_in_flight_over_visible`] may spend on one
/// observation, in bytes moved or hashed (`#inflighttypinghold`). The scan is
/// quadratic in the pending suffix, and the controller re-derives it on every
/// relay change, so it is bounded: past the budget the scan stops and reports
/// no evidence, the direction that never holds a write. Shorter suffixes are
/// tried first, so a budget-truncated scan still finds the newest burst.
pub const EDITOR_OPS_IN_FLIGHT_SCAN_BUDGET_BYTES: usize = 256 * 1024 * 1024;

/// Where the editor's attested op epoch stands relative to `visible`, the text
/// the relay canonical holds right now (`#clobberfollowups`,
/// `#inflighttypinghold`).
///
/// Returns `Some(k)` when `visible` is a prefix state of the epoch: the ops
/// `ops[..k]` already reached the relay and `ops[k..]` are attested typing
/// whose delta has not, i.e. replaying `ops[k..]` over `visible` reproduces the
/// epoch's attested tip (`tip_hash`). A write over `visible` now would replace
/// a cut that lacks that typing, which then arrives over the replaced text and
/// is quarantined.
///
/// `k == 0` is the original `#clobberfollowups` shape (the epoch is based on
/// exactly `visible`) and additionally requires `base_hash` to name `visible`.
/// `k > 0` is the mid-epoch shape: an earlier burst of the same epoch already
/// landed, so the visible text sits inside the epoch and its base is no
/// longer visible. There the attested tip is the proof.
///
/// Never evidence (returns `None`): an epoch without lineage (`tip_hash`
/// empty), no ops, a tip that IS the visible text (everything landed), or ops
/// that do not replay from `visible` to the tip. Shorter pending suffixes are
/// tried first; the in-flight burst is normally the newest one.
pub fn editor_ops_in_flight_over_visible(
    visible: &str,
    base_hash: &str,
    tip_hash: &str,
    ops: &[EditorOp],
    content_hash: impl Fn(&str) -> String,
) -> Option<usize> {
    if tip_hash.is_empty() || ops.is_empty() {
        return None;
    }
    let visible_hash = content_hash(visible);
    if tip_hash.eq_ignore_ascii_case(&visible_hash) {
        return None;
    }
    let visible_is_base = base_hash.eq_ignore_ascii_case(&visible_hash);
    let mut spent = 0usize;
    for pending_from in (0..ops.len()).rev() {
        if pending_from == 0 && !visible_is_base {
            break;
        }
        let suffix = &ops[pending_from..];
        spent = spent.saturating_add(visible.len().saturating_mul(suffix.len() + 1));
        if spent > EDITOR_OPS_IN_FLIGHT_SCAN_BUDGET_BYTES {
            return None;
        }
        let Some(replayed) = replay_editor_ops(visible, suffix) else {
            continue;
        };
        if content_hash(&replayed).eq_ignore_ascii_case(tip_hash) {
            return Some(pending_from);
        }
    }
    None
}

/// Text the operator's own editor ops inserted and that still survives the
/// later ops of the same burst, as contiguous runs in document order
/// (`#retypestruck`).
///
/// Unlike [`replay_editor_ops`] this needs no base text: it tracks only the
/// bytes the ops themselves typed or pasted, so it stays exact when the epoch's
/// base is not a text the caller holds (the editor's epoch base routinely lags
/// or leads the committed snapshot). Consecutive keystroke batches at adjacent
/// offsets coalesce into one run; a later delete (backspace, selection
/// replacement) trims the runs it overlaps. Base text the ops deleted is never
/// reported, so a run is evidence of operator authorship only.
pub fn editor_ops_inserted_runs(ops: &[EditorOp]) -> Vec<String> {
    // (start offset in the running document, inserted text)
    let mut runs: Vec<(usize, String)> = Vec::new();
    for op in ops {
        match op {
            EditorOp::Insert { offset, text } => {
                if text.is_empty() {
                    continue;
                }
                let at = *offset;
                let host = runs.iter().position(|(start, run)| {
                    *start <= at && at <= start + run.len() && run.is_char_boundary(at - start)
                });
                for (index, (start, _)) in runs.iter_mut().enumerate() {
                    if Some(index) != host && *start >= at {
                        *start += text.len();
                    }
                }
                match host {
                    Some(index) => {
                        let (start, run) = &mut runs[index];
                        let local = at - *start;
                        run.insert_str(local, text);
                    }
                    None => runs.push((at, text.clone())),
                }
            }
            EditorOp::Delete { offset, len } => {
                if *len == 0 {
                    continue;
                }
                let del_start = *offset;
                let Some(del_end) = offset.checked_add(*len) else {
                    continue;
                };
                for (start, run) in runs.iter_mut() {
                    let run_end = *start + run.len();
                    let cut_start = del_start.max(*start);
                    let cut_end = del_end.min(run_end);
                    if cut_start < cut_end {
                        let local_start = cut_start - *start;
                        let local_end = cut_end - *start;
                        if run.is_char_boundary(local_start) && run.is_char_boundary(local_end) {
                            run.replace_range(local_start..local_end, "");
                        } else {
                            // A delete splitting a multi-byte char cannot be
                            // tracked exactly; drop the run rather than guess.
                            run.clear();
                        }
                    }
                    if *start >= del_end {
                        *start -= *len;
                    } else if *start > del_start {
                        *start = del_start;
                    }
                }
                runs.retain(|(_, run)| !run.is_empty());
            }
        }
    }
    runs.sort_by_key(|(start, _)| *start);
    runs.into_iter().map(|(_, run)| run).collect()
}

/// Apply one captured editor operation to its running text revision.
///
/// Kept crate-visible so lineage-sensitive merge policy can inspect the exact
/// intermediate revisions without reimplementing editor offset semantics.
pub(crate) fn apply_editor_op_to_text(buf: &mut String, op: &EditorOp) -> Option<()> {
    match op {
        EditorOp::Insert { offset, text } => {
            if *offset > buf.len() || !buf.is_char_boundary(*offset) {
                return None;
            }
            buf.insert_str(*offset, text);
        }
        EditorOp::Delete { offset, len } => {
            let end = offset.checked_add(*len)?;
            if end > buf.len() || !buf.is_char_boundary(*offset) || !buf.is_char_boundary(end) {
                return None;
            }
            buf.replace_range(*offset..end, "");
        }
    }
    Some(())
}

/// Apply captured editor ops directly to a Yrs text type, in order, as
/// absolute-offset mutations (insert@offset / remove len@offset). This feeds
/// the editor's *real* operation sequence into the CRDT so a concurrent agent
/// edit merges against the user's actual edit boundaries rather than against a
/// Myers-diff reconstruction (`#qnodemerge4`). Offsets are byte offsets,
/// consistent with [`apply_ops`]. Callers must validate the ops with
/// [`replay_editor_ops`] first; this assumes in-bounds, char-aligned offsets.
fn apply_editor_ops_lazily(t: &mut TextCrdt, ops: &[EditorOp]) {
    for op in ops {
        match op {
            EditorOp::Insert { offset, text: s } => {
                let cur = t.text();
                let char_idx = byte_to_char(&cur, *offset);
                t.insert_str(char_idx, s);
            }
            EditorOp::Delete { offset, len } => {
                let cur = t.text();
                let start_char = byte_to_char(&cur, *offset);
                let end_char = byte_to_char(&cur, *offset + *len);
                delete_char_range(t, start_char, end_char);
            }
        }
    }
}

/// Tombstone the visible characters `[start_char, end_char)` in ONE projection.
///
/// `#sessionactorspin`: `TextCrdt::delete` re-projects the whole origin tree
/// (`ordered_ids`, O(n log n) over every element) on each call, so deleting a
/// range one character at a time is quadratic in the document size. A
/// compaction that removes ~73 KB of exchange history while a stale write is
/// rebased over it (tasks/tools.md, 2026-10-12) turned one
/// `merge_by_component` call into a 10+ minute CPU burn on the supervisor's
/// session-actor thread, holding every queued document write behind it.
/// `delete_range` projects once and mints the same per-character tombstone
/// OpIds in the same order, so the CRDT state is identical.
fn delete_char_range(t: &mut TextCrdt, start_char: usize, end_char: usize) {
    if end_char > start_char {
        t.delete_range(start_char, end_char - start_char);
    }
}

/// Apply diff edit operations to a lazily [`TextCrdt`]. Offsets are byte-based
/// (line-diff boundaries, so char-aligned); each is converted to a char index
/// against the running buffer via [`byte_to_char`].
fn apply_ops_lazily(t: &mut TextCrdt, ops: &[EditOp]) {
    let mut byte_cursor: usize = 0;
    for op in ops {
        match op {
            EditOp::Retain(n) => byte_cursor += *n as usize,
            EditOp::Delete(n) => {
                let cur = t.text();
                let start_char = byte_to_char(&cur, byte_cursor);
                let end_char = byte_to_char(&cur, byte_cursor + *n as usize);
                delete_char_range(t, start_char, end_char);
                // byte_cursor stays — content shifted left.
            }
            EditOp::Insert(s) => {
                let cur = t.text();
                let char_idx = byte_to_char(&cur, byte_cursor);
                t.insert_str(char_idx, s);
                byte_cursor += s.len();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `#looseends`: the retired open-work count token
    /// (`(1 decision, 1 running)`) is projection. The merge keyer gives the
    /// counted row and the bare row one key, so preflight clearing it
    /// (`#looseends`) and an operator edit of the same row stay one
    /// cell.
    #[test]
    fn open_count_token_is_not_part_of_a_merge_key() {
        for (bare, counted) in [
            (
                "- ### 🙋 [from:recovery key=q-0e29d5fdf1c4-restore] follow up: operator: Decide whether to keep it. [operator-verify] [#q-0e29d5fdf1c4]",
                "- ### 🙋 (1 decision, 1 running) [from:recovery key=q-0e29d5fdf1c4-restore] follow up: operator: Decide whether to keep it. [operator-verify] [#q-0e29d5fdf1c4]",
            ),
            (
                "- ### free text work",
                "- ### (2 actions, 1 blocked) free text work",
            ),
            (
                "- 🚧 [#subagent:x#1] do [#foo]",
                "- 🚧 [#subagent:x#1] (1 running) do [#foo]",
            ),
        ] {
            assert_eq!(normalize_item_text(counted), normalize_item_text(bare));
            assert_eq!(list_item_key(counted), list_item_key(bare), "{counted}");
        }
    }

    /// `#treetopglyph`: a row's binary-owned tree glyph (`🗑️` inside a
    /// strike, `🔒` after the projection prefix) is projection. The merge
    /// keyer gives the marked and the bare row one key, so a glyph re-render
    /// and an operator edit of the same row stay one cell.
    #[test]
    fn tree_glyph_is_not_part_of_a_merge_key() {
        for (bare, marked) in [
            (
                "- ### 🙋 follow up: operator: Decide whether to keep it. [operator-verify] [#q-0e29d5fdf1c4]",
                "- ### 🙋 🔒 follow up: operator: Decide whether to keep it. [operator-verify] [#q-0e29d5fdf1c4]",
            ),
            (
                "- ### ~~Fix the parser. ⟦published⟧~~",
                "- ### ~~🗑\u{fe0f} Fix the parser. ⟦published⟧~~",
            ),
            ("  - ~~do [#foo]~~", "  - ~~🗑 do [#foo]~~"),
            (
                "- 🚧 [#subagent:x#1] do [#foo]",
                "- 🚧 [#subagent:x#1] 🔒 do [#foo]",
            ),
        ] {
            assert_eq!(normalize_item_text(marked), normalize_item_text(bare));
            assert_eq!(list_item_key(marked), list_item_key(bare), "{marked}");
        }
    }

    /// Deleting a word from a typed row: tasks/agent-doc/agent-doc-bugs.md, 2026-11-21. The
    /// operator typed a nested queue row, deleted a word, and typed a
    /// different one while `queue consume --ack-text` struck a sibling leaf.
    /// Merging the agent's strike (ours, still holding the settled spelling)
    /// with the operator's deletion (theirs) read the shorter spelling as an
    /// unfinished typing fragment of the base row and dropped it, while the
    /// operator's removal of the base row also landed: the row vanished, and
    /// the recovery paths that restore operator text re-added stale spellings
    /// as sibling rows. Every step of type → delete a word → type a different
    /// word keeps exactly the operator's newest spelling, with or without a
    /// concurrent agent strike.
    #[test]
    fn typingfork_deleting_a_word_never_drops_the_edited_queue_row() {
        let doc = |exchange: &str, typing: &str, struck: bool| {
            let (parent, leaf) = if struck {
                (
                    "  - ~~follow up on an action item: agent: test-first triage of the conflicting branches~~\n",
                    "      - ~~Should we integrate these?~~\n",
                )
            } else {
                (
                    "  - follow up on an action item: agent: test-first triage of the conflicting branches\n",
                    "      - Should we integrate these?\n",
                )
            };
            format!(
                concat!(
                    "---\nagent_doc_format: template\n---\n\n",
                    "<!-- agent:exchange patch=append -->\n❯ Keep going.\n{}<!-- /agent:exchange -->\n\n",
                    "<!-- agent:queue go -->\n",
                    "- ### 🙋 follow up on an action item from queue item “Prune the worktrees.”: operator: decide [operator-verify]\n",
                    "  - 🙋 follow up on an action item: operator: decide whether to integrate the publish patch\n",
                    "    - Should we integrate it?\n",
                    "{}{}{}",
                    "<!-- /agent:queue -->\n",
                ),
                exchange, typing, parent, leaf,
            )
        };
        let row = |text: &str| {
            format!("      - Complete integration. Ensure full lazily family parity. {text}\n")
        };
        let echo = "> **Queue prompt:** Should we integrate these?\n\n";
        // Type, delete ` + lazily`, then type a different word.
        let spellings = [
            row("Including lazily-spec + lazily"),
            row("Including lazily-spec"),
            row("Including lazily-spec + formal"),
            row("Including lazily-spec + lazily-formal + the lazily implementations."),
        ];
        for step in spellings.windows(2) {
            let (settled, edited) = (&step[0], &step[1]);
            for (agent_exchange, agent_struck) in [("", false), ("", true), (echo, true)] {
                let base = doc("", settled, false);
                let ours = doc(agent_exchange, settled, agent_struck);
                let theirs = doc(agent_exchange, edited, agent_struck);
                let state = CrdtDoc::from_text(&base).encode_state();
                for merged in [
                    merge_by_component(Some(&state), &ours, &theirs).unwrap(),
                    merge_by_component(Some(&state), &theirs, &ours).unwrap(),
                ] {
                    let rows: Vec<&str> = merged
                        .lines()
                        .filter(|line| line.contains("Complete integration."))
                        .collect();
                    assert_eq!(
                        rows,
                        vec![edited.trim_end_matches('\n')],
                        "{settled:?} -> {edited:?} must keep exactly the edited row:\n{merged}"
                    );
                    let leaf = if agent_struck {
                        "      - ~~Should we integrate these?~~\n"
                    } else {
                        "      - Should we integrate these?\n"
                    };
                    assert_eq!(merged.matches(leaf).count(), 1, "{merged}");
                }
            }
        }

        // An unfinished fragment absent from the base still collapses into
        // the longer spelling it continues.
        let base = doc("", "", false);
        let state = CrdtDoc::from_text(&base).encode_state();
        let merged = merge_by_component(
            Some(&state),
            &doc("", &row("Including lazily-spec"), false),
            &doc("", &row("Including lazily-spec + lazily"), false),
        )
        .unwrap();
        let rows: Vec<&str> = merged
            .lines()
            .filter(|line| line.contains("Complete integration."))
            .collect();
        assert_eq!(
            rows,
            vec![row("Including lazily-spec + lazily").trim_end_matches('\n')],
            "{merged}"
        );
    }

    /// `#dupstrike` fixture: the 2026-11-21 08:09Z queue of
    /// tasks/agent-doc/agent-doc-bugs.md, reduced. The Waiting-on-you tree's
    /// rows all carry their item's `[#id]`, so the queue holds duplicate merge
    /// keys and the keyed reconcile declines for every cut of this document.
    fn dupstrike_queue(parent_struck: bool, leaf_struck: bool, typed: &str) -> String {
        let strike = |struck: bool, indent: &str, text: &str| {
            if struck {
                format!("{indent}- ~~{text}~~\n")
            } else {
                format!("{indent}- {text}\n")
            }
        };
        format!(
            concat!(
                "<!-- agent:queue go -->\n",
                "- ### 🙋 follow up on an action item from queue item “Prune the worktrees.”: operator: decide [operator-verify]\n",
                "  - 🙋 follow up on an action item: operator: decide whether to land the publish-token patch\n",
                "    - Should we integrate it?\n",
                "      - Complete integration. Ensure full lazily family parity.{}\n",
                "{}{}",
                "  - 🙋 follow up on an action item: operator: decide whether to commit the regenerated tsift files\n",
                "- ### Waiting on you — answer by adding a child line under an item <!-- agent-doc:waiting-on-you -->\n",
                "  - [#ghrecvpolicypark] Decide whether backlog #ghrecvpolicy stays open\n",
                "    - **Next:** you — reply under this item [#ghrecvpolicypark]\n",
                "    - **Response:** Decide whether backlog #ghrecvpolicy stays open [#ghrecvpolicypark]\n",
                "<!-- /agent:queue -->\n",
            ),
            typed,
            strike(
                parent_struck,
                "  ",
                "follow up on an action item: agent: test-first triage of the conflicting branches",
            ),
            strike(leaf_struck, "      ", "Should we integrate these?"),
        )
    }

    /// `#dupstrike`: tasks/agent-doc/agent-doc-bugs.md, 2026-11-21 08:09:13Z.
    /// `queue consume --ack-text` struck a nested leaf and its parent while the
    /// operator typed in another row of the same queue. The typing hold retained
    /// the strike, the retry re-derived the same strike over the newer cut, and
    /// `deferred_write_composed` merged the two retained targets over the
    /// original cut. That queue body holds duplicate keys (the Waiting-on-you
    /// rows share `[#ghrecvpolicypark]`), so the keyed reconcile declined and
    /// the body fell to the line-diff CRDT merge, which read the two identical
    /// strikes as two independent inserts: `      - ~~Should we integrate
    /// these?~~` landed twice. A strike is idempotent per row: composing any
    /// two cuts that struck the same row keeps exactly one struck row, and the
    /// operator's typing survives.
    #[test]
    fn dupstrike_composing_two_retained_strikes_never_doubles_the_row() {
        let base = dupstrike_queue(false, false, "");
        let state = CrdtDoc::from_text(&base).encode_state();
        let typed = " Including lazily-spec";
        // The retained strike and its re-derived retry are the same operation:
        // `--ack-text` with a nest vector strikes the leaf and its parent, a
        // leaf ack strikes only the leaf. The retry is derived over the newer
        // cut, so it may carry the operator's typing.
        let pairs = [(true, true), (false, true)]
            .into_iter()
            .flat_map(|(parent, leaf)| {
                [
                    (
                        dupstrike_queue(parent, leaf, ""),
                        dupstrike_queue(parent, leaf, typed),
                    ),
                    (
                        dupstrike_queue(parent, leaf, ""),
                        dupstrike_queue(parent, leaf, ""),
                    ),
                ]
            })
            .collect::<Vec<_>>();
        let count = |merged: &str, line: &str| merged.lines().filter(|l| *l == line).count();
        for (ours, theirs) in &pairs {
            for merged in [
                merge_one_component("queue", Some(&base), ours, theirs).unwrap(),
                merge_one_component("queue", Some(&base), theirs, ours).unwrap(),
                merge(Some(&state), ours, theirs).unwrap(),
                merge(Some(&state), theirs, ours).unwrap(),
            ] {
                let leaf = count(&merged, "      - ~~Should we integrate these?~~")
                    + count(&merged, "      - Should we integrate these?");
                assert_eq!(leaf, 1, "the leaf must survive exactly once:\n{merged}");
                let parent = merged
                    .lines()
                    .filter(|l| l.contains("test-first triage of the conflicting branches"))
                    .count();
                assert_eq!(parent, 1, "the parent must survive exactly once:\n{merged}");
                if theirs.contains(typed) {
                    assert!(merged.contains(typed), "operator typing lost:\n{merged}");
                }
            }
        }
    }

    /// `#dupstrike` controls: the strike guard only removes copies no input
    /// accounts for. Two distinct base rows with the same text, each struck by
    /// one side, are two rows; both sides adding the same struck row is one.
    #[test]
    fn dupstrike_guard_keeps_rows_an_input_accounts_for() {
        let doc = |a: &str, b: &str| {
            format!("<!-- agent:queue -->\n- {a}\n- keep me\n- {b}\n<!-- /agent:queue -->\n")
        };
        let base = doc("do it", "do it");
        let state = CrdtDoc::from_text(&base).encode_state();
        let merged = merge(
            Some(&state),
            &doc("~~do it~~", "do it"),
            &doc("do it", "~~do it~~"),
        )
        .unwrap();
        assert_eq!(merged.matches("- ~~do it~~\n").count(), 2, "{merged}");

        let base = "<!-- agent:queue -->\n- keep me\n<!-- /agent:queue -->\n";
        let state = CrdtDoc::from_text(base).encode_state();
        let added = "<!-- agent:queue -->\n- keep me\n- ~~done~~\n<!-- /agent:queue -->\n";
        let added_typed =
            "<!-- agent:queue -->\n- keep me typed\n- ~~done~~\n<!-- /agent:queue -->\n";
        let merged = merge(Some(&state), added, added_typed).unwrap();
        assert_eq!(merged.matches("- ~~done~~\n").count(), 1, "{merged}");
        assert!(merged.contains("- keep me typed\n"), "{merged}");
    }

    /// `#inflighttypinghold`: the identity "hash" lets the tests name texts
    /// directly; the rule only ever compares hashes for equality.
    fn identity_hash(text: &str) -> String {
        text.to_string()
    }

    /// `#inflighttypinghold`: one epoch, two bursts. The visible text is the
    /// base (nothing landed), mid-epoch (the first burst landed), or the tip
    /// (everything landed); only the first two hold, and each names where the
    /// unlanded typing starts.
    #[test]
    fn inflighttypinghold_visible_prefix_state_of_the_epoch_is_held() {
        let base = "# Doc\n\n- [ ] task\n";
        let ops = vec![
            EditorOp::Insert {
                offset: base.len(),
                text: "- [ ] first burst\n".to_string(),
            },
            EditorOp::Insert {
                offset: base.len() + "- [ ] first burst\n".len(),
                text: "- [ ] second".to_string(),
            },
            EditorOp::Insert {
                offset: base.len() + "- [ ] first burst\n- [ ] second".len(),
                text: " burst\n".to_string(),
            },
        ];
        let after_first = replay_editor_ops(base, &ops[..1]).unwrap();
        let tip = replay_editor_ops(base, &ops).unwrap();

        // `#clobberfollowups` shape: the epoch is based on exactly the visible text.
        assert_eq!(
            editor_ops_in_flight_over_visible(base, base, &tip, &ops, identity_hash),
            Some(0)
        );
        // Mid-epoch: the first burst landed, the second is in flight.
        assert_eq!(
            editor_ops_in_flight_over_visible(&after_first, base, &tip, &ops, identity_hash),
            Some(1)
        );
        // Everything landed: nothing is in flight.
        assert_eq!(
            editor_ops_in_flight_over_visible(&tip, base, &tip, &ops, identity_hash),
            None
        );
    }

    /// `#inflighttypinghold`: what is never evidence. An epoch without lineage,
    /// a tip the ops do not replay to from the visible text, a visible text that
    /// is not a state of the epoch, and the base shape whose base hash names a
    /// different text.
    #[test]
    fn inflighttypinghold_unattested_or_unreplayable_epochs_never_hold() {
        let base = "alpha\n";
        let ops = vec![
            EditorOp::Insert {
                offset: base.len(),
                text: "beta\n".to_string(),
            },
            EditorOp::Insert {
                offset: base.len() + "beta\n".len(),
                text: "gamma\n".to_string(),
            },
        ];
        let tip = replay_editor_ops(base, &ops).unwrap();
        assert_eq!(
            editor_ops_in_flight_over_visible(base, base, "", &ops, identity_hash),
            None,
            "an epoch without lineage is not evidence"
        );
        assert_eq!(
            editor_ops_in_flight_over_visible(base, base, "some other tip", &ops, identity_hash),
            None,
            "ops that do not replay to the attested tip are not evidence"
        );
        assert_eq!(
            editor_ops_in_flight_over_visible(
                "unrelated agent text\n",
                base,
                &tip,
                &ops,
                identity_hash
            ),
            None,
            "a visible text outside the epoch is not a prefix state"
        );
        assert_eq!(
            editor_ops_in_flight_over_visible(base, "not the base", &tip, &ops, identity_hash),
            None,
            "the whole epoch pending requires the base hash to name the visible text"
        );
        assert_eq!(
            editor_ops_in_flight_over_visible(base, base, &tip, &[], identity_hash),
            None
        );
    }

    /// `#sessionactorspin`: run `job` on a helper thread and fail if it has not
    /// returned within `budget`. The budget is a hang detector, not a
    /// benchmark: the linear path finishes in well under a second even in a debug
    /// build, while the per-character path it guards against needs hours here.
    fn finishes_within<T: Send + 'static>(
        budget: std::time::Duration,
        job: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(job());
        });
        rx.recv_timeout(budget).unwrap_or_else(|_| {
            panic!(
                "CRDT range deletion did not finish within {budget:?}: a per-character \
                 delete loop re-projects the whole document per character (#sessionactorspin)"
            )
        })
    }

    /// `#sessionactorspin` (tasks/tools.md, 2026-10-12): a stale frontmatter
    /// write was rebased over a compaction that removed ~73 KB of exchange
    /// history. The merge replayed that deletion one character at a time, each
    /// re-projecting the whole CRDT, and pinned the supervisor's session-actor
    /// thread at ~80% CPU for 10+ minutes. Deleting a large region must cost one
    /// projection per edit, not one per character.
    #[test]
    fn merge_rebasing_over_a_large_deletion_stays_linear() {
        let history = "- historical exchange line that the compaction removes\n".repeat(2_000);
        let header = "---\nagent: codex\n";
        let resume = "resume:\n  codex: stale-id\n";
        let base = format!("{header}{resume}---\n{history}");
        let ours = format!("{header}---\n{history}");
        let theirs = format!("{header}{resume}---\ncompacted\n");
        let merged = finishes_within(std::time::Duration::from_secs(60), move || {
            let base_state = CrdtDoc::from_text(&base).encode_state();
            merge(Some(&base_state), &ours, &theirs).expect("merge")
        });
        assert_eq!(merged, format!("{header}---\ncompacted\n"));
    }

    /// `#sessionactorspin`: the same quadratic loop lived in
    /// [`CrdtDoc::apply_edit`].
    #[test]
    fn apply_edit_large_deletion_stays_linear() {
        let history = "- historical exchange line that the compaction removes\n".repeat(2_000);
        let text = finishes_within(std::time::Duration::from_secs(60), move || {
            let doc = CrdtDoc::from_text(&format!("keep\n{history}tail\n"));
            doc.apply_edit(5, history.len() as u32, "");
            doc.to_text()
        });
        assert_eq!(text, "keep\ntail\n");
    }

    /// `#sessionactorspin`: one range deletion must leave exactly the CRDT a
    /// character-by-character deletion would, including how a concurrent insert
    /// from another replica merges around the tombstones.
    #[test]
    fn range_deletion_matches_per_character_deletion() {
        let base = TextCrdt::from_str(BASE_PEER, "alpha beta gamma delta");
        let mut per_char = base.fork(2);
        for _ in 6..17 {
            per_char.delete(6);
        }
        let mut ranged = base.fork(2);
        delete_char_range(&mut ranged, 6, 17);
        delete_char_range(&mut ranged, 3, 3);
        assert_eq!(ranged.text(), per_char.text());

        let mut concurrent = base.fork(1);
        concurrent.insert_str(11, "INSERTED ");
        per_char.merge(&concurrent);
        ranged.merge(&concurrent);
        assert_eq!(ranged.text(), per_char.text());
        assert_eq!(ranged.tombstone_count(), per_char.tombstone_count());
    }

    /// `#netadv7` fuzz crasher (minimized): a 9-byte `ADN1` container whose
    /// node count is `u32::MAX` used that count as a `Vec` capacity, asking the
    /// allocator for ~100 GB. It must be refused as truncated without
    /// allocating for nodes that cannot be present.
    #[test]
    fn multinode_decode_does_not_trust_the_node_count_for_allocation() {
        let mut bytes = MULTINODE_MAGIC.to_vec();
        bytes.push(1);
        bytes.extend_from_slice(&u32::MAX.to_le_bytes());
        let err = MultiNodeState::decode(&bytes).unwrap_err();
        assert!(err.to_string().contains("truncated"), "{err}");
        let migrated = MultiNodeState::decode_or_migrate(&bytes, "fallback\n");
        assert_eq!(migrated.to_text().unwrap(), "fallback\n");
    }

    /// `common_prefix_len` walks raw BYTES, so two sides that diverge *inside* a
    /// multi-byte character yield a prefix length that is not a char boundary.
    /// Slicing at it panicked in the project controller, which then closed the
    /// preflight connection without a response and wedged the document's queue.
    #[test]
    fn merge_survives_divergence_inside_multibyte_char() {
        // `❯` (E2 9D AF) and `❮` (E2 9D AE) share their first two bytes, so
        // the byte-wise common prefix stops one byte into the 3-byte character.
        let ours = "shared line\nprompt ❯ ours tail\n";
        let theirs = "shared line\nprompt ❮ theirs tail\n";

        let prefix = common_prefix_len(ours, theirs);
        assert_eq!(prefix, "shared line\nprompt ".len() + 2);
        assert!(
            !ours.is_char_boundary(prefix),
            "repro requires a non-boundary prefix, got {prefix}"
        );

        let merged = merge(None, ours, theirs).expect("merge must not panic mid-character");
        assert!(merged.contains("shared line"), "merged: {merged:?}");
    }

    #[test]
    fn floor_char_boundary_floors_into_multibyte_char() {
        let s = "ab❯"; // bytes: a b E2 9D AF
        assert_eq!(floor_char_boundary(s, 2), 2, "already a boundary");
        assert_eq!(floor_char_boundary(s, 3), 2, "one byte into the char");
        assert_eq!(floor_char_boundary(s, 4), 2, "two bytes into the char");
        assert_eq!(floor_char_boundary(s, 5), 5, "end of string");
        assert_eq!(floor_char_boundary(s, 99), s.len(), "past the end clamps");
        assert_eq!(floor_char_boundary("", 3), 0, "empty string");
    }

    #[test]
    fn roundtrip_text() {
        let content = "Hello, world!\nLine two.\n";
        let doc = CrdtDoc::from_text(content);
        assert_eq!(doc.to_text(), content);
    }

    /// `#idedeferredspin`: carrying text as encoded state builds no `TextCrdt`.
    #[test]
    fn encoded_state_round_trip_materializes_no_text_crdt() {
        for content in [
            "",
            "Hello, world!\nLine two.\n",
            "crlf\r\nline — ❯ 📥 ünïcödé\n",
        ] {
            let before = crdt_doc_materializations_on_this_thread();
            let state = CrdtDoc::from_text(content).encode_state();
            assert_eq!(state, content.as_bytes());
            assert_eq!(CrdtDoc::decode_state(&state).unwrap().to_text(), content);
            assert_eq!(crdt_doc_materializations_on_this_thread(), before);
        }
    }

    /// `#idedeferredspin`: a seed builds the same CRDT the eager constructor
    /// built, exactly once, on the first operation that needs CRDT identity.
    #[test]
    fn a_seeded_doc_materializes_the_eager_text_crdt_once_on_first_crdt_use() {
        let content = "alpha\nbeta — ❯\ngamma\n";
        let eager = TextCrdt::from_str(BASE_PEER, content);
        let doc = CrdtDoc::from_text(content);
        let before = crdt_doc_materializations_on_this_thread();
        assert_eq!(doc.version_vector(), eager.version_vector());
        let sorted_ops = |mut ops: Vec<lazily::TextOp>| {
            ops.sort_by_key(|op| op.id);
            ops
        };
        assert_eq!(
            sorted_ops(doc.delta_since(&lazily::TextVersionVector::new())),
            sorted_ops(eager.delta_since(&lazily::TextVersionVector::new())),
        );
        doc.apply_edit(6, 4, "BETA");
        assert_eq!(doc.to_text(), "alpha\nBETA — ❯\ngamma\n");
        assert_eq!(crdt_doc_materializations_on_this_thread(), before + 1);

        let mut ours = CrdtDoc::from_text(content);
        let theirs = CrdtDoc::from_text(content);
        theirs.apply_edit(0, 0, "zero\n");
        assert!(lazily::CrdtTree::merge_from(&mut ours, &theirs));
        assert_eq!(ours.to_text(), format!("zero\n{content}"));
    }

    #[test]
    fn lossless_tree_merge_gate_default_on_with_kill_switch() {
        let _guard = crate::document_cell::CELL_MERGE_ENV_LOCK.lock();
        unsafe {
            std::env::remove_var(LOSSLESS_MERGE_ENV);
        }
        assert!(lossless_tree_merge_enabled(), "absent ⇒ default ON");
        for v in ["1", "true", "on", "yes", "", "maybe"] {
            unsafe {
                std::env::set_var(LOSSLESS_MERGE_ENV, v);
            }
            assert!(lossless_tree_merge_enabled(), "{v:?} should stay ON");
        }
        for v in ["0", "false", "off", "no", "FALSE", " Off "] {
            unsafe {
                std::env::set_var(LOSSLESS_MERGE_ENV, v);
            }
            assert!(!lossless_tree_merge_enabled(), "{v:?} should kill (OFF)");
        }
        unsafe {
            std::env::remove_var(LOSSLESS_MERGE_ENV);
        }
    }

    /// The guarded flip is byte-transparent: a clean disjoint-component merge (where
    /// the tree is authoritative) yields exactly the causality-aware CRDT result, and
    /// a stale-side case (where the tree would diverge) still yields the CRDT result.
    /// Behavioral parity is what lets the flip default ON safely; the tree only
    /// *wins* when it byte-agrees, so no observable output changes.
    #[test]
    fn guarded_flip_preserves_merge_output_both_paths() {
        let _guard = crate::document_cell::CELL_MERGE_ENV_LOCK.lock();
        let base = "<!-- agent:status -->\nbase\n<!-- /agent:status -->\n\n<!-- agent:log -->\nbase log\n<!-- /agent:log -->\n";
        let state = CrdtDoc::from_text(base).encode_state();
        let ours = base.replace("base\n", "ours status\n");
        let theirs = base.replace("base log", "their log");
        // Flip ON vs OFF must produce identical bytes on a clean merge.
        unsafe {
            std::env::set_var(LOSSLESS_MERGE_ENV, "off");
        }
        let legacy = merge_by_component(Some(&state), &ours, &theirs).unwrap();
        unsafe {
            std::env::set_var(LOSSLESS_MERGE_ENV, "on");
        }
        let flipped = merge_by_component(Some(&state), &ours, &theirs).unwrap();
        unsafe {
            std::env::remove_var(LOSSLESS_MERGE_ENV);
        }
        assert_eq!(flipped, legacy, "guarded flip must be byte-transparent");
    }

    /// Keep the cross-crate parity check on the dependency-owning side. Putting this
    /// test in `agent-doc-markdown-lossless` created a dev-dependency cycle that made
    /// the two crates impossible to publish in either order.
    #[test]
    fn lossless_tree_matches_merge_by_component_on_clean_cases() {
        const BASE: &str = "---\ntitle: t\n---\n\n<!-- agent:status -->\nbase status\n<!-- /agent:status -->\n\n<!-- agent:log -->\nbase log\n<!-- /agent:log -->\n";
        let base_state = CrdtDoc::from_text(BASE).encode_state();
        let cases = [
            (
                BASE.replace("base status", "our status"),
                BASE.replace("base log", "their log"),
            ),
            (BASE.replace("base status", "our status"), BASE.to_string()),
            (BASE.to_string(), BASE.replace("base log", "their log")),
        ];
        for (ours, theirs) in cases {
            let legacy = merge_by_component(Some(&base_state), &ours, &theirs).unwrap();
            let tree = agent_doc_markdown_lossless::merge_via_lossless_tree(BASE, &ours, &theirs)
                .expect("clean case should merge");
            assert_eq!(
                tree, legacy,
                "lossless-tree merge diverged from merge_by_component\nours={ours:?}\ntheirs={theirs:?}"
            );
        }
    }

    // ---- #qnodemerge4: op-capture / evented reflection ----

    #[test]
    fn replay_editor_ops_reconstructs_insert() {
        let base = "hello world\n";
        // user typed "!" after "hello"
        let ops = vec![EditorOp::Insert {
            offset: 5,
            text: "!".to_string(),
        }];
        assert_eq!(
            replay_editor_ops(base, &ops).as_deref(),
            Some("hello! world\n")
        );
    }

    #[test]
    fn replay_editor_ops_reconstructs_delete_and_replace_sequence() {
        let base = "- do [#foo]\n";
        // user renamed #foo -> #foobar: delete "foo" then insert "foobar"
        let ops = vec![
            EditorOp::Delete { offset: 7, len: 3 },
            EditorOp::Insert {
                offset: 7,
                text: "foobar".to_string(),
            },
        ];
        assert_eq!(
            replay_editor_ops(base, &ops).as_deref(),
            Some("- do [#foobar]\n")
        );
    }

    #[test]
    fn replay_editor_ops_sequential_offsets_are_post_prior_op() {
        // Each op's offset is absolute against the running buffer, like the
        // editor's own events: insert "X" at 0, then "Y" at 2 (after "Xa").
        let base = "ab";
        let ops = vec![
            EditorOp::Insert {
                offset: 0,
                text: "X".to_string(),
            },
            EditorOp::Insert {
                offset: 2,
                text: "Y".to_string(),
            },
        ];
        assert_eq!(replay_editor_ops(base, &ops).as_deref(), Some("XaYb"));
    }

    #[test]
    fn replay_editor_ops_out_of_bounds_is_none() {
        let base = "short";
        let insert = vec![EditorOp::Insert {
            offset: 99,
            text: "x".to_string(),
        }];
        assert_eq!(replay_editor_ops(base, &insert), None);
        let delete = vec![EditorOp::Delete { offset: 3, len: 99 }];
        assert_eq!(replay_editor_ops(base, &delete), None);
    }

    /// `#retypestruck`: the live 2026-10-11 burst shape. The operator deleted
    /// the old struck line, then typed a fresh `- release + publish` one batch
    /// of keystrokes at a time, with a backspace correction. The inserted runs
    /// recover exactly the typed line without the base text, and never report
    /// base text the ops deleted.
    #[test]
    fn editor_ops_inserted_runs_recovers_typed_line_without_base() {
        let base = "- do [#open]\n- ~~release + publish~~\n";
        let struck_at = base.find("- ~~").unwrap();
        let struck_len = "- ~~release + publish~~\n".len();
        let typed = "- release + publish\n";
        let mut ops = vec![EditorOp::Delete {
            offset: struck_at,
            len: struck_len,
        }];
        let mut at = struck_at;
        for (index, ch) in typed.chars().enumerate() {
            ops.push(EditorOp::Insert {
                offset: at,
                text: ch.to_string(),
            });
            at += ch.len_utf8();
            if index == 4 {
                // typo + backspace: "- relx" -> "- rel"
                ops.push(EditorOp::Insert {
                    offset: at,
                    text: "x".to_string(),
                });
                ops.push(EditorOp::Delete { offset: at, len: 1 });
            }
        }
        let replayed = replay_editor_ops(base, &ops).unwrap();
        assert_eq!(replayed, "- do [#open]\n- release + publish\n");
        assert_eq!(editor_ops_inserted_runs(&ops), vec![typed.to_string()]);
    }

    /// Runs shift with edits elsewhere and are trimmed by overlapping deletes;
    /// every reported run is a substring of the replayed text.
    #[test]
    fn editor_ops_inserted_runs_tracks_shifts_and_trims() {
        let base = "aaaa\nbbbb\n";
        let ops = vec![
            EditorOp::Insert {
                offset: 5,
                text: "NEW\n".to_string(),
            },
            // an earlier insert shifts the first run right
            EditorOp::Insert {
                offset: 0,
                text: "XY".to_string(),
            },
            // delete spanning base text and the head of the first run
            EditorOp::Delete { offset: 6, len: 3 },
            EditorOp::Insert {
                offset: 0,
                text: "é".to_string(),
            },
        ];
        let replayed = replay_editor_ops(base, &ops).unwrap();
        let runs = editor_ops_inserted_runs(&ops);
        assert_eq!(runs, vec!["éXY".to_string(), "W\n".to_string()]);
        for run in &runs {
            assert!(replayed.contains(run.as_str()), "{run:?} in {replayed:?}");
        }
        assert!(editor_ops_inserted_runs(&[EditorOp::Delete { offset: 0, len: 4 }]).is_empty());
    }

    #[test]
    fn replay_editor_ops_non_char_boundary_is_none() {
        // "é" is two bytes (0xC3 0xA9); offset 1 splits it.
        let base = "é";
        let ops = vec![EditorOp::Insert {
            offset: 1,
            text: "x".to_string(),
        }];
        assert_eq!(replay_editor_ops(base, &ops), None);
    }

    #[test]
    fn editor_op_json_roundtrip() {
        let ops = vec![
            EditorOp::Insert {
                offset: 3,
                text: "hi".to_string(),
            },
            EditorOp::Delete { offset: 0, len: 2 },
        ];
        let json = serde_json::to_string(&ops).unwrap();
        let back: Vec<EditorOp> = serde_json::from_str(&json).unwrap();
        assert_eq!(ops, back);
    }

    #[test]
    fn merge_with_editor_ops_gate_passes_and_preserves_user_edit() {
        // base: a queue item the user renames while the agent appends a response
        // to a different region. Editor op for theirs is exact.
        let base = "<!-- agent:queue -->\n- do [#foo]\n<!-- /agent:queue -->\n";
        let ours = "<!-- agent:queue -->\n- do [#foo]\n<!-- /agent:queue -->\nAGENT RESPONSE\n";
        let theirs = "<!-- agent:queue -->\n- do [#foobar]\n<!-- /agent:queue -->\n";
        let ops = vec![
            EditorOp::Delete { offset: 28, len: 3 },
            EditorOp::Insert {
                offset: 28,
                text: "foobar".to_string(),
            },
        ];
        // Verify the ops actually reconstruct theirs (the gate input).
        assert_eq!(replay_editor_ops(base, &ops).as_deref(), Some(theirs));

        let base_state = CrdtDoc::from_text(base).encode_state();
        let merged = merge_with_editor_ops(Some(&base_state), ours, theirs, Some(&ops)).unwrap();
        // Both edits present, renamed item, no duplication.
        assert!(merged.contains("- do [#foobar]"), "merged: {merged}");
        assert!(merged.contains("AGENT RESPONSE"), "merged: {merged}");
        assert!(
            !merged.contains("- do [#foo]\n"),
            "stale item leaked: {merged}"
        );
        assert_eq!(
            merged.matches("do [#foobar]").count(),
            1,
            "duplicated: {merged}"
        );
    }

    #[test]
    fn merge_with_editor_ops_stale_ops_fall_back_to_diff() {
        // Ops captured against a DIFFERENT base than the resolved merge base:
        // replay won't equal theirs, so the merge must fall back to the diff
        // path and still produce the same result as plain `merge`.
        let base = "Line A\nLine B\n";
        let ours = "Line A\nLine B\nAgent line\n";
        let theirs = "Line A\nLine B edited\n";
        // Bogus ops that do NOT reconstruct theirs from base.
        let bogus = vec![EditorOp::Insert {
            offset: 0,
            text: "ZZZ".to_string(),
        }];
        assert_ne!(replay_editor_ops(base, &bogus).as_deref(), Some(theirs));

        let base_state = CrdtDoc::from_text(base).encode_state();
        let with_ops =
            merge_with_editor_ops(Some(&base_state), ours, theirs, Some(&bogus)).unwrap();
        let diff_only = merge(Some(&base_state), ours, theirs).unwrap();
        assert_eq!(
            with_ops, diff_only,
            "stale ops must fall back to the diff-guess result"
        );
        // The bogus "ZZZ" must NOT have leaked into the merged output.
        assert!(!with_ops.contains("ZZZ"), "stale op leaked: {with_ops}");
    }

    #[test]
    fn merge_with_editor_ops_none_matches_plain_merge() {
        // The op-aware entry point with None ops is byte-identical to `merge`.
        let base = "header\n\nbody\n";
        let ours = "header\n\nbody\nagent\n";
        let theirs = "header\n\nbody edited\n";
        let base_state = CrdtDoc::from_text(base).encode_state();
        assert_eq!(
            merge_with_editor_ops(Some(&base_state), ours, theirs, None).unwrap(),
            merge(Some(&base_state), ours, theirs).unwrap()
        );
    }

    #[test]
    fn merge_with_editor_ops_empty_ops_fall_back() {
        let base = "x\ny\n";
        let ours = "x\ny\nagent\n";
        let theirs = "x\ny edited\n";
        let base_state = CrdtDoc::from_text(base).encode_state();
        let empty: Vec<EditorOp> = vec![];
        assert_eq!(
            merge_with_editor_ops(Some(&base_state), ours, theirs, Some(&empty)).unwrap(),
            merge(Some(&base_state), ours, theirs).unwrap()
        );
    }

    #[test]
    fn roundtrip_encode_decode() {
        let content = "Some document content.\n";
        let doc = CrdtDoc::from_text(content);
        let encoded = doc.encode_state();
        let decoded = CrdtDoc::decode_state(&encoded).unwrap();
        assert_eq!(decoded.to_text(), content);
    }

    #[test]
    fn apply_edit_insert() {
        let doc = CrdtDoc::from_text("Hello world");
        doc.apply_edit(5, 0, ",");
        assert_eq!(doc.to_text(), "Hello, world");
    }

    #[test]
    fn apply_edit_delete() {
        let doc = CrdtDoc::from_text("Hello, world");
        doc.apply_edit(5, 1, "");
        assert_eq!(doc.to_text(), "Hello world");
    }

    #[test]
    fn apply_edit_replace() {
        let doc = CrdtDoc::from_text("Hello world");
        doc.apply_edit(6, 5, "Rust");
        assert_eq!(doc.to_text(), "Hello Rust");
    }

    #[test]
    fn concurrent_append_merge_no_conflict() {
        let base = "# Document\n\nBase content.\n";
        let base_doc = CrdtDoc::from_text(base);
        let base_state = base_doc.encode_state();

        let ours = format!("{base}## Agent\n\nAgent response.\n");
        let theirs = format!("{base}## User\n\nUser addition.\n");

        let merged = merge(Some(&base_state), &ours, &theirs).unwrap();

        // Both additions should be present
        assert!(merged.contains("Agent response."), "missing agent text");
        assert!(merged.contains("User addition."), "missing user text");
        assert!(merged.contains("Base content."), "missing base text");
        // No conflict markers
        assert!(!merged.contains("<<<<<<<"));
        assert!(!merged.contains(">>>>>>>"));
    }

    #[test]
    fn concurrent_insert_same_position() {
        let base = "Line 1\nLine 3\n";
        let base_doc = CrdtDoc::from_text(base);
        let base_state = base_doc.encode_state();

        let ours = "Line 1\nAgent line\nLine 3\n";
        let theirs = "Line 1\nUser line\nLine 3\n";

        let merged = merge(Some(&base_state), ours, theirs).unwrap();

        // Both insertions preserved, no conflict
        assert!(merged.contains("Agent line"), "missing agent insertion");
        assert!(merged.contains("User line"), "missing user insertion");
        assert!(merged.contains("Line 1"), "missing line 1");
        assert!(merged.contains("Line 3"), "missing line 3");
    }

    #[test]
    fn merge_no_base_state() {
        // When no base state exists, bootstrap from empty
        let ours = "Agent wrote this.\n";
        let theirs = "User wrote this.\n";

        let merged = merge(None, ours, theirs).unwrap();

        assert!(merged.contains("Agent wrote this."));
        assert!(merged.contains("User wrote this."));
    }

    #[test]
    fn compact_preserves_content() {
        let doc = CrdtDoc::from_text("Hello");
        doc.apply_edit(5, 0, " world");
        doc.apply_edit(11, 0, "!");

        let state = doc.encode_state();
        let compacted = compact(&state).unwrap();
        let restored = CrdtDoc::decode_state(&compacted).unwrap();

        assert_eq!(restored.to_text(), "Hello world!");
        assert!(compacted.len() <= state.len());
    }

    #[test]
    fn compact_reduces_size_after_edits() {
        let doc = CrdtDoc::from_text("aaaa");
        // Many small edits to build up tombstones
        for i in 0..20 {
            let c = ((b'a' + (i % 26)) as char).to_string();
            doc.apply_edit(0, 1, &c);
        }
        let state = doc.encode_state();
        let compacted = compact(&state).unwrap();
        let restored = CrdtDoc::decode_state(&compacted).unwrap();
        assert_eq!(restored.to_text(), doc.to_text());
    }

    #[test]
    fn empty_document() {
        let doc = CrdtDoc::from_text("");
        assert_eq!(doc.to_text(), "");

        let encoded = doc.encode_state();
        let decoded = CrdtDoc::decode_state(&encoded).unwrap();
        assert_eq!(decoded.to_text(), "");
    }

    #[test]
    fn decode_invalid_bytes_errors() {
        let result = CrdtDoc::decode_state(&[0xff, 0xfe, 0xfd]);
        assert!(result.is_err());
    }

    #[test]
    fn merge_identical_texts() {
        let base = "Same content.\n";
        let base_doc = CrdtDoc::from_text(base);
        let state = base_doc.encode_state();

        let merged = merge(Some(&state), base, base).unwrap();
        assert_eq!(merged, base);
    }

    #[test]
    fn merge_one_side_unchanged() {
        let base = "Original.\n";
        let base_doc = CrdtDoc::from_text(base);
        let state = base_doc.encode_state();

        let ours = "Original.\nAgent added.\n";
        let merged = merge(Some(&state), ours, base).unwrap();
        assert_eq!(merged, ours);
    }

    /// The live agent-doc-bugs exchange merge was a 508-byte base and ours
    /// against a 1.1 MB theirs. Ours had not edited the base, so the result is
    /// theirs. That must not build a character CRDT of the exchange.
    #[test]
    fn merge_one_sided_megabyte_append_skips_the_character_crdt() {
        let base = "<!-- agent:exchange -->\n### Re: base\n";
        let mut theirs = String::from(base);
        for index in 0..20_000 {
            theirs.push_str(&format!(
                "- row {index:05} kept history line with enough text to matter\n"
            ));
        }
        theirs.push_str("<!-- /agent:exchange -->\n");
        assert!(
            theirs.len() > 1_000_000,
            "fixture is {} bytes",
            theirs.len()
        );
        let started = std::time::Instant::now();
        let state = CrdtDoc::from_text(base).encode_state();
        let merged = merge(Some(&state), base, &theirs).expect("one-sided merge");
        let elapsed = started.elapsed();
        assert!(
            elapsed.as_secs() < 2,
            "one-sided 1MB merge took {elapsed:?}"
        );
        assert_eq!(merged, theirs);
    }

    /// An unchanged megabyte exchange stays one retain. The queue edit is the
    /// only diff, so the merge must not character-diff the exchange.
    #[test]
    fn an_unchanged_large_component_stays_out_of_the_line_diff() {
        let exchange = format!(
            "<!-- agent:exchange -->\n{}<!-- /agent:exchange -->\n",
            "### Re: note\nbody line stays put\n".repeat(4_000)
        );
        assert!(
            exchange.len() > 64 * 1024,
            "fixture is {} bytes",
            exchange.len()
        );
        let queue =
            |rows: &str| format!("<!-- agent:run id=\"main\" -->\n{rows}\n<!-- /agent:run -->\n");
        let base = format!("# T\n\n{exchange}\n{}", queue("- do [#a] one"));
        let ours = format!(
            "# T\n\n{exchange}\n{}",
            queue("- do [#a] one\n- do [#ours] agent")
        );
        let theirs = format!(
            "# T\n\n{exchange}\n{}",
            queue("- do [#b] operator\n- do [#a] one")
        );
        let started = std::time::Instant::now();
        let state = CrdtDoc::from_text(&base).encode_state();
        let merged = merge(Some(&state), &ours, &theirs).expect("component-scoped merge");
        let elapsed = started.elapsed();
        // The exchange stays one retain. Unoptimized CI measured 3.3s beside
        // the rest of the shard; one-thread local debug is about 2s. The
        // ceiling is that CI sample plus headroom. Character-diffing the
        // exchange is the path this bound refuses.
        assert!(
            elapsed.as_secs() < 8,
            "unchanged large component merge took {elapsed:?}"
        );
        assert!(merged.contains("do [#ours] agent"), "{merged}");
        assert!(merged.contains("do [#b] operator"), "{merged}");
        assert_eq!(merged.matches("### Re: note").count(), 4_000);
        assert_eq!(merged.matches("<!-- agent:exchange -->").count(), 1);
    }

    /// Both sides appended a different line to a megabyte exchange. The merge
    /// keeps one component and both lines. Replacing the whole body on each
    /// side inserts two copies.
    #[test]
    fn concurrent_appends_to_a_large_exchange_keep_both_lines() {
        let mut base = String::from("<!-- agent:exchange -->\n");
        for index in 0..4_000 {
            base.push_str(&format!("### Re: note\nbody {index}\n"));
        }
        base.push_str("<!-- /agent:exchange -->\n");
        assert!(base.len() > 64 * 1024, "fixture is {} bytes", base.len());
        let ours = base.replace(
            "<!-- /agent:exchange -->",
            "### Re: note\nagent line\n<!-- /agent:exchange -->",
        );
        let theirs = base.replace(
            "<!-- /agent:exchange -->",
            "### Re: note\noperator line\n<!-- /agent:exchange -->",
        );
        let state = CrdtDoc::from_text(&base).encode_state();
        let merged = merge(Some(&state), &ours, &theirs).expect("concurrent append merge");
        assert!(merged.contains("agent line"), "{merged}");
        assert!(merged.contains("operator line"), "{merged}");
        assert_eq!(
            merged.matches("<!-- agent:exchange -->").count(),
            1,
            "{merged}"
        );
        assert_eq!(merged.matches("body 3999").count(), 1, "{merged}");
    }

    /// Edits in different regions of a large exchange both survive, once.
    #[test]
    fn disjoint_edits_in_a_large_exchange_keep_both() {
        let mut base = String::from("<!-- agent:exchange -->\n");
        for index in 0..4_000 {
            base.push_str(&format!("### Re: note\nbody {index}\n"));
        }
        base.push_str("<!-- /agent:exchange -->\n");
        let ours = base.replacen("body 10\n", "body 10 agent\n", 1);
        let theirs = base.replacen("body 3000\n", "body 3000 operator\n", 1);
        let state = CrdtDoc::from_text(&base).encode_state();
        let merged = merge(Some(&state), &ours, &theirs).expect("disjoint edit merge");
        assert!(merged.contains("body 10 agent"), "{merged}");
        assert!(merged.contains("body 3000 operator"), "{merged}");
        assert!(
            !merged.contains("\nbody 10\n"),
            "base line 10 survived beside the edit"
        );
        assert_eq!(
            merged.matches("<!-- agent:exchange -->").count(),
            1,
            "{merged}"
        );
        assert_eq!(merged.matches("body 3999").count(), 1, "{merged}");
    }

    /// A multi-kilobyte reword is not a steering character diff.
    #[test]
    fn a_long_non_prefix_reword_is_not_a_steering_character_diff() {
        let stem = "follow up on the release bot pull request. ";
        let admitted = format!("- {stem}{} [#q-0123456789ab]", "alpha ".repeat(500));
        let live = format!("- {stem}{}", "beta ".repeat(500));
        assert!(
            admitted.len() > 2_048 && live.len() > 2_048,
            "admitted={} live={}",
            admitted.len(),
            live.len()
        );
        assert!(generated_id_promotion_alias(&admitted).is_some());
        assert!(!generated_id_progressive_revision(&admitted, &live));
        let started = std::time::Instant::now();
        assert!(!generated_id_steering_revision(&admitted, &live));
        assert!(
            started.elapsed().as_millis() < 200,
            "long steering ratio took {:?}",
            started.elapsed()
        );
    }

    /// `agent-doc-bugs.md` repeats one `### Re:` heading 90 times inside a
    /// 1.1 MB exchange. Those are separate response nodes. The merge must not
    /// Myers-diff the whole exchange because a heading key collided.
    #[test]
    fn duplicate_exchange_headings_merge_as_response_nodes() {
        let base = "<!-- agent:exchange -->\nshort base prompt\n<!-- /agent:exchange -->";
        let ours = base;
        let mut theirs = String::from("<!-- agent:exchange -->\nshort base prompt\n");
        for index in 0..1_500 {
            theirs.push_str("### Re: cross-harness handoff — agent-doc\n");
            theirs.push_str(&format!("body {index} {}\n", "x".repeat(400)));
        }
        theirs.push_str("<!-- /agent:exchange -->");
        assert!(theirs.len() > 600_000, "fixture is {} bytes", theirs.len());
        let started = std::time::Instant::now();
        let merged = merge_one_component("exchange", Some(base), ours, &theirs)
            .expect("exchange node merge");
        let elapsed = started.elapsed();
        assert!(
            elapsed.as_secs() < 2,
            "duplicate-heading exchange merge took {elapsed:?}"
        );
        assert!(merged.contains("short base prompt"), "{merged}");
        assert!(merged.contains("body 1499"), "last response dropped");
        assert_eq!(
            merged.matches("### Re: cross-harness handoff").count(),
            1_500
        );
    }

    /// Regression test: CRDT merge should not duplicate user prompt when both
    /// ours and theirs contain the same text added since the base state.
    ///
    /// Scenario (brookebrodack-dev.md duplication bug):
    /// 1. CRDT base = exchange content from a previous cycle (no user prompt)
    /// 2. User adds prompt to exchange → saved as baseline
    /// 3. Agent generates response, content_ours = baseline + response (has user prompt)
    /// 4. User makes a small edit during response generation → content_current (has user prompt too)
    /// 5. CRDT merge: both ours and theirs have the user prompt relative to stale base
    /// 6. BUG: user prompt appears twice in merged output
    #[test]
    fn merge_stale_base_no_duplicate_user_prompt() {
        // CRDT base from a previous cycle — does NOT have the user's current prompt
        let base_content = "\
## Assistant

Previous response content.

Committed and pushed.

";
        let base_doc = CrdtDoc::from_text(base_content);
        let base_state = base_doc.encode_state();

        // User adds prompt after base was saved
        let user_prompt = "\
Opening a video a shows video a.
Closing video a then opening video b start video b but video b is hidden.
Closing video b then reopening video b starts and shows video b. video b is visible.
";

        // content_ours: base + user prompt + agent response (from run_stream with full exchange)
        let ours = format!(
            "\
{}{}### Re: Close A → Open B still hidden

Added explicit height and visibility reset.

Committed and pushed.

",
            base_content, user_prompt
        );

        // content_current: base + user prompt + minor user edit (e.g., added a blank line)
        let theirs = format!(
            "\
{}{}
",
            base_content, user_prompt
        );

        let merged = merge(Some(&base_state), &ours, &theirs).unwrap();

        // User prompt should appear exactly ONCE
        let prompt_count = merged.matches("Opening a video a shows video a.").count();
        assert_eq!(
            prompt_count, 1,
            "User prompt duplicated! Appeared {} times in:\n{}",
            prompt_count, merged
        );

        // Agent response should be present
        assert!(
            merged.contains("### Re: Close A → Open B still hidden"),
            "Agent response missing from merge:\n{}",
            merged
        );
    }

    /// Regression test: When CRDT base is stale and both sides added the same text
    /// at the same position, the merge should not duplicate it.
    #[test]
    fn merge_stale_base_same_insertion_both_sides() {
        let base_content = "Line 1\nLine 2\n";
        let base_doc = CrdtDoc::from_text(base_content);
        let base_state = base_doc.encode_state();

        // Both sides added the same text (user prompt) + ours adds more
        let shared_addition = "User typed this.\n";
        let ours = format!("{}{}Agent response.\n", base_content, shared_addition);
        let theirs = format!("{}{}", base_content, shared_addition);

        let merged = merge(Some(&base_state), &ours, &theirs).unwrap();

        let count = merged.matches("User typed this.").count();
        assert_eq!(
            count, 1,
            "Shared text duplicated! Appeared {} times in:\n{}",
            count, merged
        );
        assert!(
            merged.contains("Agent response."),
            "Agent text missing:\n{}",
            merged
        );
    }

    /// Regression test: Character-level interleaving bug.
    ///
    /// When the user types in their editor while the agent is streaming,
    /// both sides insert text at the same position relative to the base.
    /// The CRDT base advancement logic used to snap to the shared prefix
    /// of ours/theirs, which could land mid-line on a shared formatting
    /// character (e.g., `*` from `*bold*` and `**bold**`). This caused
    /// the formatting character to be absorbed into the base, splitting
    /// it from the rest of the formatting sequence and producing garbled
    /// text like `*Soft-bristle brush only**` instead of
    /// `**Soft-bristle brush only**`.
    ///
    /// The fix: always snap the advanced base to a line boundary. If no
    /// suitable line boundary exists after the current base length, don't
    /// advance at all.
    #[test]
    fn merge_no_character_interleaving() {
        // Base: a document with some existing content
        let base = "# Doc\n\nPrevious content.\n\n";
        let base_doc = CrdtDoc::from_text(base);
        let base_state = base_doc.encode_state();

        // Agent adds a response
        let ours = "# Doc\n\nPrevious content.\n\n*Compacted. Content archived to*\n";
        // User types something in their editor at the same position
        let theirs = "# Doc\n\nPrevious content.\n\n**Soft-bristle brush only**\n";

        let merged = merge(Some(&base_state), ours, theirs).unwrap();

        // Both texts should be present as contiguous blocks, not interleaved
        assert!(
            merged.contains("*Compacted. Content archived to*"),
            "Agent text should be contiguous (not interleaved). Got:\n{}",
            merged
        );
        assert!(
            merged.contains("**Soft-bristle brush only**"),
            "User text should be contiguous (not interleaved). Got:\n{}",
            merged
        );
    }

    /// Regression test: Concurrent edits within the same line should not
    /// produce character-level interleaving.
    #[test]
    fn merge_concurrent_same_line_no_garbling() {
        let base = "Some base text\n";
        let base_doc = CrdtDoc::from_text(base);
        let base_state = base_doc.encode_state();

        // Both sides replace the line with different content
        let ours = "Agent wrote this line\n";
        let theirs = "User wrote different text\n";

        let merged = merge(Some(&base_state), ours, theirs).unwrap();

        // At least one side's text should appear contiguously
        let has_agent_contiguous = merged.contains("Agent wrote this line");
        let has_user_contiguous = merged.contains("User wrote different text");

        assert!(
            has_agent_contiguous || has_user_contiguous,
            "At least one side should have contiguous text (no char interleaving). Got:\n{}",
            merged
        );
    }

    /// Regression test: Replace-vs-append corruption (lazily-rs.md bug).
    ///
    /// Pattern:
    /// - CRDT base is from a previous cycle (old exchange content)
    /// - Agent replaces exchange content entirely (template replace mode)
    /// - User appends new prompt text to exchange during response generation
    /// - CRDT interleaves agent's new content with user's old + new text,
    ///   causing mid-word splits like "key de" + [user text] + "cisions"
    ///
    /// Root cause: stale CRDT base doesn't match either side well enough
    /// for prefix advancement, so the CRDT does a raw character-level merge
    /// of the exchange section, interleaving replace and append operations.
    ///
    /// Fix: use baseline (not stored CRDT state) as merge base, so both
    /// sides' diffs are computed from the exact content they diverged from.
    #[test]
    fn merge_replace_vs_append_no_interleaving() {
        // Full document structure (template mode)
        let header = "---\nagent_doc_format: template\n---\n\n# Title\n\n<!-- agent:exchange -->\n";
        let footer = "\n<!-- /agent:exchange -->\n";

        // Previous cycle's exchange content (what the CRDT state contains)
        let old_exchange = "\
### Committed, Pushed & Released

**project (v0.1.0):**
- Committed initial implementation
- Tagged v0.1.0 and pushed

Add a README.md to the project.
Also add AGENTS.md with a symlink CLAUDE.md

**sub-project:**
- Committed fix + SPEC.md
- Pushed to remote
";
        let stale_base = format!("{header}{old_exchange}{footer}");
        let stale_state = CrdtDoc::from_text(&stale_base).encode_state();

        // Baseline (what the file looked like when response generation started)
        // Same as stale_base in this case — no user edits between cycles
        let _baseline = stale_base.clone();

        // Ours: agent replaces exchange content (template replace mode applied)
        let agent_exchange = "\
### Done

Added to project and pushed:

- **README.md** — overview, usage, design notes
- **AGENTS.md** — architecture, key decisions, commands, related projects
- **CLAUDE.md** → symlink to AGENTS.md

All committed and pushed.
";
        let ours = format!("{header}{agent_exchange}{footer}");

        // Theirs: user inserted new prompt IN THE MIDDLE of the exchange section
        // (after the existing user prompt, before the sub-project sections)
        // This is the critical difference — insertion within the range that ours deletes
        let theirs_exchange = "\
### Committed, Pushed & Released

**project (v0.1.0):**
- Committed initial implementation
- Tagged v0.1.0 and pushed

Add a README.md to the project.
Also add AGENTS.md with a symlink CLAUDE.md

Please add tests.
Please comprehensively test adherence to the spec.

**sub-project:**
- Committed fix + SPEC.md
- Pushed to remote
";
        let theirs = format!("{header}{theirs_exchange}{footer}");

        // Using stale CRDT state (previous cycle) — this is what triggers the bug
        let merged = merge(Some(&stale_state), &ours, &theirs).unwrap();

        // Agent's replacement text should be contiguous (no interleaving)
        assert!(
            merged.contains(
                "- **AGENTS.md** — architecture, key decisions, commands, related projects"
            ),
            "Agent text garbled (mid-word split). Got:\n{}",
            merged
        );

        // User's addition should be preserved
        assert!(
            merged.contains("Please add tests."),
            "User addition missing. Got:\n{}",
            merged
        );

        // No fragments of old content mixed into agent's new content
        assert!(
            !merged.contains("key deAdd") && !merged.contains("key de\n"),
            "Old content interleaved into agent text. Got:\n{}",
            merged
        );
    }

    /// Same as merge_replace_vs_append_no_interleaving but using baseline
    /// as CRDT base instead of stale state. This is the fix verification.
    #[test]
    fn merge_replace_vs_append_with_baseline_base() {
        let header = "---\nagent_doc_format: template\n---\n\n# Title\n\n<!-- agent:exchange -->\n";
        let footer = "\n<!-- /agent:exchange -->\n";

        let old_exchange = "\
### Previous Response

Old content here.

Add a README.md to the project.
Also add AGENTS.md with a symlink CLAUDE.md
";
        let baseline = format!("{header}{old_exchange}{footer}");

        // Ours: agent replaces exchange
        let agent_exchange = "\
### Done

- **README.md** — overview, usage, design notes
- **AGENTS.md** — architecture, key decisions, commands, related projects
- **CLAUDE.md** → symlink to AGENTS.md

All committed and pushed.
";
        let ours = format!("{header}{agent_exchange}{footer}");

        // Theirs: user appended new prompt
        let user_addition = "\nPlease add tests.\n";
        let theirs = format!("{header}{old_exchange}{user_addition}{footer}");

        // Use baseline as CRDT base (the fix)
        let baseline_state = CrdtDoc::from_text(&baseline).encode_state();
        let merged = merge(Some(&baseline_state), &ours, &theirs).unwrap();

        // Agent text should be contiguous
        assert!(
            merged.contains("key decisions, commands, related projects"),
            "Agent text garbled. Got:\n{}",
            merged
        );

        // User addition preserved
        assert!(
            merged.contains("Please add tests."),
            "User addition missing. Got:\n{}",
            merged
        );
    }

    /// Regression test: Simulates the exact scenario from the bug report.
    ///
    /// The agent streams a response into the exchange component while
    /// the user types in their editor. Both sides share a common prefix
    /// that includes markdown formatting characters. The CRDT merge must
    /// preserve formatting integrity for both sides.
    #[test]
    fn merge_streaming_concurrent_edit_preserves_formatting() {
        // Exchange component content after user's initial prompt
        let base = "commit and push all rappstack packages.\n\n";
        let base_doc = CrdtDoc::from_text(base);
        let base_state = base_doc.encode_state();

        // Agent's response (content_ours = user prompt + agent response)
        let ours = "\
commit and push all rappstack packages.

### Re: commit and push

*Compacted. Content archived to `docs/`*

Done — all packages pushed.
";

        // User's concurrent edit (added a note at the bottom)
        let theirs = "\
commit and push all rappstack packages.

**Soft-bristle brush only**
";

        let merged = merge(Some(&base_state), ours, theirs).unwrap();

        // Agent formatting must be intact
        assert!(
            merged.contains("*Compacted. Content archived to `docs/`*"),
            "Agent formatting broken. Got:\n{}",
            merged
        );
        // User formatting must be intact
        assert!(
            merged.contains("**Soft-bristle brush only**"),
            "User formatting broken. Got:\n{}",
            merged
        );
        // No character-level interleaving
        assert!(
            !merged.contains("*C*C") && !merged.contains("**Sot"),
            "Character interleaving detected. Got:\n{}",
            merged
        );
    }

    /// Regression test: Agent replaces multi-line block while user inserts within it.
    /// With from_chars, this produces ~20 scattered character-level ops that interleave
    /// with user edits. With from_lines, ops are contiguous line-level blocks.
    ///
    /// Uses a template document structure to match the real workflow where the baseline
    /// (common ancestor) contains the exchange component with original content.
    #[test]
    fn merge_replace_vs_insert_no_interleaving() {
        let header = "---\nagent_doc_format: template\nagent_doc_write: crdt\n---\n\n# Document Title\n\nSome preamble text that both sides share.\nThis provides enough common prefix to avoid stale detection.\n\n<!-- agent:exchange -->\n";
        let footer = "<!-- /agent:exchange -->\n";

        let old_exchange =
            "Line one of old content\nLine two of old content\nLine three of old content\n";
        let baseline = format!("{header}{old_exchange}{footer}");
        let baseline_doc = CrdtDoc::from_text(&baseline);
        let baseline_state = baseline_doc.encode_state();

        // Agent replaces exchange with completely new content
        let agent_exchange = "Completely new line one\nCompletely new line two\nCompletely new line three\nCompletely new line four\n";
        let ours = format!("{header}{agent_exchange}{footer}");

        // User inserts a line in the middle of the original exchange
        let theirs = format!(
            "{header}Line one of old content\nUser inserted this line\nLine two of old content\nLine three of old content\n{footer}"
        );

        let merged = merge(Some(&baseline_state), &ours, &theirs).unwrap();

        // Agent text should be contiguous — no mid-word splits
        assert!(
            merged.contains("Completely new line one"),
            "Agent line 1 missing or garbled. Got:\n{}",
            merged
        );
        assert!(
            merged.contains("Completely new line two"),
            "Agent line 2 missing or garbled. Got:\n{}",
            merged
        );

        // User text should be preserved
        assert!(
            merged.contains("User inserted this line"),
            "User insertion missing. Got:\n{}",
            merged
        );

        // No character interleaving (e.g., "Complete" + user text + "ly")
        assert!(
            !merged.contains("CompleteUser") && !merged.contains("Complete\nUser"),
            "Character interleaving detected. Got:\n{}",
            merged
        );
    }

    /// Test: agent content appears before human content when both append
    /// to the same position.
    #[test]
    fn reorder_agent_before_human_at_append_boundary() {
        let base = "# Document\n\nBase content.\n";
        let base_doc = CrdtDoc::from_text(base);
        let base_state = base_doc.encode_state();

        // Agent appends response
        let ours = format!("{base}### Agent Response\n\nAgent wrote this.\n");
        // Human appends their own text
        let theirs = format!("{base}User added this line.\n");

        let merged = merge(Some(&base_state), &ours, &theirs).unwrap();

        // Both should be present
        assert!(merged.contains("Agent wrote this."), "missing agent text");
        assert!(
            merged.contains("User added this line."),
            "missing user text"
        );
        assert!(merged.contains("Base content."), "missing base text");

        // Agent content should appear before human content
        let agent_pos = merged.find("Agent wrote this.").unwrap();
        let human_pos = merged.find("User added this line.").unwrap();
        assert!(
            agent_pos < human_pos,
            "Agent content should appear before human content.\nAgent pos: {}, Human pos: {}\nMerged:\n{}",
            agent_pos,
            human_pos,
            merged
        );
    }

    // -----------------------------------------------------------------------
    // dedup_adjacent_blocks tests (#15)
    // -----------------------------------------------------------------------

    #[test]
    fn merge_growth_guard_passes_legitimate_content_adding_merge() {
        // A merge whose output is within `ours + theirs (+ margin)` is legitimate
        // content addition — the guard must never trip on it.
        let ours = "a".repeat(100_000);
        let theirs = "b".repeat(100_000);
        let merged = format!("{ours}{theirs}"); // == ours + theirs, within bound
        assert!(guard_merge_growth(merged, &ours, &theirs).is_ok());
    }

    #[test]
    fn merge_growth_guard_trips_on_runaway_duplication() {
        // Output far exceeding `ours + theirs` is runaway duplicate accretion —
        // the 1.7 GB / 111% wedge signature. Fail closed rather than adopt it.
        let ours = "a".repeat(100_000);
        let theirs = "b".repeat(100_000);
        let ballooned = "x".repeat(1_000_000); // 1 MB >> 200k bound, > 64k floor
        assert!(guard_merge_growth(ballooned, &ours, &theirs).is_err());
    }

    #[test]
    fn merge_growth_guard_ignores_small_documents_under_floor() {
        // Below the absolute floor the guard is inert, so ordinary small-doc
        // merges (where framing deltas are proportionally large) never trip it.
        let ours = "a\n\n".repeat(3);
        let theirs = "b\n\n".repeat(3);
        let small = "c".repeat(10_000); // > ours+theirs but < 64k floor
        assert!(guard_merge_growth(small, &ours, &theirs).is_ok());
    }

    #[test]
    fn dedup_removes_identical_adjacent_blocks() {
        let text =
            "### Re: Question\nAnswer here.\n\n### Re: Question\nAnswer here.\n\nDifferent block.";
        let result = dedup_adjacent_blocks(text);
        assert_eq!(result.matches("### Re: Question").count(), 1);
        assert!(result.contains("Different block."));
    }

    #[test]
    fn dedup_preserves_different_adjacent_blocks() {
        let text = "### Re: First\nAnswer one.\n\n### Re: Second\nAnswer two.";
        let result = dedup_adjacent_blocks(text);
        assert!(result.contains("### Re: First"));
        assert!(result.contains("### Re: Second"));
    }

    #[test]
    fn dedup_preserves_structural_thematic_breaks() {
        let text = "---\n\n---\n\nContent.";
        let result = dedup_adjacent_blocks(text);
        assert_eq!(result, text);

        let text2 = "***\n\n***\n\nContent.";
        assert_eq!(dedup_adjacent_blocks(text2), text2);

        let text3 = "___\n\n___\n\nContent.";
        assert_eq!(dedup_adjacent_blocks(text3), text3);
    }

    #[test]
    fn dedup_removes_single_line_content_duplicates() {
        let text = "### Re: topic — opus-4-6\n\n### Re: topic — opus-4-6\n\nDifferent.";
        let result = dedup_adjacent_blocks(text);
        assert_eq!(result.matches("### Re: topic").count(), 1);
        assert!(result.contains("Different."));
    }

    #[test]
    fn dedup_removes_single_line_text_duplicates() {
        let text = "Some response text.\n\nSome response text.\n\nNext section.";
        let result = dedup_adjacent_blocks(text);
        assert_eq!(result.matches("Some response text.").count(), 1);
        assert!(result.contains("Next section."));
    }

    #[test]
    fn dedup_preserves_different_single_line_blocks() {
        let text = "Line A.\n\nLine B.\n\nLine C.";
        let result = dedup_adjacent_blocks(text);
        assert_eq!(result, text);
    }

    #[test]
    fn dedup_handles_empty_text() {
        assert_eq!(dedup_adjacent_blocks(""), "");
    }

    #[test]
    fn dedup_no_change_when_no_duplicates() {
        let text = "Block A\nLine 2.\n\nBlock B\nLine 2.";
        let result = dedup_adjacent_blocks(text);
        assert_eq!(result, text);
    }

    #[test]
    fn is_structural_block_detects_thematic_breaks() {
        assert!(is_structural_block("---"));
        assert!(is_structural_block("***"));
        assert!(is_structural_block("___"));
        assert!(is_structural_block("-----"));
        assert!(!is_structural_block("--"));
        assert!(!is_structural_block("### Heading"));
        assert!(!is_structural_block("some text"));
        assert!(!is_structural_block("---\nmore"));
    }

    /// Regression test: empty-baseline CRDT merge duplicates last user prompt line.
    ///
    /// Scenario (claude-code-action.md bug):
    /// 1. Baseline = template document with empty exchange (just boundary marker)
    /// 2. content_ours = baseline + response patches (response replaces boundary)
    /// 3. content_current = user's file (user typed prompt before boundary)
    /// 4. CRDT merge: both sides added content to the empty exchange
    /// 5. BUG: last line of user's prompt appears twice (before and after response)
    #[test]
    fn merge_empty_exchange_no_duplicate_user_line() {
        let header = "---\nagent_doc_format: template\nagent_doc_write: crdt\n---\n\n## Exchange\n\n<!-- agent:exchange patch=append -->\n";
        let footer = "<!-- /agent:exchange -->\n\n## Pending\n\n<!-- agent:pending -->\n<!-- /agent:pending -->\n";

        // Base: empty exchange with boundary marker
        let base = format!("{header}\n<!-- agent:boundary:base-id -->\n{footer}");

        // Ours: response applied via boundary-aware append (boundary replaced)
        let ours = format!(
            "{header}\n### Re: topic — opus-4-6\n\nResponse content here.\n\nMore response text.\n\n<!-- agent:boundary:new-id -->\n{footer}"
        );

        // Theirs: user typed prompt before the boundary
        let theirs = format!(
            "{header}User prompt line one.\nUser prompt line two.\nLast line of user prompt.\n<!-- agent:boundary:base-id -->\n{footer}"
        );

        let base_doc = CrdtDoc::from_text(&base);
        let base_state = base_doc.encode_state();

        let merged = merge(Some(&base_state), &ours, &theirs).unwrap();

        // Each user prompt line should appear exactly once
        let count1 = merged.matches("User prompt line one.").count();
        assert_eq!(
            count1, 1,
            "Line one duplicated (count={}). Merged:\n{}",
            count1, merged
        );

        let count2 = merged.matches("User prompt line two.").count();
        assert_eq!(
            count2, 1,
            "Line two duplicated (count={}). Merged:\n{}",
            count2, merged
        );

        let count3 = merged.matches("Last line of user prompt.").count();
        assert_eq!(
            count3, 1,
            "Last line duplicated (count={}). Merged:\n{}",
            count3, merged
        );

        // Response should appear exactly once
        assert!(
            merged.contains("### Re: topic — opus-4-6"),
            "Response heading missing:\n{}",
            merged
        );
        assert!(
            merged.contains("Response content here."),
            "Response content missing:\n{}",
            merged
        );

        // User prompt should come BEFORE response
        let prompt_pos = merged.find("User prompt line one.").unwrap();
        let response_pos = merged.find("### Re: topic").unwrap();
        assert!(
            prompt_pos < response_pos,
            "User prompt should precede response. prompt={} response={}\nMerged:\n{}",
            prompt_pos,
            response_pos,
            merged
        );
    }

    /// Same as above but with ❯ prefixed user content (post-normalization).
    #[test]
    fn merge_empty_exchange_prefixed_prompts_no_duplicate() {
        let header = "---\nagent_doc_format: template\nagent_doc_write: crdt\n---\n\n## Exchange\n\n<!-- agent:exchange patch=append -->\n";
        let footer = "<!-- /agent:exchange -->\n";

        let base = format!("{header}\n<!-- agent:boundary:base-id -->\n{footer}");

        // Ours: response + normalized ❯ prefix on user lines
        let ours = format!(
            "{header}❯ Review the code\n❯ What does it do?\n\n### Re: code review — opus-4-6\n\nThe code does X.\n\n<!-- agent:boundary:new-id -->\n{footer}"
        );

        // Theirs: user's file with same prompt (also ❯ prefixed by IPC normalization)
        let theirs = format!(
            "{header}❯ Review the code\n❯ What does it do?\n<!-- agent:boundary:base-id -->\n{footer}"
        );

        let base_doc = CrdtDoc::from_text(&base);
        let base_state = base_doc.encode_state();

        let merged = merge(Some(&base_state), &ours, &theirs).unwrap();

        let count = merged.matches("❯ Review the code").count();
        assert_eq!(
            count, 1,
            "Prompt duplicated (count={}). Merged:\n{}",
            count, merged
        );

        assert!(
            merged.contains("The code does X."),
            "Response missing:\n{}",
            merged
        );
    }

    /// Regression test (#ipc-crdt-response-drift): a concurrent **foreign**
    /// writer (another supervisor / queue toggle) appends to the document at
    /// the tail *during* response generation, growing `theirs` beyond `base`.
    /// The agent's new `### Re:` response (ours) must:
    ///   1. land with its heading intact (not dropped),
    ///   2. keep its lines in author order (not reversed),
    ///   3. appear AFTER the prior committed `### Re:` response (not hoisted
    ///      above it),
    ///   4. preserve the foreign tail append.
    #[test]
    fn merge_foreign_tail_append_preserves_response_order() {
        let header = "---\nagent_doc_format: template\nagent_doc_write: crdt\n---\n\n## Exchange\n\n<!-- agent:exchange patch=append -->\n";
        let exchange_committed = "\
❯ first question

### Re: first question — opus-4-8

First answer here. Already committed to HEAD.

❯ second question
";
        let queue_open = "<!-- /agent:exchange -->\n\n## Queue\n\n<!-- agent:queue -->\n";
        let queue_close = "<!-- /agent:queue -->\n";

        // Base: prior response committed, new prompt typed, boundary at tail of
        // exchange, empty queue.
        let base = format!(
            "{header}{exchange_committed}<!-- agent:boundary:base-id -->\n{queue_open}{queue_close}"
        );

        // Ours: agent replaces boundary with the new response (multi-line).
        let agent_response = "\
### Re: second question — opus-4-8

Second answer line one.
Second answer line two.
Second answer line three.

";
        let ours = format!(
            "{header}{exchange_committed}{agent_response}<!-- agent:boundary:new-id -->\n{queue_open}{queue_close}"
        );

        // Theirs: a foreign supervisor appended a queue item at the tail while
        // the response was being generated (file grew, base unchanged in body).
        let theirs = format!(
            "{header}{exchange_committed}<!-- agent:boundary:base-id -->\n{queue_open}do [#foreign-task]\n{queue_close}"
        );

        let base_state = CrdtDoc::from_text(&base).encode_state();
        let merged = merge(Some(&base_state), &ours, &theirs).unwrap();

        // 1. Heading intact.
        assert!(
            merged.contains("### Re: second question — opus-4-8"),
            "new response heading dropped:\n{}",
            merged
        );
        // 2. Lines in author order (not reversed).
        let l1 = merged
            .find("Second answer line one.")
            .expect("line one missing");
        let l2 = merged
            .find("Second answer line two.")
            .expect("line two missing");
        let l3 = merged
            .find("Second answer line three.")
            .expect("line three missing");
        assert!(
            l1 < l2 && l2 < l3,
            "response lines reversed/reordered (l1={l1} l2={l2} l3={l3}):\n{merged}"
        );
        // 3. New response appears AFTER the prior committed response.
        let prior = merged
            .find("### Re: first question")
            .expect("prior response missing");
        let current = merged.find("### Re: second question").unwrap();
        assert!(
            prior < current,
            "new response hoisted above prior HEAD response (prior={prior} current={current}):\n{merged}"
        );
        // 4. Foreign tail append preserved.
        assert!(
            merged.contains("do [#foreign-task]"),
            "foreign queue append lost:\n{}",
            merged
        );
    }

    /// Regression test (#ipc-crdt-response-drift): a stale/divergent `theirs`
    /// (e.g. a stale editor live-buffer pushed by convergence, or a concurrent
    /// foreign supervisor) presents a document that has *lost* the prior
    /// committed `### Re:` response block. The merge must NOT honor that foreign
    /// deletion — the committed response and its heading must survive.
    #[test]
    fn merge_stale_theirs_cannot_delete_committed_response() {
        let header = "---\nagent_doc_format: template\nagent_doc_write: crdt\n---\n\n## Exchange\n\n<!-- agent:exchange patch=append -->\n";
        let committed = "❯ first question\n\n### Re: first question — opus-4-8\n\nFirst answer. Committed to HEAD.\n\n❯ second question\n";
        let foot = "<!-- /agent:exchange -->\n";
        let base = format!("{header}{committed}<!-- agent:boundary:base-id -->\n{foot}");
        let resp = "### Re: second question — opus-4-8\n\nLine one.\nLine two.\nLine three.\n\n";
        let ours = format!("{header}{committed}{resp}<!-- agent:boundary:new-id -->\n{foot}");

        // Theirs: stale buffer that dropped the committed first Q&A entirely
        // (only the boundary id differs from ours — a transient marker).
        let theirs = format!("{header}❯ second question\n<!-- agent:boundary:base-id -->\n{foot}");

        let base_state = CrdtDoc::from_text(&base).encode_state();
        let merged = merge(Some(&base_state), &ours, &theirs).unwrap();

        assert!(
            merged.contains("### Re: first question — opus-4-8"),
            "committed prior response heading deleted by stale theirs:\n{merged}"
        );
        assert!(
            merged.contains("First answer. Committed to HEAD."),
            "committed prior response body deleted by stale theirs:\n{merged}"
        );
        assert!(
            merged.contains("### Re: second question — opus-4-8"),
            "new response heading missing:\n{merged}"
        );
        // Order preserved: prior committed response before the new one.
        let prior = merged.find("### Re: first question").unwrap();
        let current = merged.find("### Re: second question").unwrap();
        assert!(prior < current, "response order inverted:\n{merged}");
    }

    /// Negative case for the committed-response guard: when `theirs` carries
    /// genuinely new user input (a freshly typed prompt) the guard must NOT
    /// clobber it by preferring `ours`; both the new user prompt and the
    /// committed history must survive.
    #[test]
    fn merge_committed_guard_keeps_new_user_input() {
        let header = "---\nagent_doc_format: template\nagent_doc_write: crdt\n---\n\n## Exchange\n\n<!-- agent:exchange patch=append -->\n";
        let committed = "❯ first question\n\n### Re: first question — opus-4-8\n\nFirst answer. Committed to HEAD.\n\n❯ second question\n";
        let foot = "<!-- /agent:exchange -->\n";
        let base = format!("{header}{committed}<!-- agent:boundary:base-id -->\n{foot}");
        let resp = "### Re: second question — opus-4-8\n\nAnswer body.\n\n";
        let ours = format!("{header}{committed}{resp}<!-- agent:boundary:new-id -->\n{foot}");

        // Theirs: user appended a brand-new prompt while the response generated.
        let theirs = format!(
            "{header}{committed}❯ a genuinely new third prompt\n<!-- agent:boundary:base-id -->\n{foot}"
        );

        let base_state = CrdtDoc::from_text(&base).encode_state();
        let merged = merge(Some(&base_state), &ours, &theirs).unwrap();

        assert!(
            merged.contains("❯ a genuinely new third prompt"),
            "new user prompt clobbered by committed-response guard:\n{merged}"
        );
        assert!(
            merged.contains("### Re: first question"),
            "committed prior response lost:\n{merged}"
        );
        assert!(
            merged.contains("### Re: second question"),
            "new response lost:\n{merged}"
        );
    }

    // ---- #qcellmerge1: component-scoped merge -----------------------------

    /// Build a template doc with an `exchange` and a `queue` component.
    fn doc_with_exchange_queue(exchange: &str, queue: &str) -> String {
        format!(
            "---\nagent_doc_format: template\n---\n\n## Exchange\n\n<!-- agent:exchange -->\n{exchange}\n<!-- /agent:exchange -->\n\n## Queue\n\n<!-- agent:queue -->\n{queue}\n<!-- /agent:queue -->\n"
        )
    }

    /// The live file still holds the previous cycle's boundary, and the response
    /// branch appended a new one after `### Re:`. Keyed exchange children keep
    /// both. The run guard rejects that pair when prose sits between them.
    #[test]
    fn exchange_merge_keeps_the_response_boundary_when_the_live_marker_remains() {
        let _guard = crate::document_cell::CELL_MERGE_ENV_LOCK.lock();
        let doc = |exchange: &str| {
            format!(
                "---\nagent_doc_format: template\nagent_doc_write: crdt\n---\n\n## Exchange\n\n<!-- agent:exchange patch=append -->\n{exchange}<!-- /agent:exchange -->\n\n## Pending\n\n<!-- agent:backlog -->\n<!-- /agent:backlog -->\n"
            )
        };
        let base = doc("❯ Please reply\n");
        let theirs = doc("❯ Please reply\n<!-- agent:boundary:oldcycle -->\n");
        let ours = doc(
            "❯ Please reply\n\n### Re: prior — gpt-5\nPrior turn closed.\n<!-- agent:boundary:newcycle -->\n",
        );
        let base_state = CrdtDoc::from_text(&base).encode_state();
        let merged = merge_by_component(Some(&base_state), &ours, &theirs).unwrap();
        assert_eq!(
            merged.matches("<!-- agent:boundary:").count(),
            1,
            "{merged}"
        );
        assert!(
            merged.contains("<!-- agent:boundary:newcycle -->"),
            "{merged}"
        );
        assert!(!merged.contains("oldcycle"), "{merged}");
        assert!(merged.contains("### Re: prior — gpt-5"), "{merged}");
        assert!(merged.contains("❯ Please reply"), "{merged}");
        let response = merged.find("### Re: prior").expect("response");
        let marker = merged
            .find("<!-- agent:boundary:newcycle -->")
            .expect("marker");
        assert!(marker > response, "{merged}");
    }

    /// `#tododupdone`, anonymized from the live 2026-10-15 session. The agent's
    /// `patch:todo` checked one item in place (with a completion note), carried
    /// the operator's rewording of another, and appended a follow-up; the
    /// operator reworded that same item in the live buffer meanwhile. Before
    /// `todo` was a keyed-item component this went to the flat/cell merge,
    /// which either kept the reworded line twice or dropped the agent's whole
    /// checklist update. Keyed per item, each line merges once.
    #[test]
    fn merge_by_component_keys_todo_items_so_concurrent_edits_never_duplicate() {
        // Runs on the default per-cell merge; serialize with the tests that
        // flip the `AGENT_DOC_CELL_MERGE` kill-switch, or the legacy path can
        // run here under a concurrent test's `0` and drop the operator check.
        let _guard = crate::document_cell::CELL_MERGE_ENV_LOCK.lock();
        let doc = |todo: &str| {
            format!(
                "<!-- agent:exchange -->\nhi\n<!-- /agent:exchange -->\n\n## Todo\n\n<!-- agent:todo -->\n{todo}<!-- /agent:todo -->\n"
            )
        };
        let base = doc(concat!(
            "- [ ] Raise the CI limit\n",
            "- [ ] Decide the merge order of #645 vs #715 (#apimigrate)\n",
            "- [ ] Decide provisional sessions, option 3 (#provauth)\n",
            "- [ ] Seed the runner folder\n",
        ));
        let reworded =
            "- [ ] Decide provisional sessions, option 3. Talk to the leads. (#provauth)\n";
        let theirs = base.replace(
            "- [ ] Decide provisional sessions, option 3 (#provauth)\n",
            reworded,
        );
        let ours = doc(&format!(
            "- [ ] Raise the CI limit\n- [x] Decide the merge order of #645 vs #715 (#apimigrate) — moot\n{reworded}- [ ] Seed the runner folder\n- [ ] Approve the follow-up PR #162\n"
        ));
        let base_state = CrdtDoc::from_text(&base).encode_state();
        let merged = merge_by_component(Some(&base_state), &ours, &theirs).unwrap();
        assert!(
            merged.contains(&format!(
                "<!-- agent:todo -->\n- [ ] Raise the CI limit\n- [x] Decide the merge order of #645 vs #715 (#apimigrate) — moot\n{reworded}- [ ] Seed the runner folder\n- [ ] Approve the follow-up PR #162\n<!-- /agent:todo -->"
            )),
            "{merged}"
        );
        assert_eq!(
            merged.matches("Decide provisional sessions").count(),
            1,
            "{merged}"
        );
        assert!(!merged.contains("- [ ] Decide the merge order"), "{merged}");
    }

    /// An accepted inline completion suffixes the reply glyph onto an operator
    /// line inside a waiting packet. That suffix is a different `txt:` key, so
    /// the keyed merge would replace the line with the marked copy. The merge
    /// result keeps the words once, without the glyph. Generated rows and
    /// choice rows keep theirs. The same holds when the agent side omitted the
    /// line and only the editor still has the marked copy.
    #[test]
    fn merge_by_component_drops_a_trailing_reply_glyph_from_an_operator_packet_row() {
        let _guard = crate::document_cell::CELL_MERGE_ENV_LOCK.lock();
        let glyph = agent_doc_markdown_ast::reply_row::AGENT_DOC_REPLY_GLYPH;
        let packet = |question: &str| {
            format!(
                concat!(
                    "- [#pick] Pick a port. <!-- agent-doc:waiting-item -->\n",
                    "  - **Response:** Pick a port. {glyph}\n",
                    "    - **Choices:** {glyph}\n",
                    "      - Commit only {glyph}\n",
                    "{question}",
                    "- plain work {glyph}\n",
                ),
                glyph = glyph,
                question = question,
            )
        };
        let bare = "  - Why do we want this?\n";
        let marked = format!("  - Why do we want this? {glyph}\n");
        let base = doc_with_exchange_queue("note", &packet(bare));
        let ours = base.clone();
        let theirs = doc_with_exchange_queue("note", &packet(&marked));
        let base_state = CrdtDoc::from_text(&base).encode_state();
        let merged = merge_by_component(Some(&base_state), &ours, &theirs).unwrap();
        assert_eq!(
            merged.matches("Why do we want this?").count(),
            1,
            "{merged}"
        );
        assert!(merged.contains(bare), "{merged}");
        assert!(!merged.contains(&marked), "{merged}");
        assert!(
            merged.contains(&format!("**Response:** Pick a port. {glyph}")),
            "{merged}"
        );
        assert!(
            merged.contains(&format!("- Commit only {glyph}")),
            "{merged}"
        );
        assert!(
            merged.contains(&format!("- plain work {glyph}\n")),
            "{merged}"
        );

        let ours_omitted = doc_with_exchange_queue("note", &packet(""));
        let merged = merge_by_component(Some(&base_state), &ours_omitted, &theirs).unwrap();
        assert!(merged.contains(bare), "{merged}");
        assert!(!merged.contains(&marked), "{merged}");
        assert_eq!(
            merged.matches("Why do we want this?").count(),
            1,
            "{merged}"
        );
    }

    /// `#todoids`: the operator's editor-native done signal is checking the
    /// box. A concurrent agent write that rewords the same id-keyed item (or
    /// leaves it untouched) must merge with the check kept, exactly once.
    #[test]
    fn merge_by_component_keeps_an_operator_todo_check_against_a_concurrent_agent_edit() {
        // Runs on the default per-cell merge; serialize with the tests that
        // flip the `AGENT_DOC_CELL_MERGE` kill-switch, or the legacy path can
        // run here under a concurrent test's `0` and drop the operator check.
        let _guard = crate::document_cell::CELL_MERGE_ENV_LOCK.lock();
        let doc = |todo: &str| {
            format!(
                "<!-- agent:exchange -->\nhi\n<!-- /agent:exchange -->\n\n## Todo\n\n<!-- agent:todo -->\n{todo}<!-- /agent:todo -->\n"
            )
        };
        let base = doc("- [ ] [#gate1] Verify [#gate1] live\n- [ ] [#k3vd] Publish the draft\n");
        let theirs = doc("- [x] [#gate1] Verify [#gate1] live\n- [ ] [#k3vd] Publish the draft\n");
        let base_state = CrdtDoc::from_text(&base).encode_state();
        // Agent rewords the checked item.
        let ours = doc(
            "- [ ] [#gate1] Verify [#gate1] live in the 263 IDE\n- [ ] [#k3vd] Publish the draft\n",
        );
        let merged = merge_by_component(Some(&base_state), &ours, &theirs).unwrap();
        assert!(
            merged.contains("- [x] [#gate1] Verify [#gate1] live in the 263 IDE\n"),
            "{merged}"
        );
        assert_eq!(merged.matches("[#gate1] Verify").count(), 1, "{merged}");
        // Agent touches only another item.
        let ours = doc("- [ ] [#gate1] Verify [#gate1] live\n- [x] [#k3vd] Publish the draft\n");
        let merged = merge_by_component(Some(&base_state), &ours, &theirs).unwrap();
        assert!(
            merged
                .contains("- [x] [#gate1] Verify [#gate1] live\n- [x] [#k3vd] Publish the draft\n"),
            "{merged}"
        );
    }

    #[test]
    fn merge_by_component_isolates_concurrent_cross_component_edits() {
        // Side A (agent) appends to `exchange`; side B (operator) appends a
        // `queue` item. They must BOTH survive with ZERO cross-component splice.
        let base = doc_with_exchange_queue("Existing prompt.", "- do [#a1]");
        let base_state = CrdtDoc::from_text(&base).encode_state();

        let ours = doc_with_exchange_queue(
            "Existing prompt.\n\n### Re: existing — opus\n\nAgent response body.",
            "- do [#a1]",
        );
        let theirs = doc_with_exchange_queue("Existing prompt.", "- do [#a1]\n- do [#b2]");

        let merged = merge_by_component(Some(&base_state), &ours, &theirs).unwrap();

        // Both edits present.
        assert!(
            merged.contains("### Re: existing"),
            "agent exchange edit lost:\n{merged}"
        );
        assert!(
            merged.contains("[#b2]"),
            "operator queue edit lost:\n{merged}"
        );

        // ZERO cross-component splice: the agent response body must not appear
        // inside the queue component, and the queue item must not appear inside
        // exchange.
        let queue_body = merged
            .split("<!-- agent:queue -->")
            .nth(1)
            .and_then(|s| s.split("<!-- /agent:queue -->").next())
            .unwrap_or("");
        let exchange_body = merged
            .split("<!-- agent:exchange -->")
            .nth(1)
            .and_then(|s| s.split("<!-- /agent:exchange -->").next())
            .unwrap_or("");
        assert!(
            !queue_body.contains("Agent response body"),
            "exchange content spliced into queue:\n{queue_body}"
        );
        assert!(
            !exchange_body.contains("[#b2]"),
            "queue content spliced into exchange:\n{exchange_body}"
        );
    }

    #[test]
    fn merge_by_component_preserves_operator_marker_attribute_qmarkerauth() {
        // #qmarkerauth: the operator adds attributes to the `agent:queue` marker
        // (`<!-- agent:queue priority go -->`). The agent side (ours) still has the
        // base marker. The merge MUST keep the operator's marker attributes — never
        // revert them to ours' marker (the "adding an attribute deletes it" bug).
        let mk = |marker: &str| -> String {
            format!(
                "---\nagent_doc_format: template\n---\n\n## Queue\n\n{marker}\n- do [#a1]\n<!-- /agent:queue -->\n"
            )
        };
        let base = mk("<!-- agent:queue -->");
        let base_state = CrdtDoc::from_text(&base).encode_state();
        let ours = mk("<!-- agent:queue -->");
        let theirs = mk("<!-- agent:queue priority go -->");

        let merged = merge_by_component(Some(&base_state), &ours, &theirs).unwrap();
        assert!(
            merged.contains("<!-- agent:queue priority go -->"),
            "operator marker attribute lost (reverted to ours' marker):\n{merged}"
        );
    }

    #[test]
    fn merge_by_component_legacy_operator_queue_delete_wins_over_agent_update() {
        // With the cell-merge kill-switch off, the legacy keyed-child fallback must
        // still treat an operator-side queue delete as authoritative. The stale
        // agent side may have updated/struck the item, but it must not resurrect it.
        let _guard = crate::document_cell::CELL_MERGE_ENV_LOCK.lock();
        // SAFETY: serialized under the lock and restored before assertions.
        unsafe {
            std::env::set_var(crate::document_cell::CELL_MERGE_ENV, "0");
        }

        let base = doc_with_exchange_queue("Q.", "- do [#a1] keep\n- do [#b2] delete me");
        let base_state = CrdtDoc::from_text(&base).encode_state();
        let ours = doc_with_exchange_queue("Q.", "- do [#a1] keep\n- ~~do [#b2] delete me~~");
        let theirs = doc_with_exchange_queue("Q.", "- do [#a1] keep");
        let result = merge_by_component(Some(&base_state), &ours, &theirs);

        // SAFETY: still holding the lock.
        unsafe {
            std::env::remove_var(crate::document_cell::CELL_MERGE_ENV);
        }

        let merged = result.unwrap();
        assert!(
            merged.contains("[#a1]"),
            "untouched queue item lost:\n{merged}"
        );
        assert!(
            !merged.contains("[#b2]"),
            "operator-deleted queue item resurrected by legacy fallback:\n{merged}"
        );
    }

    #[test]
    fn reconcile_marker_operator_authoritative_resolution() {
        // Operator changed the marker (theirs != base) → operator wins.
        assert_eq!(
            reconcile_marker_operator_authoritative(
                Some("<!-- agent:queue -->"),
                "<!-- agent:queue -->",
                "<!-- agent:queue priority -->"
            ),
            "<!-- agent:queue priority -->"
        );
        // Operator left it at base; only the agent changed it → agent wins.
        assert_eq!(
            reconcile_marker_operator_authoritative(
                Some("<!-- agent:queue -->"),
                "<!-- agent:queue go -->",
                "<!-- agent:queue -->"
            ),
            "<!-- agent:queue go -->"
        );
        // No base epoch → operator (theirs) is authoritative.
        assert_eq!(
            reconcile_marker_operator_authoritative(
                None,
                "<!-- agent:queue -->",
                "<!-- agent:queue preset=\"#x\" -->"
            ),
            "<!-- agent:queue preset=\"#x\" -->"
        );
        // Identical markers → unchanged.
        assert_eq!(
            reconcile_marker_operator_authoritative(None, "<!-- x -->", "<!-- x -->"),
            "<!-- x -->"
        );
    }

    #[test]
    fn merge_by_component_blocks_console_output_in_queue_corruption() {
        // The live 2026-06-20 corruption: agent console output ("Supervisor is
        // now fresh…") merged INTO agent:queue as a fenced block while the
        // operator typed a queue prompt. Model it as: ours = agent wrote console
        // text into `exchange`, theirs = operator typed a queue prompt. The
        // console text must never land in the queue node.
        let console = "```\n● Supervisor is now fresh (recycled to 0.34.35).\n```";
        let base = doc_with_exchange_queue("Q.", "- :pushpin: typing here");
        let base_state = CrdtDoc::from_text(&base).encode_state();

        let ours = doc_with_exchange_queue(
            &format!("Q.\n\n### Re: q\n\n{console}"),
            "- :pushpin: typing here",
        );
        let theirs = doc_with_exchange_queue("Q.", "- :pushpin: typing here now extended");

        let merged = merge_by_component(Some(&base_state), &ours, &theirs).unwrap();

        let queue_body = merged
            .split("<!-- agent:queue -->")
            .nth(1)
            .and_then(|s| s.split("<!-- /agent:queue -->").next())
            .unwrap_or("");
        assert!(
            !queue_body.contains("Supervisor is now fresh"),
            "console output corrupted the queue node:\n{queue_body}"
        );
        assert!(
            queue_body.contains("extended"),
            "operator queue edit lost:\n{queue_body}"
        );
        assert!(
            merged.contains("Supervisor is now fresh"),
            "console output must remain in its own (exchange) node:\n{merged}"
        );
    }

    #[test]
    fn merge_by_component_degenerates_to_whole_doc_without_components() {
        // Inline-mode docs (no agent:* components) must behave exactly like the
        // legacy whole-doc merge.
        let base = "# Document\n\nBase content.\n";
        let base_state = CrdtDoc::from_text(base).encode_state();
        let ours = format!("{base}## Agent\n\nAgent response.\n");
        let theirs = format!("{base}## User\n\nUser addition.\n");

        let by_component = merge_by_component(Some(&base_state), &ours, &theirs).unwrap();
        let whole_doc = merge(Some(&base_state), &ours, &theirs).unwrap();
        assert_eq!(
            by_component, whole_doc,
            "component merge must equal whole-doc merge for a component-less doc"
        );
    }

    #[test]
    fn structural_divergence_delete_is_framing_safe_and_conservative() {
        // theirs removes the queue component entirely → structural divergence.
        // The document model now handles this as a component-remove op relative to
        // base: rather than the whole-doc cross-splicer, it reassembles framing-safe
        // and CONSERVATIVELY keeps the queue (never drops operator content — the
        // #queue-clear-unrun-items data-loss class). Honoring the delete is the
        // deferred crdt_sync semantic.
        let base = doc_with_exchange_queue("Q.", "- do [#a1]");
        let base_state = CrdtDoc::from_text(&base).encode_state();
        let ours = doc_with_exchange_queue("Q.\n\n### Re: q\n\nResponse.", "- do [#a1]");
        // theirs: no queue component at all.
        let theirs = "---\nagent_doc_format: template\n---\n\n## Exchange\n\n<!-- agent:exchange -->\nQ.\n<!-- /agent:exchange -->\n".to_string();

        let merged = merge_by_component(Some(&base_state), &ours, &theirs).unwrap();

        // Valid framing (no cross-splice): one open/close per component.
        assert_eq!(
            merged.matches("<!-- agent:exchange -->").count(),
            1,
            "{merged}"
        );
        assert_eq!(
            merged.matches("<!-- /agent:exchange -->").count(),
            1,
            "{merged}"
        );
        assert_eq!(
            merged.matches("<!-- agent:queue -->").count(),
            1,
            "{merged}"
        );
        assert_eq!(
            merged.matches("<!-- /agent:queue -->").count(),
            1,
            "{merged}"
        );
        // Agent's exchange edit survives; the operator queue item is NOT dropped.
        assert!(merged.contains("Response."), "agent edit lost:\n{merged}");
        assert!(
            merged.contains("[#a1]"),
            "operator queue item dropped:\n{merged}"
        );
        // The result must re-segment cleanly (never emit malformed framing).
        assert!(
            segment_into_nodes(&merged).is_ok(),
            "malformed framing:\n{merged}"
        );
    }

    // ---- #qnodemerge2: per-node CRDT state persistence --------------------

    #[test]
    fn multinode_state_roundtrip_encode_decode() {
        // Per-component encode/decode round-trips through the container format and
        // reconstructs the exact document text.
        let doc =
            doc_with_exchange_queue("Prompt.\n\n### Re: q\n\nBody.", "- do [#a1]\n- do [#b2]");
        let state = MultiNodeState::from_text(&doc).unwrap();
        let encoded = state.encode();
        let decoded = MultiNodeState::decode(&encoded).unwrap();
        assert_eq!(
            decoded, state,
            "decode must reproduce the encoded per-node state"
        );
        assert_eq!(
            decoded.to_text().unwrap(),
            doc,
            "per-node state must reconstruct the original document text"
        );
        // The container is self-describing — one node per interstitial+component.
        assert!(
            decoded.nodes.len() >= 4,
            "expected ≥4 nodes, got {}",
            decoded.nodes.len()
        );
        assert!(
            decoded
                .nodes
                .iter()
                .any(|n| n.name.as_deref() == Some("exchange"))
        );
        assert!(
            decoded
                .nodes
                .iter()
                .any(|n| n.name.as_deref() == Some("queue"))
        );
    }

    #[test]
    fn multinode_state_decode_rejects_non_container() {
        // A legacy whole-doc Yrs blob is not a per-node container — decode must
        // error (not panic) so the caller can migrate it.
        let legacy = CrdtDoc::from_text("# Doc\n\nlegacy whole-doc state\n").encode_state();
        assert!(
            MultiNodeState::decode(&legacy).is_err(),
            "legacy whole-doc state must not decode as a per-node container"
        );
    }

    #[test]
    fn multinode_state_migrates_legacy_whole_doc() {
        // decode_or_migrate must split a legacy whole-doc state into per-node states.
        let doc = doc_with_exchange_queue("Q.", "- do [#a1]");
        let legacy = CrdtDoc::from_text(&doc).encode_state();
        let migrated = MultiNodeState::decode_or_migrate(&legacy, "");
        assert_eq!(
            migrated.to_text().unwrap(),
            doc,
            "legacy migration must preserve the full document text"
        );
        assert!(
            migrated
                .nodes
                .iter()
                .any(|n| n.name.as_deref() == Some("queue")),
            "legacy migration must recover component nodes"
        );
    }

    #[test]
    fn multinode_merge_advances_node_base_independently() {
        // The core #qnodemerge2 property: when only the `exchange` node changes,
        // the `queue` node's persisted base is byte-identical across the cycle,
        // while the `exchange` node's base advances.
        let base_doc = doc_with_exchange_queue("Q.", "- do [#a1]");
        let base = MultiNodeState::from_text(&base_doc).unwrap();

        // Agent appends to exchange; operator leaves queue untouched.
        let ours = doc_with_exchange_queue("Q.\n\n### Re: q\n\nAgent body.", "- do [#a1]");
        let theirs = base_doc.clone();

        let (merged, advanced) = MultiNodeState::merge(Some(&base), &ours, &theirs).unwrap();
        assert!(
            merged.contains("Agent body."),
            "exchange edit lost:\n{merged}"
        );

        let queue_before = base
            .nodes
            .iter()
            .find(|n| n.name.as_deref() == Some("queue"))
            .map(|n| &n.state);
        let queue_after = advanced
            .nodes
            .iter()
            .find(|n| n.name.as_deref() == Some("queue"))
            .map(|n| &n.state);
        assert_eq!(
            queue_before, queue_after,
            "untouched queue node base must be byte-identical across the cycle"
        );

        let exchange_before = base
            .nodes
            .iter()
            .find(|n| n.name.as_deref() == Some("exchange"))
            .map(|n| &n.state);
        let exchange_after = advanced
            .nodes
            .iter()
            .find(|n| n.name.as_deref() == Some("exchange"))
            .map(|n| &n.state);
        assert_ne!(
            exchange_before, exchange_after,
            "changed exchange node base must advance"
        );
    }

    #[test]
    fn multinode_merge_isolates_concurrent_cross_component_edits() {
        // Parallel to merge_by_component: concurrent exchange + queue edits both
        // survive with zero cross-component splice, via per-node bases.
        let base_doc = doc_with_exchange_queue("Existing prompt.", "- do [#a1]");
        let base = MultiNodeState::from_text(&base_doc).unwrap();

        let ours = doc_with_exchange_queue(
            "Existing prompt.\n\n### Re: existing — opus\n\nAgent response body.",
            "- do [#a1]",
        );
        let theirs = doc_with_exchange_queue("Existing prompt.", "- do [#a1]\n- do [#b2]");

        let (merged, _advanced) = MultiNodeState::merge(Some(&base), &ours, &theirs).unwrap();
        assert!(
            merged.contains("### Re: existing"),
            "exchange edit lost:\n{merged}"
        );
        assert!(merged.contains("[#b2]"), "queue edit lost:\n{merged}");

        let queue_body = merged
            .split("<!-- agent:queue -->")
            .nth(1)
            .and_then(|s| s.split("<!-- /agent:queue -->").next())
            .unwrap_or("");
        assert!(
            !queue_body.contains("Agent response body"),
            "exchange content spliced into queue:\n{queue_body}"
        );
    }

    #[test]
    fn multinode_merge_falls_back_on_structural_divergence() {
        // theirs drops the queue component → whole-doc fallback, still producing a
        // valid per-node state that round-trips the merged text.
        let base_doc = doc_with_exchange_queue("Q.", "- do [#a1]");
        let base = MultiNodeState::from_text(&base_doc).unwrap();
        let ours = doc_with_exchange_queue("Q.\n\n### Re: q\n\nResponse.", "- do [#a1]");
        let theirs = "---\nagent_doc_format: template\n---\n\n## Exchange\n\n<!-- agent:exchange -->\nQ.\n<!-- /agent:exchange -->\n".to_string();

        let (merged, advanced) = MultiNodeState::merge(Some(&base), &ours, &theirs).unwrap();
        let whole_doc = {
            let base_state = CrdtDoc::from_text(&base_doc).encode_state();
            merge(Some(&base_state), &ours, &theirs).unwrap()
        };
        assert_eq!(
            merged, whole_doc,
            "structural divergence must use whole-doc fallback"
        );
        assert_eq!(
            advanced.to_text().unwrap(),
            merged,
            "fallback must still yield a per-node state round-tripping the merged text"
        );
    }

    #[test]
    fn merge_by_component_coalesces_monotonic_whole_document_replay() {
        let header = "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n";
        let tail = "<!-- /agent:exchange -->\n\n<!-- agent:done -->\n<!-- /agent:done -->\n";
        let stale = format!("{header}<!-- agent:exchange -->\nQ.\n{tail}");
        let current = format!(
            "{header}<!-- agent:exchange -->\nQ.\n\n### Re: q — gpt-5\n\nResponse.\n{tail}"
        );
        let replayed = format!("{stale}{current}");
        let base_state = CrdtDoc::from_text(&stale).encode_state();

        let merged = merge_by_component(Some(&base_state), &current, &replayed).unwrap();

        assert_eq!(merged, current);
        assert_eq!(merged.matches("agent_doc_session: test").count(), 1);
        assert_eq!(merged.matches("<!-- agent:exchange -->").count(), 1);
    }

    #[test]
    fn merge_by_component_rejects_divergent_whole_document_replay() {
        let header = "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n";
        let tail = "<!-- /agent:exchange -->\n\n<!-- agent:done -->\n<!-- /agent:done -->\n";
        let base = format!("{header}<!-- agent:exchange -->\nQ.\n{tail}");
        let first = format!("{header}<!-- agent:exchange -->\nfirst branch\n{tail}");
        let second = format!("{header}<!-- agent:exchange -->\nnovel operator text\n{tail}");
        let replayed = format!("{first}{second}");
        let base_state = CrdtDoc::from_text(&base).encode_state();

        let error = merge_by_component(Some(&base_state), &base, &replayed).unwrap_err();

        assert!(
            error
                .to_string()
                .contains("divergent whole-document replay")
        );
    }

    #[test]
    fn multinode_merge_bootstraps_without_base() {
        // No prior per-node state (first cycle) still merges and yields state.
        let ours = doc_with_exchange_queue("Q.\n\n### Re: q\n\nBody.", "- do [#a1]");
        let theirs = doc_with_exchange_queue("Q.", "- do [#a1]\n- do [#b2]");
        let (merged, state) = MultiNodeState::merge(None, &ours, &theirs).unwrap();
        assert!(merged.contains("Body."));
        assert!(merged.contains("[#b2]"));
        assert_eq!(state.to_text().unwrap(), merged);
    }

    // ---- #qcellmerge1 persistence round-trip: MultiNodeState::merge seam ----
    //
    // These prove the live-persistence path (`MultiNodeState::merge`, which
    // returns BOTH the merged text AND the advanced per-node state persisted to
    // `<hash>.nodes.yrs`) routes through the SAME per-cell merge as the text path
    // (`merge_by_component`) under the flag, so the persisted base reflects the
    // cell-merge winner and the round-trip is consistent across cycles.

    /// Scoped guard: set `AGENT_DOC_CELL_MERGE=1` for the duration, restore on
    /// drop. Serialized through the shared crate lock so it can't race the
    /// `document_cell` flag tests.
    struct CellMergeFlagOn {
        _guard: parking_lot::MutexGuard<'static, ()>,
    }
    impl CellMergeFlagOn {
        fn on() -> Self {
            let guard = crate::document_cell::CELL_MERGE_ENV_LOCK.lock();
            // SAFETY: single-threaded under the lock; restored on drop.
            unsafe {
                std::env::set_var(crate::document_cell::CELL_MERGE_ENV, "1");
            }
            assert!(crate::document_cell::document_cell_merge_enabled());
            CellMergeFlagOn { _guard: guard }
        }
    }
    impl Drop for CellMergeFlagOn {
        fn drop(&mut self) {
            // SAFETY: still holding the lock.
            unsafe {
                std::env::remove_var(crate::document_cell::CELL_MERGE_ENV);
            }
        }
    }

    #[test]
    fn multinode_merge_conflict_persists_cell_winner_under_flag() {
        // A same-item conflict (both sides edit the SAME queue line differently).
        // With the flag ON, MultiNodeState::merge returns text T and state S; the
        // persisted state S must re-encode to a doc whose queue component matches
        // T (the persisted base reflects the cell-merge winner, NOT a legacy
        // per-node winner that could diverge from T). queue is operator-owned, so
        // the winner is THEIRS (#provauth1/#provauth4).
        let _flag = CellMergeFlagOn::on();

        let base = doc_with_exchange_queue("Q.", "- do [#a1] original");
        let base_state = MultiNodeState::from_text(&base).unwrap();
        let ours = doc_with_exchange_queue("Q.", "- do [#a1] OURS edit");
        let theirs = doc_with_exchange_queue("Q.", "- do [#a1] THEIRS edit");

        let (merged, state) = MultiNodeState::merge(Some(&base_state), &ours, &theirs).unwrap();

        // The persisted state must round-trip to the SAME text that was returned.
        assert_eq!(
            state.to_text().unwrap(),
            merged,
            "persisted state diverges from returned merged text under conflict"
        );
        // The returned text reflects the cell-merge winner — theirs, since queue
        // is operator-owned.
        assert!(
            merged.contains("THEIRS edit"),
            "cell-merge operator-owned theirs-wins winner lost:\n{merged}"
        );
        // The persisted queue component must hold the winner, not the legacy text.
        let persisted = state.to_text().unwrap();
        let queue_body = persisted
            .split("<!-- agent:queue -->")
            .nth(1)
            .and_then(|s| s.split("<!-- /agent:queue -->").next())
            .unwrap_or("");
        assert!(
            queue_body.contains("THEIRS edit"),
            "persisted base lost the cell-merge winner:\n{queue_body}"
        );
    }

    #[test]
    fn multinode_merge_struck_head_stable_across_persistence_cycles() {
        // Multi-cycle no-churn under persistence: a struck head must stay struck
        // across cycles when the advanced MultiNodeState is carried forward as the
        // next cycle's base AND a stale un-strike keeps arriving. The persisted
        // state must not oscillate — a no-new-edit cycle is idempotent.
        let _flag = CellMergeFlagOn::on();

        // Cycle 0: strike lands (ours strikes, theirs is the pre-strike base).
        let base0 = doc_with_exchange_queue("Q.", "- do [#z9] answered");
        let base0_state = MultiNodeState::from_text(&base0).unwrap();
        let ours0 = doc_with_exchange_queue("Q.", "- ~~do [#z9] answered~~");
        let theirs0 = doc_with_exchange_queue("Q.", "- do [#z9] answered");
        let (text0, state0) = MultiNodeState::merge(Some(&base0_state), &ours0, &theirs0).unwrap();
        assert!(
            text0.contains("~~do [#z9] answered~~"),
            "strike lost:\n{text0}"
        );
        assert_eq!(
            state0.to_text().unwrap(),
            text0,
            "cycle0 round-trip diverges"
        );

        // Cycle 1: carry state0 forward as base; a STALE un-strike side arrives.
        // The struck head must stay struck (anti-resurrection), and the persisted
        // state must round-trip the returned text.
        let ours1 = doc_with_exchange_queue("Q.", "- do [#z9] answered"); // stale un-strike
        let theirs1 = doc_with_exchange_queue("Q.", "- ~~do [#z9] answered~~");
        let (text1, state1) = MultiNodeState::merge(Some(&state0), &ours1, &theirs1).unwrap();
        assert!(
            text1.contains("~~do [#z9] answered~~"),
            "stale un-strike resurrected the head:\n{text1}"
        );
        let live1 = {
            let body = text1
                .split("<!-- agent:queue -->")
                .nth(1)
                .and_then(|s| s.split("<!-- /agent:queue -->").next())
                .unwrap_or("");
            body.lines()
                .filter(|l| l.contains("do [#z9]") && !l.contains("~~"))
                .count()
        };
        assert_eq!(
            live1, 0,
            "head resurrected LIVE across persistence:\n{text1}"
        );
        assert_eq!(
            state1.to_text().unwrap(),
            text1,
            "cycle1 round-trip diverges"
        );

        // Cycle 2: NO new edits (ours == theirs == carried text). Must be
        // idempotent — identical text AND identical persisted state to cycle 1.
        let (text2, state2) = MultiNodeState::merge(Some(&state1), &text1, &text1).unwrap();
        assert_eq!(text2, text1, "no-edit cycle oscillated the text");
        assert_eq!(
            state2.encode(),
            state1.encode(),
            "no-edit cycle oscillated the persisted state"
        );
    }

    #[test]
    fn multinode_merge_flag_off_byte_identical_to_pre_rung() {
        // Flag-OFF parity: with the kill-switch explicitly set, MultiNodeState::merge
        // output must be byte-identical to the legacy per-node path (the seam is a
        // strict no-op). We compute the legacy result by constructing the same
        // per-node merge the function would run without the seam. Per-cell merge is
        // default-ON, so the legacy path is exercised via the explicit kill-switch.
        let _guard = crate::document_cell::CELL_MERGE_ENV_LOCK.lock();
        // SAFETY: serialized under the lock.
        unsafe {
            std::env::set_var(crate::document_cell::CELL_MERGE_ENV, "0");
        }
        assert!(
            !crate::document_cell::document_cell_merge_enabled(),
            "must be OFF"
        );

        let base = doc_with_exchange_queue("Existing prompt.", "- do [#a1]");
        let base_state = MultiNodeState::from_text(&base).unwrap();
        let ours = doc_with_exchange_queue(
            "Existing prompt.\n\n### Re: existing — opus\n\nAgent response body.",
            "- do [#a1]",
        );
        let theirs = doc_with_exchange_queue("Existing prompt.", "- do [#a1]\n- do [#b2]");

        // Two flag-OFF runs are deterministic and identical.
        let (off1, off1_state) = MultiNodeState::merge(Some(&base_state), &ours, &theirs).unwrap();
        let (off2, off2_state) = MultiNodeState::merge(Some(&base_state), &ours, &theirs).unwrap();
        assert_eq!(off1, off2, "flag-OFF text not deterministic");
        assert_eq!(
            off1_state.encode(),
            off2_state.encode(),
            "flag-OFF state not deterministic"
        );
        // The legacy per-node path produced the expected isolated merge.
        assert!(off1.contains("### Re: existing"));
        assert!(off1.contains("[#b2]"));

        // Restore the default (ON) so a leaked kill-switch can't poison sibling
        // tests that read the master gate without holding the lock.
        // SAFETY: still holding the lock.
        unsafe {
            std::env::remove_var(crate::document_cell::CELL_MERGE_ENV);
        }
    }

    #[test]
    fn cell_seams_produce_identical_text_under_flag() {
        // Round-trip equality: for a non-conflicting concurrent edit, the text
        // from merge_by_component (flag ON) must equal the text from
        // MultiNodeState::merge (flag ON) for the SAME inputs — the two seams
        // agree, so the persisted base never diverges from the committed doc.
        let _flag = CellMergeFlagOn::on();

        let base = doc_with_exchange_queue("Existing prompt.", "- do [#a1]");
        let ours = doc_with_exchange_queue(
            "Existing prompt.\n\n### Re: existing — opus\n\nAgent response body.",
            "- do [#a1]",
        );
        let theirs = doc_with_exchange_queue("Existing prompt.", "- do [#a1]\n- do [#b2]");

        let text_seam = {
            let base_state = CrdtDoc::from_text(&base).encode_state();
            merge_by_component(Some(&base_state), &ours, &theirs).unwrap()
        };
        let (persist_seam, _state) = {
            let base_state = MultiNodeState::from_text(&base).unwrap();
            MultiNodeState::merge(Some(&base_state), &ours, &theirs).unwrap()
        };
        assert_eq!(
            text_seam, persist_seam,
            "the two cell-merge seams disagree on merged text:\n--- text path ---\n{text_seam}\n--- persist path ---\n{persist_seam}"
        );
    }

    // ---- #qnodemerge3: recursive AST-node keyed reconciliation ------------

    #[test]
    fn reconcile_queue_item_edit_does_not_touch_sibling_item() {
        // Acceptance (a): the operator edits queue item B (#b2) while item A
        // (#a1) is the running head and the agent appends an exchange response.
        // Item A must survive byte-for-byte (no drift, no duplication); item B
        // carries the operator edit. Two edits to different keyed children must
        // reconcile in separate sub-trees.
        let base = doc_with_exchange_queue("Q.", "- :pushpin: do [#a1]\n- :pushpin: do [#b2]");
        let base_state = CrdtDoc::from_text(&base).encode_state();
        let ours = doc_with_exchange_queue(
            "Q.\n\n### Re: q — opus\n\nBody.",
            "- :pushpin: do [#a1]\n- :pushpin: do [#b2]",
        );
        let theirs = doc_with_exchange_queue(
            "Q.",
            "- :pushpin: do [#a1]\n- :pushpin: do [#b2] with operator note",
        );

        let merged = merge_by_component(Some(&base_state), &ours, &theirs).unwrap();
        assert!(
            merged.contains("### Re: q"),
            "exchange edit lost:\n{merged}"
        );
        assert_eq!(
            merged.matches("do [#a1]").count(),
            1,
            "sibling item A drifted/duplicated:\n{merged}"
        );
        assert!(
            merged.contains("- :pushpin: do [#a1]\n"),
            "sibling item A text drifted:\n{merged}"
        );
        assert!(
            merged.contains("operator note"),
            "item B operator edit lost:\n{merged}"
        );
    }

    #[test]
    fn generated_id_promotion_does_not_prepend_a_stale_nested_row() {
        let parent = "- ### https://github.com/haiven-dev/haiven-frontend/pull/671";
        let operator_comment = "  - %% Add an SDK tab to the studio game dashboard %%";
        let operator_note = "  - ~~Is this PR still relevant? If not, close it.~~";
        let pre_id = "  - ☑️ [#subagent:fe671-rebase-conflicts#2] #rebase ⟦published⟧";
        let admitted =
            "  - ☑️ [#subagent:fe671-rebase-conflicts#2] #rebase [#q-be057febbdf8]⟦published⟧";
        let queue = |rows: &[&str]| rows.join("\n");
        let base_queue = queue(&[parent, operator_comment, operator_note, pre_id]);
        let base = doc_with_exchange_queue("Q.", &base_queue);
        let state = CrdtDoc::from_text(&base).encode_state();

        // A stale agent cut projected the generated row first. The live cut
        // keeps the operator order while admission adds the durable q-id.
        let ours = doc_with_exchange_queue(
            "Q.",
            &queue(&[parent, pre_id, operator_comment, operator_note]),
        );
        let theirs = doc_with_exchange_queue(
            "Q.",
            &queue(&[parent, operator_comment, operator_note, admitted]),
        );

        let merged = merge_by_component(Some(&state), &ours, &theirs).unwrap();
        let expected = queue(&[parent, operator_comment, operator_note, admitted]);
        assert!(
            merged.contains(&expected),
            "operator child order changed:\n{merged}"
        );
        assert_eq!(
            merged.matches("#rebase").count(),
            1,
            "stale row duplicated:\n{merged}"
        );
        assert!(
            !merged.contains(pre_id),
            "pre-id projection survived:\n{merged}"
        );

        // The persisted document-cell seam owns the default production path
        // and must enforce the same ordering/identity invariant.
        let base_state = MultiNodeState::from_text(&base).unwrap();
        let (persisted, _) = MultiNodeState::merge(Some(&base_state), &ours, &theirs).unwrap();
        assert!(
            persisted.contains(&expected),
            "persisted seam changed operator child order:\n{persisted}"
        );
        assert_eq!(persisted.matches("#rebase").count(), 1);
        assert!(!persisted.contains(pre_id));
    }

    /// `#struckidtrail`: a struck row whose strike ends in the admitted id is
    /// that row completed, never a pre-admission copy, so no merge projects
    /// the id onto it again; and a projection never lands after a closing
    /// `~~`.
    #[test]
    fn a_struck_row_holding_its_id_is_not_a_pre_admission_copy() {
        let work = "follow up on an action item: agent: check CI run 1001 once it finishes.";
        let admitted = format!("- \u{1f6a7} [#subagent:x#1] {work} [#q-0a1b2c3d4e5f]");
        let struck = format!("- ### ~~{work} [#q-0a1b2c3d4e5f]~~");
        assert!(carries_generated_id(&struck));
        assert!(!generated_id_progressive_revision(&admitted, &struck));
        assert!(!generated_id_steering_revision(&admitted, &struck));
        assert_eq!(project_generated_id_onto_live(&admitted, &struck), struck);
        let struck_bare = format!("- ### ~~{work}~~");
        assert_eq!(
            project_generated_id_onto_live(&admitted, &struck_bare),
            struck,
            "an id projected onto a struck head goes inside the strike"
        );
    }

    #[test]
    fn generated_id_promotion_coalesces_continued_live_typing() {
        let prompt = "Create a gh action that will be used on public repos...that fails if private repos are referenced";
        let admitted = format!("- ### 📥 {prompt} [#q-7118ebcd6068]");
        let edited = format!("- 📥 {prompt}.");
        assert!(generated_id_progressive_revision(&admitted, &edited));
        let expected = format!("- ### 📥 {prompt}. [#q-7118ebcd6068]");
        for base_rows in [
            "- do [#anchor]".to_string(),
            format!("- do [#anchor]\n- 📥 {prompt}"),
        ] {
            let base = doc_with_exchange_queue("Q.", &base_rows);
            let ours = doc_with_exchange_queue("Q.", &format!("- do [#anchor]\n{admitted}"));
            let theirs = doc_with_exchange_queue("Q.", &format!("- do [#anchor]\n{edited}"));
            let state = CrdtDoc::from_text(&base).encode_state();

            let merged = merge_by_component(Some(&state), &ours, &theirs).unwrap();
            let queue_body = body_of(&merged, "queue");
            assert_eq!(queue_body.matches(prompt).count(), 1, "{queue_body}");
            assert!(queue_body.contains(&expected), "{queue_body}");

            let base_state = MultiNodeState::from_text(&base).unwrap();
            let (persisted, _) = MultiNodeState::merge(Some(&base_state), &ours, &theirs).unwrap();
            let queue_body = body_of(&persisted, "queue");
            assert_eq!(queue_body.matches(prompt).count(), 1, "{queue_body}");
            assert!(queue_body.contains(&expected), "{queue_body}");
        }
    }

    /// Prepare projected a q-id onto an earlier free-text spelling while the
    /// operator rewrote that nested row. The reword is not a prefix. One row
    /// keeps the operator's words, the q-id, and the lifecycle marker. A copy
    /// the operator removed stays removed.
    #[test]
    fn steering_edit_during_qid_admission_stays_one_row_and_a_deleted_copy_stays_deleted() {
        let parent = "- ### https://example.test/sample-app/pull/41";
        let earlier = "  - Since sample-app uses the release bot, should we close the open pull request? If yes, close it with a superceded by the release bot reason.";
        let steered = "  - Since sample-app uses the release bot, should we close the open pull request? If yes, close it with a reason superceeded by the release bot + https://example.test/sample-app/pull/42.";
        let admitted = "  - 📥 Since sample-app uses the release bot, should we close the open pull request? If yes, close it with a superceded by the release bot reason. [#q-0123456789ab]";
        let expected = "  - 📥 Since sample-app uses the release bot, should we close the open pull request? If yes, close it with a reason superceeded by the release bot + https://example.test/sample-app/pull/42. [#q-0123456789ab]";
        assert!(generated_id_steering_revision(admitted, steered));
        assert!(!generated_id_progressive_revision(admitted, steered));

        let queue = |rows: &[&str]| rows.join("\n");
        let assert_rows = |base_rows: &str,
                           ours_rows: &str,
                           theirs_rows: &str,
                           present: &str,
                           absent: &[&str]| {
            let check = |body: &str, seam: &str| {
                assert!(
                    body.contains(present),
                    "{seam} lost the surviving row:\n{body}"
                );
                assert_eq!(
                    body.matches(present).count(),
                    1,
                    "{seam} duplicated the surviving row:\n{body}"
                );
                for needle in absent {
                    assert!(
                        !body.contains(needle),
                        "{seam} resurrected `{needle}`:\n{body}"
                    );
                }
                if present.contains("pull/42") {
                    assert_eq!(
                        body.matches("pull/42").count(),
                        1,
                        "{seam} kept a second copy of the steered row:\n{body}"
                    );
                }
            };
            let base = doc_with_exchange_queue("Q.", base_rows);
            let ours = doc_with_exchange_queue("Q.", ours_rows);
            let theirs = doc_with_exchange_queue("Q.", theirs_rows);
            let state = CrdtDoc::from_text(&base).encode_state();
            let merged = merge_by_component(Some(&state), &ours, &theirs).unwrap();
            check(body_of(&merged, "queue"), "merge_by_component");
            let base_state = MultiNodeState::from_text(&base).unwrap();
            let (persisted, _) = MultiNodeState::merge(Some(&base_state), &ours, &theirs).unwrap();
            check(body_of(&persisted, "queue"), "MultiNodeState::merge");
            let reconciled =
                reconcile_component_body("queue", Some(base_rows), ours_rows, theirs_rows, false)
                    .unwrap();
            check(&reconciled, "reconcile_component_body");
        };

        let earlier_ending = "superceded by the release bot reason.";
        // The base still has the earlier spelling. Admission and the reword race.
        assert_rows(
            &queue(&[parent, earlier]),
            &queue(&[parent, admitted]),
            &queue(&[parent, steered]),
            expected,
            &[earlier_ending],
        );
        // The earlier spelling was not in the base snapshot yet.
        assert_rows(
            parent,
            &queue(&[parent, admitted]),
            &queue(&[parent, steered]),
            expected,
            &[earlier_ending],
        );
        // The agent cut kept both the stale admission and the bare reword.
        assert_rows(
            parent,
            &queue(&[parent, admitted, steered]),
            &queue(&[parent, steered]),
            expected,
            &[earlier_ending],
        );

        let both = queue(&[parent, admitted, steered]);
        // Both copies are settled. Deleting the bare reword stays deleted.
        assert_rows(
            &both,
            &both,
            &queue(&[parent, admitted]),
            admitted,
            &["https://example.test/sample-app/pull/42"],
        );
        // Deleting the admitted row stays deleted. The q-id is not transferred
        // onto the bare row that was already in the base.
        assert_rows(
            &both,
            &both,
            &queue(&[parent, steered]),
            steered,
            &["[#q-0123456789ab]", earlier_ending],
        );

        // The operator kept the earlier spelling and added a similar sibling.
        let kept_original = queue(&[parent, earlier, steered]);
        assert_rows(
            &queue(&[parent, earlier]),
            &queue(&[parent, admitted]),
            &kept_original,
            steered,
            &[],
        );
        let base = doc_with_exchange_queue("Q.", &queue(&[parent, earlier]));
        let ours = doc_with_exchange_queue("Q.", &queue(&[parent, admitted]));
        let theirs = doc_with_exchange_queue("Q.", &kept_original);
        let state = CrdtDoc::from_text(&base).encode_state();
        let merged = merge_by_component(Some(&state), &ours, &theirs).unwrap();
        let body = body_of(&merged, "queue");
        assert_eq!(body.matches("[#q-0123456789ab]").count(), 1, "{body}");
        assert!(
            !body
                .lines()
                .any(|line| line.contains("pull/42") && line.contains("[#q-0123456789ab]")),
            "{body}"
        );
        assert!(body.contains(earlier_ending), "{body}");
    }

    /// `#promptseen`: a live row whose lifecycle projection is `👀` is the
    /// interval before prepare emits the prompt. Q-id admission replaces `👀`
    /// with `📥` for an identical spelling and for a mid-clause reword. A
    /// later merge whose live cut still has no q-id does it again. Pins and
    /// operator-action projection stay. `🚧`, `🟡`, and `☑️` stay on that same
    /// projection path.
    #[test]
    fn seen_live_row_takes_pending_when_qid_admission_projects() {
        let parent = "- ### https://example.test/sample-app/pull/41";
        let words = "Since sample-app uses the release bot, should we close the open pull request? If yes, close it with a superceded by the release bot reason.";
        let steered_words = "Since sample-app uses the release bot, should we close the open pull request? If yes, close it with a reason superceeded by the release bot + https://example.test/sample-app/pull/42.";
        let earlier = format!("  - {words}");
        let seen_same = format!("  - 👀 {words}");
        let seen_steered = format!("  - 👀 {steered_words}");
        let admitted = format!("  - 📥 {words} [#q-0123456789ab]");
        let expected_same = admitted.clone();
        let expected_steered = format!("  - 📥 {steered_words} [#q-0123456789ab]");
        assert!(generated_id_progressive_revision(&admitted, &seen_same));
        assert!(generated_id_steering_revision(&admitted, &seen_steered));
        assert!(!generated_id_progressive_revision(&admitted, &seen_steered));
        assert_eq!(
            project_generated_id_onto_live(&admitted, &seen_same),
            expected_same
        );
        assert_eq!(
            project_generated_id_onto_live(&admitted, &seen_steered),
            expected_steered
        );
        // The promoted cut already carries `📥` and the q-id. The live cut is
        // still only `👀` and still has no q-id, so the same projection runs.
        assert_eq!(
            project_generated_id_onto_live(&expected_same, &seen_same),
            expected_same
        );
        assert_eq!(
            project_generated_id_onto_live(&expected_steered, &seen_steered),
            expected_steered
        );
        let seen_pinned = format!("  - 👀 📌 {words}");
        let admitted_pinned = format!("  - 📥 📌 {words} [#q-0123456789ab]");
        assert_eq!(
            project_generated_id_onto_live(&admitted_pinned, &seen_pinned),
            admitted_pinned
        );
        let seen_operator_pinned = format!("  - 🙋👀 📌 {words}");
        let expected_operator_pinned = format!("  - 🙋📥 📌 {words} [#q-0123456789ab]");
        assert_eq!(
            project_generated_id_onto_live(&admitted_pinned, &seen_operator_pinned),
            expected_operator_pinned
        );

        let queue = |rows: &[&str]| rows.join("\n");
        let assert_rows = |base_rows: &str,
                           ours_rows: &str,
                           theirs_rows: &str,
                           present: &str,
                           absent: &[&str]| {
            let check = |body: &str, seam: &str| {
                assert!(
                    body.contains(present),
                    "{seam} lost the surviving row:\n{body}"
                );
                assert_eq!(
                    body.matches(present).count(),
                    1,
                    "{seam} duplicated the surviving row:\n{body}"
                );
                assert_eq!(
                    body.matches("[#q-0123456789ab]").count(),
                    1,
                    "{seam} duplicated the q-id:\n{body}"
                );
                for needle in absent {
                    assert!(!body.contains(needle), "{seam} kept `{needle}`:\n{body}");
                }
            };
            let base = doc_with_exchange_queue("Q.", base_rows);
            let ours = doc_with_exchange_queue("Q.", ours_rows);
            let theirs = doc_with_exchange_queue("Q.", theirs_rows);
            let state = CrdtDoc::from_text(&base).encode_state();
            let merged = merge_by_component(Some(&state), &ours, &theirs).unwrap();
            check(body_of(&merged, "queue"), "merge_by_component");
            let base_state = MultiNodeState::from_text(&base).unwrap();
            let (persisted, _) = MultiNodeState::merge(Some(&base_state), &ours, &theirs).unwrap();
            check(body_of(&persisted, "queue"), "MultiNodeState::merge");
            let reconciled =
                reconcile_component_body("queue", Some(base_rows), ours_rows, theirs_rows, false)
                    .unwrap();
            check(&reconciled, "reconcile_component_body");
        };

        let base_rows = queue(&[parent, earlier.as_str()]);
        let admitted_rows = queue(&[parent, admitted.as_str()]);
        let seen_same_rows = queue(&[parent, seen_same.as_str()]);
        let seen_steered_rows = queue(&[parent, seen_steered.as_str()]);
        // Identical spelling. `👀` and `📥` normalize to one progressive pair.
        assert_rows(
            &base_rows,
            &admitted_rows,
            &seen_same_rows,
            &expected_same,
            &["👀"],
        );
        assert_rows(
            parent,
            &admitted_rows,
            &seen_same_rows,
            &expected_same,
            &["👀"],
        );
        // A pinned nested row replaces only its lifecycle token at every
        // merge seam; the pin remains ahead of the operator's work.
        let pinned_earlier = format!("  - 📌 {words}");
        let pinned_base_rows = queue(&[parent, pinned_earlier.as_str()]);
        let pinned_admitted_rows = queue(&[parent, admitted_pinned.as_str()]);
        let pinned_seen_rows = queue(&[parent, seen_pinned.as_str()]);
        assert_rows(
            &pinned_base_rows,
            &pinned_admitted_rows,
            &pinned_seen_rows,
            &admitted_pinned,
            &["👀"],
        );
        // Mid-clause reword that leaves `👀` on the live cut.
        let earlier_ending = "superceded by the release bot reason.";
        assert_rows(
            &base_rows,
            &admitted_rows,
            &seen_steered_rows,
            &expected_steered,
            &["👀", earlier_ending],
        );
        assert_rows(
            parent,
            &admitted_rows,
            &seen_steered_rows,
            &expected_steered,
            &["👀", earlier_ending],
        );

        // Second merge. The persisted cut already has `📥` and the q-id. The
        // live cut is still the seen row and still has no q-id.
        let persisted_same = queue(&[parent, expected_same.as_str()]);
        let persisted_steered = queue(&[parent, expected_steered.as_str()]);
        assert_rows(
            &persisted_same,
            &persisted_same,
            &seen_same_rows,
            &expected_same,
            &["👀"],
        );
        assert_rows(
            &persisted_steered,
            &persisted_steered,
            &seen_steered_rows,
            &expected_steered,
            &["👀"],
        );
        assert_rows(
            &base_rows,
            &persisted_steered,
            &seen_steered_rows,
            &expected_steered,
            &["👀", earlier_ending],
        );

        for marker in ["🚧", "🟡", "☑️"] {
            let live = format!("  - {marker} {words}");
            let expected = format!("  - {marker} {words} [#q-0123456789ab]");
            assert_eq!(project_generated_id_onto_live(&admitted, &live), expected);
            assert_rows(
                &base_rows,
                &admitted_rows,
                &queue(&[parent, live.as_str()]),
                &expected,
                &["📥", "👀"],
            );
        }
        let live_running = format!("  - 🚧 {steered_words}");
        let expected_running = format!("  - 🚧 {steered_words} [#q-0123456789ab]");
        assert_eq!(
            project_generated_id_onto_live(&admitted, &live_running),
            expected_running
        );
        assert_rows(
            &base_rows,
            &admitted_rows,
            &queue(&[parent, live_running.as_str()]),
            &expected_running,
            &["📥", "👀", earlier_ending],
        );
    }

    /// A top-level queue head is `- ### 👀 <words>`. Q-id admission skips that
    /// heading token and replaces `👀` with `📥`, so the line is
    /// `- ### 📥 <words> [#q-…]`. The heading token stays ahead of the glyph,
    /// and a pin stays after it.
    /// An identical spelling, a mid-clause reword, and a later merge whose
    /// live cut still has no q-id all do this. `🚧`, `🟡`, and `☑️` stay,
    /// including after `### `.
    #[test]
    fn seen_heading_row_takes_pending_when_qid_admission_projects() {
        let anchor = "- do [#anchor]";
        let words = "Since sample-app uses the release bot, should we close the open pull request? If yes, close it with a superceded by the release bot reason.";
        let steered_words = "Since sample-app uses the release bot, should we close the open pull request? If yes, close it with a reason superceeded by the release bot + https://example.test/sample-app/pull/42.";
        let earlier = format!("- ### {words}");
        let seen_same = format!("- ### 👀 {words}");
        let seen_steered = format!("- ### 👀 {steered_words}");
        let admitted = format!("- ### 📥 {words} [#q-0123456789ab]");
        let expected_same = admitted.clone();
        let expected_steered = format!("- ### 📥 {steered_words} [#q-0123456789ab]");
        assert_eq!(
            paint_attempt_projection(&format!("- ### {words}"), "📥"),
            format!("- ### 📥 {words}")
        );
        assert!(generated_id_progressive_revision(&admitted, &seen_same));
        assert!(generated_id_steering_revision(&admitted, &seen_steered));
        assert!(!generated_id_progressive_revision(&admitted, &seen_steered));
        for (live, expected) in [
            (seen_same.as_str(), expected_same.as_str()),
            (seen_steered.as_str(), expected_steered.as_str()),
        ] {
            let projected = project_generated_id_onto_live(&admitted, live);
            assert_eq!(projected, expected);
            assert!(!projected.contains("📥 ###"), "{projected}");
            assert!(!projected.contains('👀'), "{projected}");
        }
        assert_eq!(
            project_generated_id_onto_live(&expected_same, &seen_same),
            expected_same
        );
        assert_eq!(
            project_generated_id_onto_live(&expected_steered, &seen_steered),
            expected_steered
        );
        let seen_pinned = format!("- ### 👀 📌 {words}");
        let admitted_pinned = format!("- ### 📥 📌 {words} [#q-0123456789ab]");
        assert_eq!(
            project_generated_id_onto_live(&admitted_pinned, &seen_pinned),
            admitted_pinned
        );

        let queue = |rows: &[&str]| rows.join("\n");
        let assert_rows = |base_rows: &str,
                           ours_rows: &str,
                           theirs_rows: &str,
                           present: &str,
                           absent: &[&str]| {
            let check = |body: &str, seam: &str| {
                assert!(
                    body.contains(present),
                    "{seam} lost the surviving row:\n{body}"
                );
                assert_eq!(
                    body.matches(present).count(),
                    1,
                    "{seam} duplicated the surviving row:\n{body}"
                );
                assert_eq!(
                    body.matches("[#q-0123456789ab]").count(),
                    1,
                    "{seam} duplicated the q-id:\n{body}"
                );
                assert!(
                    !body.contains("📥 ###"),
                    "{seam} painted the glyph ahead of the heading:\n{body}"
                );
                for needle in absent {
                    assert!(!body.contains(needle), "{seam} kept `{needle}`:\n{body}");
                }
            };
            let base = doc_with_exchange_queue("Q.", base_rows);
            let ours = doc_with_exchange_queue("Q.", ours_rows);
            let theirs = doc_with_exchange_queue("Q.", theirs_rows);
            let state = CrdtDoc::from_text(&base).encode_state();
            let merged = merge_by_component(Some(&state), &ours, &theirs).unwrap();
            check(body_of(&merged, "queue"), "merge_by_component");
            let base_state = MultiNodeState::from_text(&base).unwrap();
            let (persisted, _) = MultiNodeState::merge(Some(&base_state), &ours, &theirs).unwrap();
            check(body_of(&persisted, "queue"), "MultiNodeState::merge");
            let reconciled =
                reconcile_component_body("queue", Some(base_rows), ours_rows, theirs_rows, false)
                    .unwrap();
            check(&reconciled, "reconcile_component_body");
        };

        let base_rows = queue(&[anchor, earlier.as_str()]);
        let admitted_rows = queue(&[anchor, admitted.as_str()]);
        let seen_same_rows = queue(&[anchor, seen_same.as_str()]);
        let seen_steered_rows = queue(&[anchor, seen_steered.as_str()]);
        assert_rows(
            &base_rows,
            &admitted_rows,
            &seen_same_rows,
            &expected_same,
            &["👀"],
        );
        assert_rows(
            anchor,
            &admitted_rows,
            &seen_same_rows,
            &expected_same,
            &["👀"],
        );
        // The pinned top-level heading exercises merge_by_component,
        // MultiNodeState::merge, and reconcile_component_body together.
        let pinned_earlier = format!("- ### 📌 {words}");
        let pinned_base_rows = queue(&[anchor, pinned_earlier.as_str()]);
        let pinned_admitted_rows = queue(&[anchor, admitted_pinned.as_str()]);
        let pinned_seen_rows = queue(&[anchor, seen_pinned.as_str()]);
        assert_rows(
            &pinned_base_rows,
            &pinned_admitted_rows,
            &pinned_seen_rows,
            &admitted_pinned,
            &["👀", "📥 ###"],
        );
        let earlier_ending = "superceded by the release bot reason.";
        assert_rows(
            &base_rows,
            &admitted_rows,
            &seen_steered_rows,
            &expected_steered,
            &["👀", earlier_ending],
        );
        assert_rows(
            anchor,
            &admitted_rows,
            &seen_steered_rows,
            &expected_steered,
            &["👀", earlier_ending],
        );

        let persisted_same = queue(&[anchor, expected_same.as_str()]);
        let persisted_steered = queue(&[anchor, expected_steered.as_str()]);
        assert_rows(
            &persisted_same,
            &persisted_same,
            &seen_same_rows,
            &expected_same,
            &["👀"],
        );
        assert_rows(
            &persisted_steered,
            &persisted_steered,
            &seen_steered_rows,
            &expected_steered,
            &["👀"],
        );
        assert_rows(
            &base_rows,
            &persisted_steered,
            &seen_steered_rows,
            &expected_steered,
            &["👀", earlier_ending],
        );

        for marker in ["🚧", "🟡", "☑️"] {
            let live = format!("- ### {marker} {words}");
            let expected = format!("- ### {marker} {words} [#q-0123456789ab]");
            assert_eq!(project_generated_id_onto_live(&admitted, &live), expected);
            assert_rows(
                &base_rows,
                &admitted_rows,
                &queue(&[anchor, live.as_str()]),
                &expected,
                &["📥", "👀"],
            );
            let steered = format!("- ### {marker} {steered_words}");
            let expected_marker = format!("- ### {marker} {steered_words} [#q-0123456789ab]");
            assert_eq!(
                project_generated_id_onto_live(&admitted, &steered),
                expected_marker
            );
        }
    }

    #[test]
    fn low_similarity_replacement_does_not_inherit_a_qid_or_resurrect_the_removed_row() {
        let parent = "- ### https://example.test/sample-app/pull/41";
        let earlier =
            "  - Rename the sample-app release workflow and document how versions are bumped.";
        let unrelated = "  - Investigate the flaky widget snapshot in the example project suite.";
        let admitted = "  - 📥 Rename the sample-app release workflow and document how versions are bumped. [#q-0123456789ab]";
        assert!(!generated_id_steering_revision(admitted, unrelated));
        assert!(!generated_id_progressive_revision(admitted, unrelated));

        let queue = |rows: &[&str]| rows.join("\n");
        let base = doc_with_exchange_queue("Q.", &queue(&[parent, earlier]));
        let ours = doc_with_exchange_queue("Q.", &queue(&[parent, admitted]));
        let theirs = doc_with_exchange_queue("Q.", &queue(&[parent, unrelated]));
        let state = CrdtDoc::from_text(&base).encode_state();
        let merged = merge_by_component(Some(&state), &ours, &theirs).unwrap();
        let body = body_of(&merged, "queue");
        assert!(body.contains(unrelated), "{body}");
        assert!(!body.contains("[#q-0123456789ab]"), "{body}");
        assert!(!body.contains("versions are bumped"), "{body}");
        let base_state = MultiNodeState::from_text(&base).unwrap();
        let (persisted, _) = MultiNodeState::merge(Some(&base_state), &ours, &theirs).unwrap();
        let body = body_of(&persisted, "queue");
        assert!(body.contains(unrelated), "{body}");
        assert!(!body.contains("[#q-0123456789ab]"), "{body}");
        assert!(!body.contains("versions are bumped"), "{body}");

        // Two different additions over a base that lacks both stay distinct.
        let base = doc_with_exchange_queue("Q.", parent);
        let state = CrdtDoc::from_text(&base).encode_state();
        let merged = merge_by_component(Some(&state), &ours, &theirs).unwrap();
        let body = body_of(&merged, "queue");
        assert!(body.contains(unrelated), "{body}");
        assert!(body.contains("[#q-0123456789ab]"), "{body}");
        assert!(body.contains("versions are bumped"), "{body}");
        assert_eq!(body.matches("[#q-0123456789ab]").count(), 1, "{body}");
        assert!(
            !body
                .lines()
                .any(|line| line.contains("flaky widget") && line.contains("[#q-0123456789ab]")),
            "{body}"
        );
    }

    #[test]
    fn two_steering_candidates_do_not_take_one_admitted_qid() {
        let _guard = crate::document_cell::CELL_MERGE_ENV_LOCK.lock();
        let parent = "- ### https://example.test/sample-app/pull/41";
        let earlier = "  - Since sample-app uses the release bot, should we close the open pull request? If yes, close it with a superceded by the release bot reason.";
        let first = "  - Since sample-app uses the release bot, should we close the open pull request? If yes, close it with a note that the release bot superceded it.";
        let second = "  - Since sample-app uses the release bot, should we close the open pull request? If yes, close it with the release bot reason and a follow-up link.";
        let admitted = "  - 📥 Since sample-app uses the release bot, should we close the open pull request? If yes, close it with a superceded by the release bot reason. [#q-0123456789ab]";
        assert!(generated_id_steering_revision(admitted, first));
        assert!(generated_id_steering_revision(admitted, second));

        let queue = |rows: &[&str]| rows.join("\n");
        let base = doc_with_exchange_queue("Q.", &queue(&[parent, earlier]));
        let ours = doc_with_exchange_queue("Q.", &queue(&[parent, admitted]));
        let theirs = doc_with_exchange_queue("Q.", &queue(&[parent, first, second]));
        let state = CrdtDoc::from_text(&base).encode_state();
        let merged = merge_by_component(Some(&state), &ours, &theirs).unwrap();
        let body = body_of(&merged, "queue");
        assert!(body.contains("a note that the release bot"), "{body}");
        assert!(body.contains("a follow-up link"), "{body}");
        assert_eq!(body.matches("[#q-0123456789ab]").count(), 1, "{body}");
        assert!(
            !body.lines().any(|line| {
                (line.contains("a note that the release bot") || line.contains("a follow-up link"))
                    && line.contains("[#q-0123456789ab]")
            }),
            "{body}"
        );
        let base_state = MultiNodeState::from_text(&base).unwrap();
        let (persisted, _) = MultiNodeState::merge(Some(&base_state), &ours, &theirs).unwrap();
        let body = body_of(&persisted, "queue");
        assert!(body.contains("a note that the release bot"), "{body}");
        assert!(body.contains("a follow-up link"), "{body}");
        assert!(
            !body.lines().any(|line| {
                (line.contains("a note that the release bot") || line.contains("a follow-up link"))
                    && line.contains("[#q-0123456789ab]")
            }),
            "{body}"
        );
    }

    #[test]
    fn generated_id_promotion_never_collapses_ambiguous_operator_prompts() {
        let stem = "Create a public repository reference check";
        let admitted = format!("- ### 📥 {stem} [#q-7118ebcd6068]");
        let first = format!("- 📥 {stem}.");
        let second = format!("- 📥 {stem} for documentation.");
        let base = doc_with_exchange_queue("Q.", "- do [#anchor]");
        let ours = doc_with_exchange_queue("Q.", &format!("- do [#anchor]\n{admitted}"));
        let theirs = doc_with_exchange_queue("Q.", &format!("- do [#anchor]\n{first}\n{second}"));
        let state = CrdtDoc::from_text(&base).encode_state();

        let merged = merge_by_component(Some(&state), &ours, &theirs).unwrap();
        let queue_body = body_of(&merged, "queue");
        assert!(queue_body.contains(&first), "{queue_body}");
        assert!(queue_body.contains(&second), "{queue_body}");
    }

    #[test]
    fn generated_id_promotion_pairs_distinct_prompts_by_anchor_gap() {
        let stem = "Create a public repository reference check";
        let first_admitted = format!("- ### 📥 {stem} [#q-111111111111]");
        let second_admitted = format!("- ### 📥 {stem} [#q-222222222222]");
        let edited = format!("- 📥 {stem}.");
        let base_rows =
            "- before [#anchor-before]\n- middle [#anchor-middle]\n- after [#anchor-after]";
        let ours_rows = format!(
            "- before [#anchor-before]\n{first_admitted}\n- middle [#anchor-middle]\n{second_admitted}\n- after [#anchor-after]"
        );
        let theirs_rows = format!(
            "- before [#anchor-before]\n{edited}\n- middle [#anchor-middle]\n{edited}\n- after [#anchor-after]"
        );
        let base = doc_with_exchange_queue("Q.", base_rows);
        let ours = doc_with_exchange_queue("Q.", &ours_rows);
        let theirs = doc_with_exchange_queue("Q.", &theirs_rows);
        let expected_first = format!("- ### 📥 {stem}. [#q-111111111111]");
        let expected_second = format!("- ### 📥 {stem}. [#q-222222222222]");

        let state = CrdtDoc::from_text(&base).encode_state();
        let merged = merge_by_component(Some(&state), &ours, &theirs).unwrap();
        let queue_body = body_of(&merged, "queue");
        assert_eq!(queue_body.matches(stem).count(), 2, "{queue_body}");
        assert!(queue_body.contains(&expected_first), "{queue_body}");
        assert!(queue_body.contains(&expected_second), "{queue_body}");

        let base_state = MultiNodeState::from_text(&base).unwrap();
        let (persisted, _) = MultiNodeState::merge(Some(&base_state), &ours, &theirs).unwrap();
        let queue_body = body_of(&persisted, "queue");
        assert_eq!(queue_body.matches(stem).count(), 2, "{queue_body}");
        assert!(queue_body.contains(&expected_first), "{queue_body}");
        assert!(queue_body.contains(&expected_second), "{queue_body}");
    }

    #[test]
    fn generated_response_appends_after_concurrent_operator_children() {
        let parent = "- ### sample pull request [#q-0123456789ab]";
        let operator_comment =
            "  - %% fix(bossroom): let the SDK resume a room after the demo drops its client %%";
        let response = "  - **Response [#r-0123456789ab]**";
        let timestamp = "    - **Timestamp:** 2026-11-09T15:27:07.000Z";
        let queue = |rows: &[&str]| rows.join("\n");
        let base = doc_with_exchange_queue("Q.", &queue(&[parent]));
        let state = CrdtDoc::from_text(&base).encode_state();

        // The response projection and the operator comment are concurrent
        // children of the same row. Generated metadata appends to the live
        // operator subtree instead of taking the first slot after the parent.
        let ours = doc_with_exchange_queue("Q.", &queue(&[parent, response, timestamp]));
        let theirs = doc_with_exchange_queue("Q.", &queue(&[parent, operator_comment]));
        let expected = queue(&[parent, operator_comment, response, timestamp]);

        let ours_queue = queue_component_bodies(&ours);
        let ours_children = split_list_children(ours_queue[0]).unwrap();
        assert!(
            ours_children
                .iter()
                .any(|child| child.key.starts_with("gen:")),
            "response fixture must carry generated-row identity: {:?}",
            ours_children
                .iter()
                .map(|child| child.key.as_str())
                .collect::<Vec<_>>()
        );
        let base_queue = queue_component_bodies(&base);
        let theirs_queue = queue_component_bodies(&theirs);
        let reconciled = reconcile_component_body(
            "queue",
            Some(base_queue[0]),
            ours_queue[0],
            theirs_queue[0],
            false,
        )
        .unwrap();
        assert!(
            reconciled.contains(&expected),
            "keyed component reconciliation prepended generated response metadata:\n{reconciled}"
        );

        let merged = merge_by_component(Some(&state), &ours, &theirs).unwrap();
        assert!(
            merged.contains(&expected),
            "component merge prepended generated response metadata:\n{merged}"
        );

        let base_state = MultiNodeState::from_text(&base).unwrap();
        let (persisted, _) = MultiNodeState::merge(Some(&base_state), &ours, &theirs).unwrap();
        assert!(
            persisted.contains(&expected),
            "document-cell merge prepended generated response metadata:\n{persisted}"
        );
    }

    /// A retained completion projection may add its response tree while the
    /// live editor independently removes the owning queue row. The owner
    /// deletion wins, and its generated children must not be promoted into an
    /// orphaned queue prefix. Unrelated live work still survives.
    #[test]
    fn generated_response_is_removed_with_its_concurrently_deleted_owner() {
        let parent = "- ### Review the current run";
        let response = "  - **Response [#r-0123456789ab]**";
        let timestamp = "    - **Timestamp:** 2026-11-09T15:27:07.000Z";
        let summary = "    - **Summary:** The review is complete.";
        let follow_up = "- ### Apply the supported closeouts";
        let queue = |rows: &[&str]| rows.join("\n");
        let base = doc_with_exchange_queue("Q.", &queue(&[parent]));
        let ours = doc_with_exchange_queue(
            "Q.",
            &queue(&[parent, response, timestamp, summary, follow_up]),
        );
        let theirs = doc_with_exchange_queue("Q.", &queue(&[follow_up]));
        let expected = queue(&[follow_up]);

        let base_queue = queue_component_bodies(&base);
        let ours_queue = queue_component_bodies(&ours);
        let theirs_queue = queue_component_bodies(&theirs);
        let reconciled = reconcile_component_body(
            "queue",
            Some(base_queue[0]),
            ours_queue[0],
            theirs_queue[0],
            false,
        )
        .unwrap();
        assert_eq!(reconciled.trim(), expected);

        let state = CrdtDoc::from_text(&base).encode_state();
        let merged = merge_by_component(Some(&state), &ours, &theirs).unwrap();
        let merged_queue = body_of(&merged, "queue");
        assert_eq!(merged_queue.trim(), expected);

        let base_state = MultiNodeState::from_text(&base).unwrap();
        let (persisted, _) = MultiNodeState::merge(Some(&base_state), &ours, &theirs).unwrap();
        let persisted_queue = body_of(&persisted, "queue");
        assert_eq!(persisted_queue.trim(), expected);
    }

    #[test]
    fn reconcile_exchange_prompt_between_blocks_converges_with_new_block() {
        // Acceptance (b): a user prompt inserted between two committed `### Re:`
        // blocks while the agent appends a new block must converge with all three
        // blocks present and zero cross-block splice (each heading exactly once).
        let r1 = "### Re: first — opus\n\nFirst answer.\n\n";
        let r2 = "### Re: second — opus\n\nSecond answer.\n\n";
        let base = doc_with_exchange_queue(&format!("{r1}{r2}"), "- do [#a1]");
        let base_state = CrdtDoc::from_text(&base).encode_state();

        let r3 = "### Re: third — opus\n\nThird answer.\n\n";
        let ours = doc_with_exchange_queue(&format!("{r1}{r2}{r3}"), "- do [#a1]");
        let theirs = doc_with_exchange_queue(
            &format!("{r1}❯ a prompt typed between blocks\n\n{r2}"),
            "- do [#a1]",
        );

        let merged = merge_by_component(Some(&base_state), &ours, &theirs).unwrap();
        assert!(merged.contains("### Re: first"), "block 1 lost:\n{merged}");
        assert!(merged.contains("### Re: second"), "block 2 lost:\n{merged}");
        assert!(
            merged.contains("### Re: third"),
            "appended block 3 lost:\n{merged}"
        );
        assert!(
            merged.contains("a prompt typed between blocks"),
            "interleaved operator prompt lost:\n{merged}"
        );
        assert_eq!(
            merged.matches("### Re: first").count(),
            1,
            "block 1 cross-spliced/duplicated:\n{merged}"
        );
        assert_eq!(
            merged.matches("### Re: third").count(),
            1,
            "block 3 cross-spliced/duplicated:\n{merged}"
        );
    }

    #[test]
    fn reconcile_queue_edit_supersedes_completion_of_old_revision() {
        let base = doc_with_exchange_queue("Q.", "- do [#task] use the old option");
        let ours = doc_with_exchange_queue(
            "Q.\n\n### Re: task\n\nFinished the old request.",
            "- ~~do [#task] use the old option~~",
        );
        for edited in [
            "- do [#task] use the new option",
            "- do [#task] use the old option\n  Also preserve the extra detail.",
        ] {
            let theirs = doc_with_exchange_queue("Q.", edited);
            let state = CrdtDoc::from_text(&base).encode_state();
            let merged = merge_by_component(Some(&state), &ours, &theirs).unwrap();
            assert!(merged.contains(edited), "edited instruction lost: {merged}");
            assert!(
                !merged.contains("~~do [#task]"),
                "new revision consumed: {merged}"
            );
            assert!(merged.contains("Finished the old request."));
        }
    }

    #[test]
    fn reconcile_queue_preserves_concurrent_user_item_addition() {
        // The #queue-user-edit-overwrite class: the operator adds a new queue item
        // (theirs) while the agent edits a different item (ours). Keyed
        // reconciliation treats the new item as a pure insert — never dropped.
        let base = doc_with_exchange_queue("Q.", "- do [#a1]");
        let base_state = CrdtDoc::from_text(&base).encode_state();
        let ours = doc_with_exchange_queue("Q.", "- do [#a1] agent touched");
        let theirs = doc_with_exchange_queue("Q.", "- do [#a1]\n- do [#user-added]");

        let merged = merge_by_component(Some(&base_state), &ours, &theirs).unwrap();
        assert!(
            merged.contains("[#user-added]"),
            "concurrent user queue addition dropped:\n{merged}"
        );
        assert!(
            merged.contains("agent touched"),
            "concurrent agent item edit lost:\n{merged}"
        );
    }

    #[test]
    fn reconcile_queue_progressive_free_text_revisions_keep_live_operator_text() {
        // The base predates a newly typed free-text line. A retained agent cut
        // has two intermediate spellings while the live editor has the final
        // spelling. Text-derived keys must not turn those drafts into siblings.
        let base = doc_with_exchange_queue("Q.", "- do [#anchor]");
        let base_state = CrdtDoc::from_text(&base).encode_state();
        let ours = doc_with_exchange_queue(
            "Q.",
            "- do [#anchor]\n- draft request\n- refined draft request",
        );
        let theirs = doc_with_exchange_queue("Q.", "- do [#anchor]\n- final operator request");

        let merged = merge_by_component(Some(&base_state), &ours, &theirs).unwrap();
        let queue_body = body_of(&merged, "queue");
        assert_eq!(queue_body.matches("final operator request").count(), 1);
        assert!(!queue_body.contains("draft request"), "{queue_body}");
        assert!(
            !queue_body.contains("refined draft request"),
            "{queue_body}"
        );
    }

    #[test]
    fn reconcile_queue_nested_typing_revision_does_not_materialize_sibling_rows() {
        let doc = |rows: &str| {
            format!(
                "# SDK\n\n## Main <!-- agent:run id=\"main\" subagents priority -->\n{rows}\n<!-- /agent:run -->\n"
            )
        };
        let base = doc("- [#tdprovauth]");
        let base_state = CrdtDoc::from_text(&base).encode_state();
        let prefix =
            "  - 📥 We will support anonymous interactions. The P2P ADRs define the auth rules. ";
        let draft = format!(
            "{prefix}Create an ADR to promote the P2P auth rules to general Haiven Rules to codify #chat-ploic"
        );
        let final_row = format!(
            "{prefix}Promote the P2P auth rules to general Haiven Rules to codify #chat-policy."
        );
        for (ours_rows, theirs_rows) in [
            (draft.to_string(), final_row.to_string()),
            (format!("{draft}\n{final_row}"), final_row.to_string()),
            (draft.to_string(), format!("{final_row}\n{final_row}")),
            (
                format!("{draft}\n{final_row}"),
                format!("{final_row}\n{final_row}"),
            ),
        ] {
            let ours = doc(&format!("- [#tdprovauth]\n{ours_rows}"));
            let theirs = doc(&format!("- [#tdprovauth]\n{theirs_rows}"));

            let merged = merge_by_component(Some(&base_state), &ours, &theirs).unwrap();
            assert_eq!(
                merged.matches("Promote the P2P auth rules").count(),
                1,
                "{merged}"
            );
            assert!(!merged.contains("Create an ADR"), "{merged}");
            assert!(!merged.contains("#chat-ploic"), "{merged}");
        }
    }

    /// Claim projection while the operator is still typing one free-text run row.
    ///
    /// The claim side carries the finished row with `🚧 [#subagent:…#1]`. The
    /// live side carries that same row plus a strict prefix fragment (`If the
    /// claiming`). One logical row must stay one live row, and the fragment
    /// must not remain its own head. A lost row and an unrelated prompt stay.
    #[test]
    fn claim_marker_while_typing_does_not_duplicate_a_row_or_keep_its_prefix() {
        let doc = |rows: &str| {
            format!(
                "# SDK\n\n## Main <!-- agent:run id=\"main\" subagents priority -->\n{rows}\n<!-- /agent:run -->\n"
            )
        };
        let lost = "- 📫 [#subagent:keptlost#1] this lost row must stay";
        let unrelated = "- do [#other] an unrelated prompt that must survive";
        let tmux = "On this machine + Idea session, tmux auto-sync opened an in-editor terminal that errorred when linking to tmux. Note that the agent-doc sessions crashed due to the socket failing.";
        let shell = "If the claiming tmux pane for a document is in shell (no agent-doc start running), the supervisor should run `agent-doc start` in all cases. In this specific case, the agent-doc socket was deleted by an external process. This left the tmux panes in the shell. Run Agent Doc should start agent-doc if not already in a session.";
        let prefix = "If the claiming";
        let claimed_tmux = format!("- 🚧 [#subagent:tmuxsyncerr#1] {tmux}");
        let claimed_shell = format!("- 🚧 [#subagent:shellstart#1] {shell}");
        let live_tmux = format!("- {tmux}");
        let live_shell = format!("- {shell}");
        let live_prefix = format!("- {prefix}");

        let assert_one_logical_row = |merged: &str| {
            let run = merged
                .split("<!-- agent:run")
                .nth(1)
                .and_then(|rest| rest.split("<!-- /agent:run -->").next())
                .unwrap_or(merged);
            let heads = run
                .lines()
                .filter(|line| line.starts_with("- ") && !line.starts_with("- ###"))
                .collect::<Vec<_>>();
            let tmux_heads = heads.iter().filter(|line| line.contains(tmux)).count();
            let shell_heads = heads
                .iter()
                .filter(|line| line.contains("Run Agent Doc should start"))
                .count();
            assert_eq!(tmux_heads, 1, "tmux row forked:\n{merged}");
            assert_eq!(shell_heads, 1, "shell row forked:\n{merged}");
            assert!(
                !heads.iter().any(|line| {
                    let work = line.trim_start_matches("- ").trim();
                    work == prefix || work == format!("🚧 {prefix}")
                }),
                "prefix fragment kept as its own head:\n{merged}"
            );
            assert!(merged.contains("this lost row must stay"), "{merged}");
            assert!(
                merged.contains("an unrelated prompt that must survive"),
                "{merged}"
            );
            assert!(merged.contains("[#subagent:tmuxsyncerr#1]"), "{merged}");
            assert!(merged.contains("[#subagent:shellstart#1]"), "{merged}");
        };

        // Base predates both prompts. Claim writes the finished marked rows
        // while the editor still holds the finished rows plus the prefix.
        let base = doc(&format!("{lost}\n{unrelated}"));
        let base_state = CrdtDoc::from_text(&base).encode_state();
        let ours = doc(&format!(
            "{lost}\n{unrelated}\n{claimed_tmux}\n{claimed_shell}"
        ));
        let theirs = doc(&format!(
            "{lost}\n{unrelated}\n{live_tmux}\n{live_prefix}\n{live_shell}"
        ));
        let merged = merge_by_component(Some(&base_state), &ours, &theirs).unwrap();
        assert_one_logical_row(&merged);

        // The lines already exist and claim paints the marker while the
        // operator's cut still contains the strict prefix fragment.
        let base_typed = doc(&format!("{lost}\n{unrelated}\n{live_tmux}\n{live_shell}"));
        let base_typed_state = CrdtDoc::from_text(&base_typed).encode_state();
        let merged_while_typing =
            merge_by_component(Some(&base_typed_state), &ours, &theirs).unwrap();
        assert_one_logical_row(&merged_while_typing);

        // The operator has only the prefix so far. The claim side already
        // holds the finished marked row from the same line, so the unchanged
        // prefix is that claim's replacement and is not a settled sibling.
        let base_prefix = doc(&format!("{lost}\n{unrelated}\n{live_prefix}"));
        let base_prefix_state = CrdtDoc::from_text(&base_prefix).encode_state();
        let ours_shell = doc(&format!("{lost}\n{unrelated}\n{claimed_shell}"));
        let theirs_prefix = doc(&format!("{lost}\n{unrelated}\n{live_prefix}"));
        let merged_prefix_only =
            merge_by_component(Some(&base_prefix_state), &ours_shell, &theirs_prefix).unwrap();
        assert_eq!(
            merged_prefix_only
                .matches("Run Agent Doc should start")
                .count(),
            1,
            "{merged_prefix_only}"
        );
        assert!(
            !merged_prefix_only.lines().any(|line| {
                line.trim() == "- If the claiming" || line.trim() == "If the claiming"
            }),
            "{merged_prefix_only}"
        );
        assert!(
            merged_prefix_only.contains("[#subagent:shellstart#1]"),
            "{merged_prefix_only}"
        );
        assert!(
            merged_prefix_only.contains("this lost row must stay"),
            "{merged_prefix_only}"
        );
        assert!(
            merged_prefix_only.contains("an unrelated prompt that must survive"),
            "{merged_prefix_only}"
        );

        // The editor raced: the finished shell row was captured twice with the
        // prefix between the copies, and claim had already painted both copies.
        let claimed_twice = doc(&format!(
            "{lost}\n{unrelated}\n{claimed_shell}\n{live_prefix}\n{claimed_shell}"
        ));
        let merged_raced =
            merge_by_component(Some(&base_state), &ours_shell, &claimed_twice).unwrap();
        assert_eq!(
            merged_raced.matches("Run Agent Doc should start").count(),
            1,
            "{merged_raced}"
        );
        assert!(
            !merged_raced.lines().any(|line| {
                line.trim() == "- If the claiming" || line.trim() == "If the claiming"
            }),
            "{merged_raced}"
        );
        assert!(
            merged_raced.contains("[#subagent:shellstart#1]"),
            "{merged_raced}"
        );
        assert_eq!(
            merged_raced.matches("[#subagent:shellstart#1]").count(),
            1,
            "{merged_raced}"
        );
        assert!(
            merged_raced.contains("this lost row must stay"),
            "{merged_raced}"
        );
        assert!(
            merged_raced.contains("an unrelated prompt that must survive"),
            "{merged_raced}"
        );
    }

    /// GH #465: one typed prompt cut inside a word (`off` / `offline`) is one
    /// row. A whitespace-only prefix check kept the fragment beside the
    /// finished line until a later self-repair.
    #[test]
    fn midword_typing_prefix_does_not_become_a_second_queue_row() {
        let prefix = "Is there a UI that shows which reports are downloaded for off";
        let full = "Is there a UI that shows which reports are downloaded for offline usage?";
        let anchor = "- do [#anchor]";
        let prefix_row = format!("- {prefix}");
        let full_row = format!("- {full}");
        let assert_only_full = |body: &str| {
            let rows = body
                .lines()
                .filter(|line| line.contains("downloaded for"))
                .collect::<Vec<_>>();
            assert_eq!(rows, vec![full_row.as_str()], "{body}");
        };
        let merge_both = |base_rows: &str, ours_rows: &str, theirs_rows: &str| {
            let base = doc_with_exchange_queue("Q.", base_rows);
            let ours = doc_with_exchange_queue("Q.", ours_rows);
            let theirs = doc_with_exchange_queue("Q.", theirs_rows);
            let state = CrdtDoc::from_text(&base).encode_state();
            let merged = merge_by_component(Some(&state), &ours, &theirs).unwrap();
            assert_only_full(body_of(&merged, "queue"));
            let base_state = MultiNodeState::from_text(&base).unwrap();
            let (persisted, _) = MultiNodeState::merge(Some(&base_state), &ours, &theirs).unwrap();
            assert_only_full(body_of(&persisted, "queue"));
        };

        // Neither spelling is settled. The fragment is on the agent cut, the
        // editor cut, or already forked onto both sides of the editor cut.
        merge_both(
            anchor,
            &format!("{anchor}\n{prefix_row}"),
            &format!("{anchor}\n{full_row}"),
        );
        merge_both(
            anchor,
            &format!("{anchor}\n{full_row}"),
            &format!("{anchor}\n{prefix_row}"),
        );
        merge_both(
            anchor,
            &format!("{anchor}\n{prefix_row}"),
            &format!("{anchor}\n{prefix_row}\n{full_row}"),
        );
        merge_both(
            anchor,
            &format!("{anchor}\n{full_row}"),
            &format!("{anchor}\n{full_row}\n{prefix_row}"),
        );

        // Admission projected a q-id onto the fragment while the editor holds
        // the finished line, and while the editor already shows both.
        let admitted = format!("- 📥 {prefix} [#q-0123456789ab]");
        let base = doc_with_exchange_queue("Q.", anchor);
        let ours = doc_with_exchange_queue("Q.", &format!("{anchor}\n{admitted}"));
        for theirs_rows in [
            format!("{anchor}\n{full_row}"),
            format!("{anchor}\n{prefix_row}\n{full_row}"),
        ] {
            let theirs = doc_with_exchange_queue("Q.", &theirs_rows);
            let state = CrdtDoc::from_text(&base).encode_state();
            let merged = merge_by_component(Some(&state), &ours, &theirs).unwrap();
            let body = body_of(&merged, "queue");
            assert_eq!(body.matches(full).count(), 1, "{body}");
            assert_eq!(body.matches("[#q-0123456789ab]").count(), 1, "{body}");
            assert!(
                !body
                    .lines()
                    .any(|line| line.contains(prefix) && !line.contains(full)),
                "{body}"
            );
            let base_state = MultiNodeState::from_text(&base).unwrap();
            let (persisted, _) = MultiNodeState::merge(Some(&base_state), &ours, &theirs).unwrap();
            let body = body_of(&persisted, "queue");
            assert_eq!(body.matches(full).count(), 1, "{body}");
            assert_eq!(body.matches("[#q-0123456789ab]").count(), 1, "{body}");
            assert!(
                !body
                    .lines()
                    .any(|line| line.contains(prefix) && !line.contains(full)),
                "{body}"
            );
        }

        // Deleting the tail inside a word of a settled row keeps that edit.
        // The shorter spelling is the newest text, not an unfinished fragment.
        let settled = doc_with_exchange_queue("Q.", &format!("{anchor}\n{full_row}"));
        let state = CrdtDoc::from_text(&settled).encode_state();
        let shortened = merge_by_component(
            Some(&state),
            &settled,
            &doc_with_exchange_queue("Q.", &format!("{anchor}\n{prefix_row}")),
        )
        .unwrap();
        let body = body_of(&shortened, "queue");
        assert_eq!(
            body.lines()
                .filter(|line| line.contains("downloaded for"))
                .collect::<Vec<_>>(),
            vec![prefix_row.as_str()],
            "{body}"
        );
    }

    /// A two-character stem is a different row. `squash and me` is not a cut of
    /// `squash and merge` or `squash and merge after CI`. Three characters of
    /// the word (`mer` / `merge`) still collapse.
    #[test]
    fn two_character_midword_stem_is_not_a_typing_fragment() {
        assert!(
            !strict_typed_prefix("squash and me", "squash and merge after CI"),
            "two-character stem must not be a typed prefix"
        );
        assert!(
            !strict_typed_prefix("squash and me", "squash and merge"),
            "two-character stem must not be a typed prefix of the sibling"
        );
        assert!(strict_typed_prefix(
            "Is there a UI that shows which reports are downloaded for off",
            "Is there a UI that shows which reports are downloaded for offline usage?",
        ));
        let anchor = "- do [#anchor]";
        let merge_row = "- squash and merge";
        let short = "- squash and me";
        let longer = "- squash and merge after CI";
        let stem = "- squash and mer";
        let assert_rows = |base_rows: &str,
                           ours_rows: &str,
                           theirs_rows: &str,
                           present: &[&str],
                           absent: &[&str]| {
            let check = |body: &str, seam: &str| {
                for needle in present {
                    assert!(
                        body.lines().any(|line| line.trim() == *needle),
                        "{seam} missing `{needle}`:\n{body}"
                    );
                }
                for needle in absent {
                    assert!(
                        !body.lines().any(|line| line.trim() == *needle),
                        "{seam} kept `{needle}`:\n{body}"
                    );
                }
            };
            let base = doc_with_exchange_queue("Q.", base_rows);
            let ours = doc_with_exchange_queue("Q.", ours_rows);
            let theirs = doc_with_exchange_queue("Q.", theirs_rows);
            let state = CrdtDoc::from_text(&base).encode_state();
            let merged = merge_by_component(Some(&state), &ours, &theirs).unwrap();
            check(body_of(&merged, "queue"), "merge");
            let base_state = MultiNodeState::from_text(&base).unwrap();
            let (persisted, _) = MultiNodeState::merge(Some(&base_state), &ours, &theirs).unwrap();
            check(body_of(&persisted, "queue"), "persisted");
        };

        // Settled sibling plus a two-character stem added beside it.
        assert_rows(
            &format!("{anchor}\n{merge_row}"),
            &format!("{anchor}\n{merge_row}"),
            &format!("{anchor}\n{merge_row}\n{short}"),
            &[merge_row, short],
            &[],
        );
        // Both spellings are one operator cut. Neither is a fragment.
        assert_rows(
            anchor,
            anchor,
            &format!("{anchor}\n{short}\n{longer}"),
            &[short, longer],
            &[],
        );
        // A two-character stem on the operator cut is not the agent's longer row.
        assert_rows(
            anchor,
            &format!("{anchor}\n{longer}"),
            &format!("{anchor}\n{short}"),
            &[short],
            &[longer],
        );
        // Three characters of the word, split across the cuts, still collapse.
        assert_rows(
            anchor,
            &format!("{anchor}\n{longer}"),
            &format!("{anchor}\n{stem}"),
            &[longer],
            &[stem],
        );
    }

    #[test]
    fn displaced_pending_projection_is_repaired_from_exact_editor_intent() {
        let wrap =
            |row: &str| format!("<!-- agent:run id=\"main\" -->\n{row}\n<!-- /agent:run -->\n");
        let work = "agent-doc uses subagents for blocked harness actions.";
        let canonical_before = wrap(&format!("- 📥 {work}"));
        let editor_before = wrap(&format!("- {work}"));
        let editor_after = wrap(&format!("- When {work}"));
        let union_after = wrap(&format!("- When 📥 {work}"));

        assert_eq!(
            repair_displaced_attempt_projection(
                &canonical_before,
                &union_after,
                &editor_before,
                &editor_after,
            ),
            Some(wrap(&format!("- 📥 When {work}"))),
        );
        assert_eq!(
            repair_displaced_attempt_projection(
                &editor_before,
                &union_after,
                &editor_before,
                &editor_after,
            ),
            None,
            "an operator-authored glyph without a binary-owned prefix witness is untouched",
        );
    }

    #[test]
    fn settled_free_text_prefix_stays_when_a_longer_sibling_is_added() {
        let doc =
            |rows: &str| format!("<!-- agent:run id=\"main\" -->\n{rows}\n<!-- /agent:run -->\n");
        let short = "- update the docs for the queue";
        let long = "- update the docs for the queue and write the release note";
        let base = doc(short);
        let base_state = CrdtDoc::from_text(&base).encode_state();
        let unchanged = doc(short);
        let added = doc(&format!("{short}\n{long}"));
        for (ours, theirs) in [(unchanged.clone(), added.clone()), (added, unchanged)] {
            let merged = merge_by_component(Some(&base_state), &ours, &theirs).unwrap();
            assert!(merged.lines().any(|line| line.trim() == short), "{merged}");
            assert!(merged.lines().any(|line| line.trim() == long), "{merged}");
        }
    }

    #[test]
    fn settled_lost_prefix_stays_when_a_longer_sibling_is_added() {
        let doc =
            |rows: &str| format!("<!-- agent:run id=\"main\" -->\n{rows}\n<!-- /agent:run -->\n");
        let lost = "- 📫 [#subagent:keptlost#1] update the docs for the queue";
        let long = "- update the docs for the queue and write the release note";
        let base = doc(lost);
        let base_state = CrdtDoc::from_text(&base).encode_state();
        let merged = merge_by_component(
            Some(&base_state),
            &doc(lost),
            &doc(&format!("{lost}\n{long}")),
        )
        .unwrap();
        assert!(
            merged
                .lines()
                .any(|line| line.contains("[#subagent:keptlost#1]") && line.contains('📫')),
            "{merged}"
        );
        assert!(merged.lines().any(|line| line.trim() == long), "{merged}");
        assert!(
            !merged
                .lines()
                .any(|line| line.trim() == long && line.contains('📫')),
            "{merged}"
        );
    }

    #[test]
    fn settled_parent_prefix_stays_when_a_longer_nested_step_is_added() {
        let doc =
            |rows: &str| format!("<!-- agent:run id=\"main\" -->\n{rows}\n<!-- /agent:run -->\n");
        let parent = "- ship the queue";
        let nested = "  - ship the queue after the docs are updated";
        let base = doc(parent);
        let base_state = CrdtDoc::from_text(&base).encode_state();
        let merged = merge_by_component(
            Some(&base_state),
            &doc(parent),
            &doc(&format!("{parent}\n{nested}")),
        )
        .unwrap();
        assert!(merged.lines().any(|line| line.trim() == parent), "{merged}");
        assert!(
            merged.lines().any(|line| line.trim() == nested.trim()),
            "{merged}"
        );
    }

    #[test]
    fn claim_on_unbacked_prefix_projects_onto_one_longer_continuation() {
        let doc =
            |rows: &str| format!("<!-- agent:run id=\"main\" -->\n{rows}\n<!-- /agent:run -->\n");
        let anchor = "- do [#anchor]";
        let claimed =
            "- 🚧 [#subagent:shellstart#1] If the claiming tmux pane for a document is in shell";
        let longer = "- If the claiming tmux pane for a document is in shell and the supervisor should run agent-doc start";
        let expected = "- 🚧 [#subagent:shellstart#1] If the claiming tmux pane for a document is in shell and the supervisor should run agent-doc start";
        let base = doc(anchor);
        let base_state = CrdtDoc::from_text(&base).encode_state();
        let ours = doc(&format!("{anchor}\n{claimed}"));
        let theirs = doc(&format!("{anchor}\n{longer}"));
        let merged = merge_by_component(Some(&base_state), &ours, &theirs).unwrap();
        assert!(
            merged.lines().any(|line| line.trim() == expected),
            "{merged}"
        );
        assert_eq!(
            merged.matches("[#subagent:shellstart#1]").count(),
            1,
            "{merged}"
        );
        assert!(
            !merged.lines().any(|line| line.trim() == claimed),
            "{merged}"
        );

        let longer_b =
            "- If the claiming tmux pane for a document is in shell then report the socket failure";
        let merged_two = merge_by_component(
            Some(&base_state),
            &ours,
            &doc(&format!("{anchor}\n{longer}\n{longer_b}")),
        )
        .unwrap();
        assert!(
            !merged_two.contains("[#subagent:shellstart#1]"),
            "{merged_two}"
        );
        assert!(
            merged_two.lines().any(|line| line.trim() == longer),
            "{merged_two}"
        );
        assert!(
            merged_two.lines().any(|line| line.trim() == longer_b),
            "{merged_two}"
        );
    }

    #[test]
    fn reconcile_queue_keeps_operator_authored_identical_rows_without_revision_evidence() {
        let doc =
            |rows: &str| format!("<!-- agent:run id=\"main\" -->\n{rows}\n<!-- /agent:run -->\n");
        let base = doc("- [#tdprovauth]");
        let base_state = CrdtDoc::from_text(&base).encode_state();
        let repeated = "  - 📥 intentionally repeat this effect";
        let ours = base.clone();
        let theirs = doc(&format!("- [#tdprovauth]\n{repeated}\n{repeated}"));

        let merged = merge_by_component(Some(&base_state), &ours, &theirs).unwrap();
        assert_eq!(
            merged.matches("intentionally repeat this effect").count(),
            2
        );
    }

    #[test]
    fn reconcile_queue_editor_subset_removes_stale_free_text_revision() {
        // The retained agent cut captured both spellings before the operator
        // deleted the shorter revision. The final live spelling is shared by
        // both sides, so it is not an editor-only key; the operator-owned subset
        // must still delete the stale base-unbacked row.
        let base = doc_with_exchange_queue("Q.", "- do [#anchor]");
        let base_state = CrdtDoc::from_text(&base).encode_state();
        let current = "describe sample-app setup with Python 3.14 and other dependencies.";
        let stale = "describe sample-app setup with Python 3.14.";
        let ours =
            doc_with_exchange_queue("Q.", &format!("- do [#anchor]\n- {current}\n- {stale}"));
        let theirs = doc_with_exchange_queue("Q.", &format!("- do [#anchor]\n- {current}"));

        let merged = merge_by_component(Some(&base_state), &ours, &theirs).unwrap();
        let queue_body = body_of(&merged, "queue");
        assert_eq!(queue_body.matches(current).count(), 1, "{queue_body}");
        assert!(
            !queue_body.lines().any(|line| line == format!("- {stale}")),
            "{queue_body}"
        );
    }

    #[test]
    fn reconcile_queue_keeps_free_text_additions_in_distinct_anchor_gaps() {
        // Ambiguity is local to one anchored gap. Independent additions on
        // opposite sides of a durable item remain separate work.
        let body_base = "\n- do [#left]\n- do [#right]\n";
        let body_ours = "\n- do [#left]\n- agent note\n- do [#right]\n";
        let body_theirs = "\n- do [#left]\n- do [#right]\n- operator note\n";
        let merged =
            reconcile_component_body("queue", Some(body_base), body_ours, body_theirs, false)
                .expect("queue should reconcile");
        assert!(merged.contains("agent note"), "{merged}");
        assert!(merged.contains("operator note"), "{merged}");
    }

    #[test]
    fn reconcile_queue_honors_clean_item_deletion() {
        // theirs removes item B (clean delete: ours left B == base). The delete is
        // honored while item A and the agent's exchange edit survive.
        let base = doc_with_exchange_queue("Q.", "- do [#a1]\n- do [#b2]");
        let base_state = CrdtDoc::from_text(&base).encode_state();
        let ours = doc_with_exchange_queue("Q.\n\n### Re: q\n\nBody.", "- do [#a1]\n- do [#b2]");
        let theirs = doc_with_exchange_queue("Q.", "- do [#a1]");

        let merged = merge_by_component(Some(&base_state), &ours, &theirs).unwrap();
        assert!(merged.contains("Body."), "exchange edit lost:\n{merged}");
        let queue_body = merged
            .split("<!-- agent:queue -->")
            .nth(1)
            .and_then(|s| s.split("<!-- /agent:queue -->").next())
            .unwrap_or("");
        assert!(queue_body.contains("[#a1]"), "item A lost:\n{queue_body}");
        assert!(
            !queue_body.contains("[#b2]"),
            "clean deletion of item B not honored:\n{queue_body}"
        );
    }

    #[test]
    fn reconcile_exchange_never_drops_committed_block_on_stale_side() {
        // A stale `theirs` that lost a committed `### Re:` block must not delete it
        // — committed exchange history is append-only (the per-block
        // #ipc-crdt-response-drift guard).
        let r1 = "### Re: first — opus\n\nFirst answer.\n\n";
        let r2 = "### Re: second — opus\n\nSecond answer.\n\n";
        let base = doc_with_exchange_queue(&format!("{r1}{r2}"), "- do [#a1]");
        let base_state = CrdtDoc::from_text(&base).encode_state();
        // ours keeps both committed blocks; theirs is stale and dropped block 2.
        let ours = doc_with_exchange_queue(&format!("{r1}{r2}"), "- do [#a1]\n- do [#new]");
        let theirs = doc_with_exchange_queue(r1, "- do [#a1]");

        let merged = merge_by_component(Some(&base_state), &ours, &theirs).unwrap();
        assert!(
            merged.contains("### Re: second"),
            "stale side deleted a committed block:\n{merged}"
        );
        assert!(
            merged.contains("[#new]"),
            "concurrent queue add lost:\n{merged}"
        );
    }

    #[test]
    fn reconcile_falls_back_on_duplicate_item_keys() {
        // Two identical free-text queue items make keys ambiguous → fall back to
        // the flat whole-component merge (no panic, deterministic, content kept).
        let base = doc_with_exchange_queue("Q.", "- repeated item\n- repeated item");
        let base_state = CrdtDoc::from_text(&base).encode_state();
        let ours = doc_with_exchange_queue("Q.", "- repeated item\n- repeated item\n- new one");
        let theirs = doc_with_exchange_queue("Q.", "- repeated item\n- repeated item");

        let merged = merge_by_component(Some(&base_state), &ours, &theirs).unwrap();
        assert!(
            merged.contains("new one"),
            "duplicate-key fallback dropped the new item:\n{merged}"
        );
    }

    #[test]
    fn first_hash_id_extracts_durable_id() {
        assert_eq!(
            first_hash_id("- :pushpin: do [#qnodemerge3]"),
            Some("qnodemerge3".to_string())
        );
        assert_eq!(
            first_hash_id("- [ ] [#6b5hwire] some text"),
            Some("6b5hwire".to_string())
        );
        assert_eq!(first_hash_id("- free text no id"), None);
    }

    /// An operator-typed `  - #review` under a struck pull request stays in the
    /// queue when another request already holds `~~#review~~`. Those rows share
    /// a text key; the merge must not drop the new child while resolving that.
    #[test]
    fn reconcile_keeps_operator_review_under_a_struck_pull_request() {
        let base_queue = concat!(
            "- ### ~~https://github.com/haiven-dev/haiven-api/pull/845 [#q-62ea184e8c7d]~~\n",
            "  - %% feat(auth): let the mobile app finish SSO sign-in %%\n",
            "- ### ~~https://github.com/haiven-dev/haiven-contracts/pull/197~~\n",
            "  - ~~#review~~\n",
        );
        let theirs_queue = concat!(
            "- ### ~~https://github.com/haiven-dev/haiven-api/pull/845 [#q-62ea184e8c7d]~~\n",
            "  - %% feat(auth): let the mobile app finish SSO sign-in %%\n",
            "  - #review\n",
            "- ### ~~https://github.com/haiven-dev/haiven-contracts/pull/197~~\n",
            "  - ~~#review~~\n",
        );
        let base = doc_with_exchange_queue("Q.", base_queue);
        let base_state = CrdtDoc::from_text(&base).encode_state();
        let theirs = doc_with_exchange_queue("Q.", theirs_queue);
        let merged = merge_by_component(Some(&base_state), &base, &theirs).unwrap();
        let queue = body_of(&merged, "queue");
        assert!(
            queue.contains("  - #review\n"),
            "operator #review under the struck pull request was dropped:\n{queue}"
        );
        assert!(
            queue.contains("https://github.com/haiven-dev/haiven-api/pull/845"),
            "{queue}"
        );
        assert!(
            queue.contains("  - ~~#review~~\n"),
            "the other request's struck review was lost:\n{queue}"
        );
    }

    /// sdk-dev haiven-api PR 942: an Obsidian auto-pair `%% %%` and a second
    /// copy of the same short free-text row (`#addres`, painted with
    /// `[#subagent:action-225fb125d283#1]`) must not survive the operator
    /// deleting the empty comment (`#blankobsidiancomment`, `#agentexcesstwin`).
    #[test]
    fn operator_deleted_empty_obsidian_comment_does_not_resurrect_or_twin_addres() {
        assert_eq!(
            list_item_key("  - #addres\n"),
            list_item_key("  - 🚧 [#subagent:action-225fb125d283#1] #addres\n"),
            "a claim paint on #addres must share the bare row's free-text key"
        );
        let doc = |rows: &str| {
            format!(
                "# SDK\n\n## Haiven API <!-- agent:run id=\"haiven-api-prs\" keep -->\n{rows}<!-- /agent:run -->\n"
            )
        };
        fn run_body(merged: &str) -> &str {
            merged
                .split("<!-- agent:run")
                .nth(1)
                .and_then(|rest| rest.split("<!-- /agent:run -->").next())
                .unwrap_or(merged)
        }
        let addres_rows = |body: &str| body.lines().filter(|line| line.contains("#addres")).count();
        let api = "- ### https://github.com/haiven-dev/haiven-api/pull/942\n";
        let title = "  - %% feat(auth): keep this title %%\n";
        let author = "  - %% author: tmstorm %%\n";
        let review = "  - #review\n";
        let empty = "  - %% %%\n";
        let bare = "  - #addres\n";
        let claimed = "  - 🚧 [#subagent:action-225fb125d283#1] #addres\n";
        let other = concat!(
            "- ### https://github.com/haiven-dev/haiven-contracts/pull/197\n",
            "  - #review\n",
        );
        let assert_kept = |queue: &str| {
            assert_eq!(queue.matches("%% %%").count(), 0, "{queue}");
            assert_eq!(addres_rows(queue), 1, "{queue}");
            assert!(queue.contains(title.trim()), "{queue}");
            assert!(queue.contains(author.trim()), "{queue}");
            assert_eq!(queue.matches("#review").count(), 2, "{queue}");
            assert!(
                queue.contains("haiven-contracts/pull/197"),
                "a #review under another pull request was collapsed:\n{queue}"
            );
        };

        // The empty comment and the bare row are already in the base. The
        // agent writes a second copy of each; the operator deletes every
        // `%% %%` and keeps one `#addres`.
        let base = doc(&format!("{api}{title}{author}{review}{empty}{bare}{other}"));
        let base_state = CrdtDoc::from_text(&base).encode_state();
        let ours = doc(&format!(
            "{api}{title}{author}{review}{empty}{empty}{claimed}{claimed}{other}"
        ));
        let theirs = doc(&format!("{api}{title}{author}{review}{bare}{other}"));
        let merged = merge_by_component(Some(&base_state), &ours, &theirs).unwrap();
        assert_kept(run_body(&merged));

        // Neither the comment nor the row had settled. The agent introduces
        // the placeholder and two claimed copies while the operator has one
        // bare row and deleted a different settled line, so this is not an
        // insertions-only tree merge.
        let base = doc(&format!(
            "{api}{title}{author}{review}- scratch note\n{other}"
        ));
        let base_state = CrdtDoc::from_text(&base).encode_state();
        let ours = doc(&format!(
            "{api}{title}{author}{review}{empty}{claimed}{claimed}- scratch note\n{other}"
        ));
        let theirs = doc(&format!("{api}{title}{author}{review}{bare}{other}"));
        let merged = merge_by_component(Some(&base_state), &ours, &theirs).unwrap();
        let queue = run_body(&merged);
        assert_kept(queue);
        assert!(
            !queue.contains("scratch note"),
            "operator deletion of an unrelated row was lost:\n{queue}"
        );
    }

    /// `#commentleaf`: an operator-authored `  - %% %%` under a pull request
    /// stays through merge, including when the agent side omitted it. The
    /// parent is not turned into a childless claimable row. `#blanksubitem`:
    /// a blank subitem (`  - `, `  -`) is the same leaf. An agent-only copy is
    /// not written, and an operator deletion is not undone.
    #[test]
    fn operator_empty_obsidian_comment_leaf_survives_merge() {
        let doc = |rows: &str| {
            format!(
                "# SDK\n\n## Haiven SDK <!-- agent:run id=\"sdk-prs\" keep -->\n{rows}<!-- /agent:run -->\n"
            )
        };
        fn run_body(merged: &str) -> &str {
            merged
                .split("<!-- agent:run")
                .nth(1)
                .and_then(|rest| rest.split("<!-- /agent:run -->").next())
                .unwrap_or(merged)
        }
        let url = "- https://github.com/haiven-dev/haiven-sdk/pull/424\n";
        let other = "- ship this\n";
        for leaf in ["  - %% %%\n", "  - \n", "  -\n"] {
            let held = format!("{url}{leaf}{other}");
            let base = doc(&held);
            let base_state = CrdtDoc::from_text(&base).encode_state();
            let merged = merge_by_component(Some(&base_state), &base, &base).unwrap();
            let queue = run_body(&merged);
            assert!(
                queue.contains(&held),
                "identical cuts dropped the comment leaf {leaf:?}:\n{queue}"
            );

            let omitted = doc(&format!("{url}{other}"));
            let merged = merge_by_component(Some(&base_state), &omitted, &base).unwrap();
            let queue = run_body(&merged);
            assert!(
                queue.contains(&held),
                "agent omission of an operator comment leaf {leaf:?} must not squash the parent:\n{queue}"
            );

            // The operator deleted the leaf; the agent side still has it.
            let merged = merge_by_component(Some(&base_state), &base, &omitted).unwrap();
            let queue = run_body(&merged);
            assert!(
                queue.contains(&format!("{url}{other}")),
                "an operator-deleted comment leaf {leaf:?} came back:\n{queue}"
            );

            // Only the agent side has the leaf; the operator never did.
            let plain = doc(&format!("{url}{other}"));
            let plain_state = CrdtDoc::from_text(&plain).encode_state();
            let merged = merge_by_component(Some(&plain_state), &base, &plain).unwrap();
            let queue = run_body(&merged);
            assert!(
                queue.contains(&format!("{url}{other}")),
                "an agent-only comment leaf {leaf:?} was written:\n{queue}"
            );

            // The operator added the leaf; the agent side has not seen it.
            let merged = merge_by_component(Some(&plain_state), &plain, &base).unwrap();
            let queue = run_body(&merged);
            assert!(
                queue.contains(&held),
                "an operator-added comment leaf {leaf:?} was dropped:\n{queue}"
            );
        }
    }

    #[test]
    fn list_item_key_stable_across_strike_and_glyphs() {
        // A struck or pin-glyphed item keys the same as its plain form, so a
        // strike reconciles as a content edit, not a delete+insert.
        assert_eq!(list_item_key("- do [#a1]"), list_item_key("- ~~do [#a1]~~"));
        assert_eq!(
            list_item_key("- :pushpin: hello world"),
            list_item_key("- ~~hello world~~")
        );
        // The NEW emoji markers (📌/📍/🚧/⏭️) must normalize too, or an agent's
        // marker-decorated free-text copy keys differently than the operator's
        // bare line and the base-delete guard resurrects a plainly-deleted line
        // (#qdedup-directive-twin free-text variant).
        let bare = list_item_key("- hello world");
        for decorated in [
            "- 🚧 hello world",
            "- 📌 hello world",
            "- 📍 hello world",
            "- ⏭\u{fe0f} hello world",
            "- **pin** hello world",
        ] {
            assert_eq!(
                list_item_key(decorated),
                bare,
                "new-marker free text must key identically to the bare line: {decorated:?}"
            );
        }
    }

    /// `#losefollowrows`: a follow-up row's leading `[#origin]` is a reference.
    /// The row keys by its own id through every lifecycle projection and
    /// strike, so it never shares a cell with its origin or a sibling.
    #[test]
    fn followup_rows_key_by_their_own_id_not_their_origin() {
        let origin = list_item_key("  - ☑️ [#subagent:sample#2] Compare them. [#q-0a]\n");
        assert_eq!(origin, "id:q-0a");
        for row in [
            "  - [#q-0a] follow-up: agent: check it [#q-1b]\n",
            "  - 🚧 [#subagent:next#1] [#q-0a] follow-up: agent: check it [#q-1b]\n",
            "- ### 📥 [#q-0a] follow-up: agent: check it [#q-1b]\n",
            "- 🙋 [#q-0a] follow-up: operator: check it [operator-verify] [#q-1b]\n",
            "- ~~[#q-0a] follow-up: agent: check it [#q-1b]~~\n",
            "- ~~🗑️ [#q-0a] follow-up: agent: check it [#q-1b]~~\n",
            "- [#q-0a] follow-up: agent: check it [#q-1b] ⟦published⟧\n",
        ] {
            assert_eq!(list_item_key(row), "id:q-1b", "{row:?}");
        }
        // Before admission the row keys by its text, stable across markers,
        // and its admitted copy aliases back to it.
        let bare = list_item_key("- [#q-0a] follow-up: agent: check it\n");
        assert_eq!(bare, "followup:[#q-0a] follow-up: agent: check it");
        assert_eq!(
            list_item_key("- 🚧 [#subagent:next#1] [#q-0a] follow-up: agent: check it\n"),
            bare
        );
        assert_eq!(
            generated_id_promotion_alias("- [#q-0a] follow-up: agent: check it [#q-1b]\n"),
            Some(bare)
        );
        // A tracked checkbox item owns its leading id.
        assert_eq!(
            list_item_key("- [ ] [#alpha] follow-up: check it\n"),
            "id:alpha"
        );
    }

    /// `#fpeseverityparse`: an inbound attributed head that names a tracked-work
    /// id keys by its attribution tag, never by that id, so it cannot share a
    /// cell with the operator's own line for the same id.
    #[test]
    fn inbound_head_keys_by_attribution_not_by_named_id() {
        let head = "- [from:actionable-review key=stggrafanaowner] do [#stggrafanaowner]\n";
        assert_eq!(
            list_item_key(head),
            "from:actionable-review:key=stggrafanaowner"
        );
        assert_ne!(
            list_item_key(head),
            list_item_key("- do [#stggrafanaowner]\n")
        );
        // Strike and progress markers keep the same identity.
        assert_eq!(
            list_item_key(head),
            list_item_key(
                "- ~~🚧 [from:actionable-review key=stggrafanaowner] do [#stggrafanaowner]~~\n"
            )
        );
        // Unkeyed inbound heads dedupe by text, so they key by text.
        assert_eq!(
            list_item_key("- [from:ci] fix [#build42]\n"),
            "txt:[from:ci] fix [#build42]"
        );
        // A non-inbound line is unchanged.
        assert_eq!(list_item_key("- do [#a1] [from:x]"), "id:a1");
    }

    /// `#fpeseverityparse`: the operator types `do [#stggrafanaowner]` while
    /// `queue add` delivers `[from:actionable-review key=stggrafanaowner] do
    /// [#stggrafanaowner]`. Both lines must survive the keyed merge exactly
    /// once and unspliced.
    #[test]
    fn inbound_head_and_operator_line_for_same_id_both_survive_merge() {
        let base = "<!-- agent:queue -->\n- 🚧 do [#fpe]\n<!-- /agent:queue -->\n";
        let head = "- [from:actionable-review key=stg] do [#stg]\n";
        let ours = base.replace(
            "<!-- /agent:queue -->",
            &format!("{head}<!-- /agent:queue -->"),
        );
        let theirs = base.replace(
            "<!-- /agent:queue -->",
            "- do [#stg]\n- do [#sbx]\n<!-- /agent:queue -->",
        );
        let base_state = CrdtDoc::from_text(base).encode_state();
        for (a, b) in [(&ours, &theirs), (&theirs, &ours)] {
            let merged = merge_by_component(Some(&base_state), a, b).unwrap();
            assert_eq!(merged.matches(head).count(), 1, "merged:\n{merged}");
            assert_eq!(
                merged.matches("- do [#stg]\n").count(),
                1,
                "merged:\n{merged}"
            );
            assert_eq!(
                merged.matches("- do [#sbx]\n").count(),
                1,
                "merged:\n{merged}"
            );
            assert_eq!(merged.matches("[from:").count(), 1, "merged:\n{merged}");
        }
    }

    #[test]
    fn order_union_weaves_theirs_only_inserts() {
        let ours = ["a", "b", "c"];
        let theirs = ["a", "x", "b", "c", "y"];
        assert_eq!(
            order_union(&ours, &theirs),
            vec![
                "a".to_string(),
                "x".into(),
                "b".into(),
                "c".into(),
                "y".into()
            ]
        );
    }

    #[test]
    fn generated_response_rows_key_by_the_row_they_hang_under() {
        // `#responsewrapperlossrootcause`: one response closes three rows, so its
        // generated rows repeat. A Guidance row naming the open parent must not
        // take that parent's identity.
        let body = concat!(
            "- ### ~~do [#alpha]~~\n",
            "  - **Response [#r-0123456789ab]**\n",
            "    - **Timestamp:** 2026-11-05T19:10:10.000Z\n",
            "    - **Summary:** First.\n",
            "    - **State:** Complete.\n",
            "    - **Guidance:** Safe to delete this completed row.\n",
            "- ### re [#parent] response\n",
            "  - ~~first reply [#q-aaaaaaaaaaaa]~~\n",
            "    - **Response [#r-0123456789ab]**\n",
            "      - **Timestamp:** 2026-11-05T19:10:10.000Z\n",
            "      - **Summary:** Second.\n",
            "      - **State:** Complete.\n",
            "      - **Guidance:** Keep the tree under [#parent]: [#parent] is still open.\n",
            "  - ~~second reply [#q-bbbbbbbbbbbb]~~\n",
            "    - **Closed by:** [#r-0123456789ab]\n",
        );
        let children = split_list_children(body).unwrap();
        assert!(
            keys_unique(&children),
            "{:?}",
            children.iter().map(|c| &c.key).collect::<Vec<_>>()
        );
        assert_eq!(
            children.iter().filter(|c| c.key == "id:parent").count(),
            1,
            "only the row that owns the id carries it"
        );
        let joined: String = children.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(joined, body, "rekeying must stay lossless");
        let row = |needle: &str| {
            children
                .iter()
                .find(|c| c.text.contains(needle))
                .unwrap()
                .key
                .clone()
        };
        let rerendered = body.replace(
            "      - **State:** Complete.\n",
            "      - **State:** Follow-up work remains.\n",
        );
        let rerendered = split_list_children(&rerendered).unwrap();
        assert!(
            rerendered
                .iter()
                .any(|c| c.key == row("Second.").replace("Summary:", "State:")
                    && c.text.contains("Follow-up work remains")),
            "a re-rendered value keeps the row's identity"
        );
    }

    #[test]
    fn operator_text_beneath_a_generated_choice_keeps_its_own_key() {
        let body = concat!(
            "- ### ~~do [#alpha]~~\n",
            "  - **Response [#r-0123456789ab]**\n",
            "    - **Summary:** Pick one.\n",
            "    - **Choices:**\n",
            "      - **Widen**: keep the strategy\n",
            "        - use the wider one [#q-aaaaaaaaaaaa]\n",
        );
        let children = split_list_children(body).unwrap();
        assert_eq!(
            children.last().unwrap().key,
            "id:q-aaaaaaaaaaaa",
            "an operator reply is queue work, not a generated row"
        );
    }

    /// `#waitingonyoukeys`: the queue of tasks/agent-doc/agent-doc-bugs.md at
    /// 2026-11-21 08:06Z/08:16Z, reduced. `agent` is the agent cut (strikes
    /// `do [#ghrecvpolicy]` and `do [#blockerreportterminal]`, re-renders the
    /// first Waiting-on-you item's counts and timestamp); `operator` is the
    /// live cut (answers under that item, adds a row).
    fn waitingonyou_queue(agent: bool, operator: bool) -> String {
        let source = "Decide whether backlog #ghrecvpolicy stays open in the backlog or moves to the icebox. (source: agent:backlog [#ghrecvpolicy])";
        let mut doc = String::from("<!-- agent:queue id=\"main\" -->\n");
        doc.push_str(if agent {
            "- ### ~~do [#ghrecvpolicy]: #advance whatever is actionable.~~\n"
        } else {
            "- ### ⛔ do [#ghrecvpolicy]: #advance whatever is actionable.\n"
        });
        doc.push_str(concat!(
            "- ### ~~Prune the worktrees.~~\n",
            "  - **Response [#r-580c94a38f53]**\n",
            "    - **Timestamp:** 2026-11-21T06:35:24.000Z\n",
            "    - **Summary:** I pruned the worktrees.\n",
            "    - **What changed:** <!-- agent-doc:response-detail -->\n",
            "      - No branch, no commits, no source edits. <!-- agent-doc:response-detail -->\n",
            "    - **Action items:** <!-- agent-doc:response-detail -->\n",
            "      - operator: decide whether to salvage the dirty worktrees. <!-- agent-doc:response-detail -->\n",
            "    - **Next actions:** <!-- agent-doc:response-detail -->\n",
            "      - No follow-up queue heads. <!-- agent-doc:response-detail -->\n",
            "    - **State:** Follow-up work remains.\n",
            "- ### 🙋 follow up on an action item from queue item “Prune the worktrees.”: operator: decide whether to salvage the dirty worktrees\n",
            "  - Should we integrate it?\n",
            "    - **Response [#r-6103e5c0afe4]**\n",
            "      - **Timestamp:** 2026-11-21T08:05:59.000Z\n",
            "      - **Summary:** Recommendation: integrate with changes.\n",
            "      - **What changed:** <!-- agent-doc:response-detail -->\n",
            "        - Nothing; read-only. <!-- agent-doc:response-detail -->\n",
            "      - **Action items:** <!-- agent-doc:response-detail -->\n",
            "        - operator: approve integrating per the recommendation. <!-- agent-doc:response-detail -->\n",
            "        - operator: rotate the Cargo, npm and PyPI tokens. <!-- agent-doc:response-detail -->\n",
            "      - **Next actions:** <!-- agent-doc:response-detail -->\n",
            "        - No follow-up queue heads. <!-- agent-doc:response-detail -->\n",
            "      - **State:** Follow-up work remains.\n",
            "- 🚧 [#subagent:dupprompt#1] agent-doc duplicated my prompt above this prompt.\n",
            "- ### Waiting on you — answer by adding a child line under an item <!-- agent-doc:waiting-on-you -->\n",
        ));
        let (counts, stamp) = if agent {
            ("⟦📥 you: 0 · agent: 1 · done: 0⟧", "2026-11-21T03:16-05:00")
        } else {
            ("⟦you: 1 · agent: 0 · done: 0⟧", "2026-11-21T02:31-05:00")
        };
        doc.push_str(&format!(
            "  - {counts} [#ghrecvpolicypark] {source} <!-- agent-doc:waiting-item -->\n"
        ));
        doc.push_str(
            "    - **Next:** you — reply under this item with the decision or result it asks for ▫️\n",
        );
        if operator {
            doc.push_str("    - keep it in the backlog until GH #40 lands\n");
        }
        doc.push_str(&format!("    - **Response:** {source} ▫️\n"));
        doc.push_str(&format!("      - **Timestamp:** {stamp} ▫️\n"));
        doc.push_str(concat!(
            "      - **Question:** What decision or completion result should be recorded? ▫️\n",
            "      - **Next actions:** ▫️\n",
        ));
        doc.push_str(&format!("        - **Action:** {source} ▫️\n"));
        doc.push_str(concat!(
            "  - ⟦you: 1 · agent: 0 · done: 0⟧ [#jbsignedfrontend] Confirm the signed frontend release, then verify activation. <!-- agent-doc:waiting-item -->\n",
            "    - **Next:** you — reply under this item with the decision or result it asks for ▫️\n",
            "    - **Response:** Confirm the signed frontend release, then verify activation. ▫️\n",
            "      - **Timestamp:** 2026-11-21T02:31-05:00 ▫️\n",
            "      - **Question:** What decision or completion result should be recorded? ▫️\n",
            "      - **Next actions:** ▫️\n",
            "        - **Action:** Confirm the signed frontend release. ▫️\n",
            "        - **Action:** Verify activation receipts in a live session. ▫️\n",
        ));
        doc.push_str(if agent {
            "- ~~do [#blockerreportterminal]~~\n"
        } else {
            "- 🚧 [#subagent:blockerreportterminal#1] do [#blockerreportterminal]\n"
        });
        if operator {
            doc.push_str("- check the lazily-js CI run for 35983d8\n");
        }
        doc.push_str("<!-- /agent:queue -->\n");
        doc
    }

    /// `#waitingonyoukeys`: every cut of the real-shaped queue has unique merge
    /// keys, so the keyed reconcile is taken, never the line-diff fallback, and
    /// an agent strike + re-render composes with the operator's concurrent
    /// answer and new row with every row exactly once.
    #[test]
    fn waitingonyoukeys_real_queue_takes_the_keyed_merge_under_concurrent_edits() {
        let base = waitingonyou_queue(false, false);
        let agent = waitingonyou_queue(true, false);
        let operator = waitingonyou_queue(false, true);
        for cut in [&base, &agent, &operator, &waitingonyou_queue(true, true)] {
            let (_, body, _) = component_framing(cut).unwrap();
            let children = split_list_children(body).unwrap();
            let mut seen = std::collections::HashSet::new();
            let duplicates = children
                .iter()
                .filter(|child| !seen.insert(child.key.as_str()))
                .map(|child| child.key.as_str())
                .collect::<Vec<_>>();
            assert!(
                duplicates.is_empty(),
                "duplicate merge keys: {duplicates:?}"
            );
        }

        let keyed = reconcile_component("queue", Some(&base), &agent, &operator)
            .expect("the keyed queue reconcile must not decline (no line-diff fallback)");
        assert_eq!(
            merge_one_component("queue", Some(&base), &agent, &operator).unwrap(),
            keyed,
            "merge_one_component must take the keyed path"
        );
        assert_eq!(
            keyed,
            waitingonyou_queue(true, true),
            "every agent and operator edit lands exactly once, in place"
        );
    }

    /// `#waitingonyoukeys`: generated rows key under the row they hang under,
    /// so they never share an operator row's `[#id]`, and their keys survive a
    /// re-count, a re-rendered value, and a strike.
    #[test]
    fn waitingonyoukeys_generated_rows_are_scoped_and_stable() {
        let key_of = |doc: &str, needle: &str| {
            let (_, body, _) = component_framing(doc).unwrap();
            let matches = split_list_children(body)
                .unwrap()
                .into_iter()
                .filter(|child| child.text.contains(needle))
                .map(|child| child.key)
                .collect::<Vec<_>>();
            assert_eq!(matches.len(), 1, "{needle}: {matches:?}");
            matches.into_iter().next().unwrap()
        };
        let base = waitingonyou_queue(false, false);
        let agent = waitingonyou_queue(true, false);
        assert_eq!(
            key_of(&base, "do [#ghrecvpolicy]"),
            "id:ghrecvpolicy",
            "only the operator head owns the id"
        );
        let head = key_of(&base, "[#ghrecvpolicypark]");
        assert!(head.starts_with("gen:") && head.ends_with(":wait:id:ghrecvpolicypark"));
        assert_eq!(head, key_of(&agent, "[#ghrecvpolicypark]"), "re-count");
        let action = key_of(&base, "**Action:** Decide");
        assert!(
            action.starts_with("gen:") && action.contains(&head) && action.ends_with(":Action:"),
            "{action}"
        );
        let stamp = key_of(&agent, "**Timestamp:** 2026-11-21T03:16");
        assert_eq!(stamp, format!("gen:gen:{head}:Response::Timestamp:"));
        let (_, base_body, _) = component_framing(&base).unwrap();
        assert!(
            split_list_children(base_body)
                .unwrap()
                .iter()
                .any(|child| child.key == stamp && child.text.contains("T02:31")),
            "a re-rendered value keeps the row's identity"
        );
        let next =
            "**Next:** you — reply under this item with the decision or result it asks for ▫️";
        let struck = base.replacen(next, &format!("~~{next}~~"), 1);
        assert_ne!(struck, base);
        assert_eq!(
            key_of(&struck, "~~**Next:**"),
            format!("gen:{head}:Next:"),
            "a struck generated row keeps its label key"
        );
    }

    /// `#waitingonyoukeys`: the other binary-rendered trees. Two Status trees,
    /// two review prompt blockers with identical fields (one Prompt names the
    /// other blocker's id), and repeated response-detail rows all key apart.
    #[test]
    fn waitingonyoukeys_status_rows_and_prompt_blockers_never_collide() {
        let queue = concat!(
            "- ### do [#alpha]\n",
            "  - status?\n",
            "    - **Status:** snapshot — 0 you · 1 agent · 0 deletable · 0 need review ▫️\n",
            "      - **Next: agent:** “do [#alpha]” — pick up this queued item ▫️\n",
            "      - **Next: agent:** “do [#beta]” — pick up this queued item ▫️\n",
            "- ### do [#beta]\n",
            "  - status?\n",
            "    - **Status:** snapshot — 0 you · 1 agent · 0 deletable · 0 need review ▫️\n",
            "      - **Next: agent:** “do [#alpha]” — pick up this queued item ▫️\n",
        );
        let review = concat!(
            "<!-- agent-doc:prompt-blocker -->\n",
            "- [/] [#prompt-blocker-dfc6201b3410] Activation awaits a signed release.\n",
            "  - **Complete by:** Verify the signed package.\n",
            "  - **Prompt:** [#prompt-blocker-b0ddfbae2f94]: Use chromium-bridge.\n",
            "  - **Evidence:** No signed assets.\n",
            "<!-- /agent-doc:prompt-blocker -->\n",
            "<!-- agent-doc:prompt-blocker -->\n",
            "- [/] [#prompt-blocker-b0ddfbae2f94] Activation awaits a signed release.\n",
            "  - **Complete by:** Verify the signed package.\n",
            "  - **Prompt:** do [#jbfrontendswap]: approved\n",
            "  - **Evidence:** No signed assets.\n",
            "<!-- /agent-doc:prompt-blocker -->\n",
        );
        for body in [queue, review] {
            let children = split_list_children(body).unwrap();
            assert!(
                keys_unique(&children),
                "{:?}",
                children.iter().map(|c| &c.key).collect::<Vec<_>>()
            );
            let joined: String = children.iter().map(|c| c.text.as_str()).collect();
            assert_eq!(joined, body, "rekeying must stay lossless");
        }
        let review_children = split_list_children(review).unwrap();
        assert_eq!(
            review_children
                .iter()
                .filter(|c| c.key == "id:prompt-blocker-b0ddfbae2f94")
                .count(),
            1,
            "only the blocker head owns its id"
        );
    }

    #[test]
    fn split_list_children_is_lossless() {
        // The segmentation must be exact: concatenating child texts reproduces the
        // body byte-for-byte (no content gained or lost).
        let body = "\n- do [#a1]\n  continuation line\n- :pushpin: do [#b2]\n\n";
        let children = split_list_children(body).unwrap();
        let joined: String = children.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(joined, body, "list segmentation is not lossless");
    }

    #[test]
    fn duplicate_re_heading_keeps_both_bodies() {
        // `#dupreheadingcollide`, step (a): confirm the reproduction rather than
        // assume it. Two consecutive responses reused the heading
        // `### Re: #resumeuuidstallsdrain — opus-5` on
        // `tasks/agent-doc/agent-doc-bugs2.md` on 2026-08-09, and cell-merge
        // logged `identity=exchange:0:<heading>:duplicate:1 policy_chose_ours=true`.
        //
        // The claim under test is the one the incident actually supports: the
        // keying is LOSSLESS. Both bodies must survive a real merge, because
        // that is what makes this a snapshot/closeout problem rather than a data
        // problem — and it is why `#qdedup-directive-twin`'s intentional
        // duplicate multiplicity must not be "fixed" here.
        let heading = "### Re: #resumeuuidstallsdrain — opus-5";
        let base =
            format!("<!-- agent:exchange -->\n{heading}\n\nfirst body\n<!-- /agent:exchange -->\n");
        // Ours: the agent appended a SECOND response reusing the same heading.
        let ours = format!(
            "<!-- agent:exchange -->\n{heading}\n\nfirst body\n\n{heading}\n\nsecond body\n<!-- /agent:exchange -->\n"
        );
        // Theirs: the editor replica still holds only the first.
        let theirs = base.clone();

        let base_state = CrdtDoc::from_text(&base).encode_state();
        let merged = merge_by_component(Some(&base_state), &ours, &theirs).unwrap();

        let exchange = merged
            .split("<!-- agent:exchange -->")
            .nth(1)
            .and_then(|s| s.split("<!-- /agent:exchange -->").next())
            .unwrap();
        assert!(
            exchange.contains("first body"),
            "the committed response must survive:\n{exchange}"
        );
        assert!(
            exchange.contains("second body"),
            "the duplicate-heading response must NOT be dropped by the :duplicate: keying:\n{exchange}"
        );
        assert_eq!(
            exchange.matches(heading).count(),
            2,
            "both headings must survive; the keying is lossless by design:\n{exchange}"
        );
    }

    /// `#responseblockmovedtail` (agent-doc-bugs.md, 2026-11-05 19:31 EST): the
    /// queue backlink added `[#r-…]` to a response heading while the live cut held
    /// the plain heading and a concurrent queue row. The rebase kept both copies
    /// of the response. It is one response, and the annotation lands on it.
    #[test]
    fn response_id_annotation_rebases_onto_the_plain_heading_as_one_response() {
        let doc = |heading: &str, queue: &str| {
            format!(
                "<!-- agent:exchange patch=append -->\n### Re: earlier\n\nFirst.\n\n{heading}\n\nBody.\n\n> **Queue prompt:** do it\n<!-- agent:boundary:b1 -->\n<!-- /agent:exchange -->\n\n<!-- agent:queue -->\n{queue}<!-- /agent:queue -->\n"
            )
        };
        let plain = "### Re: one decision \u{2014} opus-5-5";
        let annotated = format!("{plain} [#r-f8f3df8f44f1]");
        let base = doc(plain, "- do [#one]\n");
        let ours = doc(&annotated, "- do [#one]\n");
        let theirs = doc(plain, "- do [#one]\n- do [#two]\n");
        let base_state = CrdtDoc::from_text(&base).encode_state();

        let merged = merge_by_component(Some(&base_state), &ours, &theirs).unwrap();

        assert_eq!(
            merged.matches("### Re: one decision").count(),
            1,
            "{merged}"
        );
        assert_eq!(merged.matches("[#r-f8f3df8f44f1]").count(), 1, "{merged}");
        assert_eq!(merged.matches("Body.").count(), 1, "{merged}");
        assert!(merged.contains("- do [#two]"), "{merged}");
    }

    /// `#responseidemit`: base has not yet recorded the response. The editor
    /// inserts the plain heading and the agent cut inserts the same response
    /// with `[#r-…]`. One heading remains, and it carries the id.
    #[test]
    fn response_id_annotation_survives_when_both_sides_insert_the_response() {
        let doc = |heading: &str, queue: &str| {
            format!(
                "<!-- agent:exchange patch=append -->\n### Re: earlier\n\nFirst.\n\n{heading}\n\nBody.\n\n> **Queue prompt:** do it\n<!-- agent:boundary:b1 -->\n<!-- /agent:exchange -->\n\n<!-- agent:queue -->\n{queue}<!-- /agent:queue -->\n"
            )
        };
        let plain = "### Re: one decision \u{2014} opus-5-5";
        let annotated = format!("{plain} [#r-4d8f118a0315]");
        let base = "<!-- agent:exchange patch=append -->\n### Re: earlier\n\nFirst.\n<!-- /agent:exchange -->\n\n<!-- agent:queue -->\n- do [#one]\n<!-- /agent:queue -->\n";
        let ours = doc(
            &annotated,
            "- ~~do [#one]~~\n  - **Response [#r-4d8f118a0315]**\n",
        );
        let theirs = doc(plain, "- ~~do [#one]~~\n");
        let base_state = CrdtDoc::from_text(base).encode_state();

        let merged = merge_by_component(Some(&base_state), &ours, &theirs).unwrap();

        assert_eq!(
            merged.matches("### Re: one decision").count(),
            1,
            "{merged}"
        );
        assert_eq!(merged.matches("[#r-4d8f118a0315]").count(), 2, "{merged}");
        assert_eq!(merged.matches("Body.").count(), 1, "{merged}");
        assert!(
            merged.contains("**Response [#r-4d8f118a0315]**"),
            "{merged}"
        );
    }

    #[test]
    fn split_exchange_children_is_lossless() {
        let body = "\n### Re: a — opus\n\nbody a\n\n### Re: b — opus\n\nbody b\n";
        let children = split_exchange_children(body).unwrap();
        let joined: String = children.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(joined, body, "exchange segmentation is not lossless");
    }

    /// #qheadresidue / #queuestatemachine2: a free-text queue head answered and
    /// STRUCK in the committed doc (`ours`) must NOT be resurrected un-struck by a
    /// stale persisted-CRDT side (`theirs`) that still carries the head live.
    ///
    /// This drives the real `merge_by_component` convergence path. The struck and
    /// un-struck lines share the same `list_item_key` (strike markers are
    /// normalized away), so the per-item reconciler leaf-merges them — and the
    /// stale live text resurrects.
    #[test]
    fn merge_by_component_struck_free_text_head_not_resurrected_by_stale_crdt() {
        // Base: the head is a live free-text queue item.
        let base = "<!-- agent:exchange -->\n<!-- /agent:exchange -->\n\n\
<!-- agent:queue -->\n- Still getting JB File Cache Conflict dialogs.\n<!-- /agent:queue -->\n";
        // Ours (committed doc, authoritative): the agent answered and STRUCK it.
        let ours = "<!-- agent:exchange -->\n### Re: topic\nAgent response body.\n<!-- /agent:exchange -->\n\n\
<!-- agent:queue -->\n- ~~Still getting JB File Cache Conflict dialogs.~~\n<!-- /agent:queue -->\n";
        // Theirs (persisted CRDT, stale): still carries the head un-struck.
        let theirs = "<!-- agent:exchange -->\n<!-- /agent:exchange -->\n\n\
<!-- agent:queue -->\n- Still getting JB File Cache Conflict dialogs.\n<!-- /agent:queue -->\n";

        let base_state = CrdtDoc::from_text(base).encode_state();
        let merged = merge_by_component(Some(&base_state), ours, theirs).unwrap();

        let queue_body = merged
            .split("<!-- agent:queue -->")
            .nth(1)
            .and_then(|s| s.split("<!-- /agent:queue -->").next())
            .unwrap();
        // The head must remain struck — never reappear as a fresh live head.
        assert!(
            queue_body.contains("~~Still getting JB File Cache Conflict dialogs.~~"),
            "struck head must survive struck:\n{queue_body}"
        );
        let live_occurrences = queue_body
            .lines()
            .filter(|l| {
                l.contains("Still getting JB File Cache Conflict dialogs.") && !l.contains("~~")
            })
            .count();
        assert_eq!(
            live_occurrences, 0,
            "stale CRDT resurrected the struck head as a live queue line:\n{queue_body}"
        );
    }

    /// GH #74: an operator edit of an agent-annotated free-text queue item must
    /// not fork it into two divergent copies. The item's text is its key, so the
    /// edit reads as delete-old + insert-new on the side carrying it (`ours`). The
    /// other side (`theirs`) changed only the item's decoration (the agent `🚧`
    /// marker dropped). A decoration-only change must never resurrect the child
    /// the edit replaced — that produced the captured `🚧 X + extra` / `X` pair.
    #[test]
    fn merge_by_component_edited_marked_free_text_item_not_forked_by_decoration_change() {
        let base = "<!-- agent:exchange -->\n<!-- /agent:exchange -->\n\n\
<!-- agent:queue priority -->\n- 🚧 The review seems very long. If you need to verify something, please verify it.\n<!-- /agent:queue -->\n";
        let ours = "<!-- agent:exchange -->\n<!-- /agent:exchange -->\n\n\
<!-- agent:queue priority -->\n- 🚧 The review seems very long. If you need to verify something, please verify it. Make edits to the review, not another retraction comment.\n<!-- /agent:queue -->\n";
        let theirs = "<!-- agent:exchange -->\n<!-- /agent:exchange -->\n\n\
<!-- agent:queue priority -->\n- The review seems very long. If you need to verify something, please verify it.\n<!-- /agent:queue -->\n";

        let base_state = CrdtDoc::from_text(base).encode_state();
        let merged = merge_by_component(Some(&base_state), ours, theirs).unwrap();
        let queue_body = merged
            .split("<!-- agent:queue priority -->")
            .nth(1)
            .and_then(|s| s.split("<!-- /agent:queue -->").next())
            .unwrap();
        let items: Vec<&str> = queue_body.lines().filter(|l| l.starts_with("- ")).collect();
        assert_eq!(
            items,
            vec![
                "- 🚧 The review seems very long. If you need to verify something, please verify it. Make edits to the review, not another retraction comment."
            ],
            "edited item was forked into divergent copies:\n{queue_body}"
        );
    }

    /// GH #74, fallback keyed path (`reconcile_component_body`, used when the
    /// per-cell merge falls back): same decoration-only-vs-delete rule.
    #[test]
    fn reconcile_component_body_decoration_only_change_does_not_veto_delete() {
        let base = "- 🚧 review it. verify it.\n";
        let ours = "- 🚧 review it. verify it. Edit the review.\n";
        let theirs = "- review it. verify it.\n";
        let merged = reconcile_component_body("queue", Some(base), ours, theirs, false).unwrap();
        assert_eq!(merged, "- 🚧 review it. verify it. Edit the review.\n");
    }

    /// GH #74 boundary: a REAL content edit on `theirs` of a child `ours` deleted
    /// is an operator correction and must still survive.
    #[test]
    fn merge_by_component_theirs_content_edit_survives_ours_delete() {
        let base = "<!-- agent:exchange -->\n<!-- /agent:exchange -->\n\n\
<!-- agent:queue -->\n- fix the parser\n  details line\n<!-- /agent:queue -->\n";
        let ours = "<!-- agent:exchange -->\n<!-- /agent:exchange -->\n\n\
<!-- agent:queue -->\n<!-- /agent:queue -->\n";
        let theirs = "<!-- agent:exchange -->\n<!-- /agent:exchange -->\n\n\
<!-- agent:queue -->\n- fix the parser\n  details line, and the lexer too\n<!-- /agent:queue -->\n";

        let base_state = CrdtDoc::from_text(base).encode_state();
        let merged = merge_by_component(Some(&base_state), ours, theirs).unwrap();
        assert!(
            merged.contains("and the lexer too"),
            "operator content correction was dropped:\n{merged}"
        );
    }

    /// #qheadresidue variant: the answered head was REAPED (removed) from the
    /// committed doc (`ours`), but the stale persisted CRDT (`theirs`) still
    /// carries it live. The merge must NOT re-add the reaped head.
    ///
    /// This is the canonical "answered head reappears every preflight" residue:
    /// the committed queue is empty, the persisted `.yrs` still has the line, and
    /// the per-item reconciler treats theirs-only as a clean insert.
    #[test]
    fn merge_by_component_reaped_free_text_head_not_readded_by_stale_crdt() {
        let base = "<!-- agent:exchange -->\n<!-- /agent:exchange -->\n\n\
<!-- agent:queue -->\n- Still getting JB File Cache Conflict dialogs.\n<!-- /agent:queue -->\n";
        // Ours (committed): the head is gone — reaped after answering.
        let ours = "<!-- agent:exchange -->\n### Re: topic\nAgent response body.\n<!-- /agent:exchange -->\n\n\
<!-- agent:queue -->\n<!-- /agent:queue -->\n";
        // Theirs (stale persisted CRDT): still carries the head live.
        let theirs = "<!-- agent:exchange -->\n<!-- /agent:exchange -->\n\n\
<!-- agent:queue -->\n- Still getting JB File Cache Conflict dialogs.\n<!-- /agent:queue -->\n";

        let base_state = CrdtDoc::from_text(base).encode_state();
        let merged = merge_by_component(Some(&base_state), ours, theirs).unwrap();

        let queue_body = merged
            .split("<!-- agent:queue -->")
            .nth(1)
            .and_then(|s| s.split("<!-- /agent:queue -->").next())
            .unwrap();
        assert!(
            !queue_body.contains("Still getting JB File Cache Conflict dialogs."),
            "stale CRDT re-added the reaped head:\n{queue_body}"
        );
    }

    /// #qheadresidue / #queuestatemachine2 — THE genuinely-red resurrection case.
    ///
    /// This is the exact live churn: a queue head that was already answered+struck
    /// (persisted into the `.yrs` BASE as `~~...~~`) is "un-struck" by the stale
    /// agent side (`ours`), which still carries the head LIVE because the seam
    /// strike was a direct file edit the CRDT base never saw advance. The
    /// committed disk side (`theirs`) is correctly struck. A plain Yrs leaf merge
    /// reads `ours` as having DELETED the `~~` markers (an edit vs base) while
    /// `theirs` matches base, so the un-strike "edit" wins and the head reappears
    /// LIVE every cycle.
    ///
    /// Before the per-item lifecycle wiring this asserts FAILED (merged dropped
    /// the strike → live head). The fix joins each side through the queue-item
    /// lifecycle SM: `Struck` outranks `Authored`/`Mirrored`, so a stale un-strike
    /// can never regress a struck head.
    #[test]
    fn merge_by_component_struck_id_head_not_resurrected_by_stale_unstrike() {
        // BASE: already struck (the answered state persisted into the .yrs).
        let base = "<!-- agent:exchange -->\n<!-- /agent:exchange -->\n\n\
<!-- agent:queue -->\n- ~~do [#abcd] fix the thing~~\n<!-- /agent:queue -->\n";
        // OURS (agent / content_ours side): still LIVE — un-strikes vs base.
        let ours = "<!-- agent:exchange -->\n### Re: topic\nAgent response body.\n<!-- /agent:exchange -->\n\n\
<!-- agent:queue -->\n- do [#abcd] fix the thing\n<!-- /agent:queue -->\n";
        // THEIRS (committed disk): correctly struck.
        let theirs = "<!-- agent:exchange -->\n<!-- /agent:exchange -->\n\n\
<!-- agent:queue -->\n- ~~do [#abcd] fix the thing~~\n<!-- /agent:queue -->\n";

        let base_state = CrdtDoc::from_text(base).encode_state();
        let merged = merge_by_component(Some(&base_state), ours, theirs).unwrap();

        let queue_body = merged
            .split("<!-- agent:queue -->")
            .nth(1)
            .and_then(|s| s.split("<!-- /agent:queue -->").next())
            .unwrap();
        assert!(
            queue_body.contains("~~do [#abcd] fix the thing~~"),
            "struck head must stay struck:\n{queue_body}"
        );
        let live = queue_body
            .lines()
            .filter(|l| l.contains("do [#abcd]") && !l.contains("~~"))
            .count();
        assert_eq!(
            live, 0,
            "stale un-strike resurrected the struck head LIVE:\n{queue_body}"
        );
    }

    /// Free-text variant of the resurrection: same residue shape, but the head is
    /// an operator free-text line (no `#id`), so the fix must also reconcile
    /// free-text identities (`#qdedupsync` was free-text-blind).
    /// `#unstrikelost`: with operator op evidence (the operator's own ops replay
    /// from base to a live copy) the un-strike is a re-arm and survives the
    /// response-writing side's unchanged struck copy. The evidence is scoped:
    /// the same merge outside the scope keeps the stale-unstrike guard.
    #[test]
    fn merge_by_component_operator_rearmed_unstrike_survives_struck_agent_side() {
        let base = "<!-- agent:exchange -->\n<!-- /agent:exchange -->\n\n<!-- agent:queue -->\n- do [#open]\n- ~~release + publish~~\n<!-- /agent:queue -->\n";
        let ours = "<!-- agent:exchange -->\n### Re: x\nbody\n<!-- /agent:exchange -->\n\n<!-- agent:queue -->\n- ~~do [#open]~~\n- ~~release + publish~~\n<!-- /agent:queue -->\n";
        let theirs = "<!-- agent:exchange -->\n<!-- /agent:exchange -->\n\n<!-- agent:queue -->\n- do [#open]\n- release + publish\n<!-- /agent:queue -->\n";
        let base_state = CrdtDoc::from_text(base).encode_state();
        let keys = operator_rearmed_queue_item_keys(base, theirs);
        assert_eq!(keys.len(), 1, "{keys:?}");

        let merged =
            merge_by_component_with_operator_rearmed(Some(&base_state), ours, theirs, keys)
                .unwrap();
        assert!(merged.contains("- release + publish\n"), "{merged}");
        assert!(!merged.contains("~~release + publish~~"), "{merged}");
        assert!(merged.contains("~~do [#open]~~"), "{merged}");
        assert!(merged.contains("body"), "{merged}");

        let unscoped = merge_by_component(Some(&base_state), ours, theirs).unwrap();
        assert!(
            unscoped.contains("~~release + publish~~"),
            "evidence must not leak past its scope:\n{unscoped}"
        );
    }

    /// `#unstrikelost` (unreadable evidence): with no struck queue item in the
    /// base, re-arm evidence is empty for every operator cut, so a caller may
    /// skip the read. A struck item makes the evidence decisive.
    #[test]
    fn base_without_struck_queue_item_admits_no_rearm_evidence() {
        let open =
            "<!-- agent:queue -->\n- do [#open]\n- release + publish\n<!-- /agent:queue -->\n";
        let struck = open.replace("- release + publish", "- ~~release + publish~~");
        let run_struck =
            "<!-- agent:run -->\n- do [#open]\n- ~~release + publish~~\n<!-- /agent:run -->\n";
        let outside =
            "~~release + publish~~\n\n<!-- agent:queue -->\n- do [#open]\n<!-- /agent:queue -->\n";
        assert!(!base_holds_struck_queue_item(open));
        assert!(
            !base_holds_struck_queue_item(outside),
            "a strike outside the queue component is not a queue item"
        );
        for cut in [open, struck.as_str(), outside] {
            assert!(operator_rearmed_queue_item_keys(open, cut).is_empty());
            assert!(operator_rearmed_queue_item_keys(outside, cut).is_empty());
        }
        assert!(base_holds_struck_queue_item(&struck));
        assert!(base_holds_struck_queue_item(run_struck));
        assert_eq!(operator_rearmed_queue_item_keys(&struck, open).len(), 1);
    }

    /// Operator evidence never covers an item the operator left struck, nor a
    /// head whose struck side carries a revised instruction.
    #[test]
    fn operator_rearm_override_requires_matching_unstrike_evidence() {
        let base = "<!-- agent:queue -->\n- ~~release + publish~~\n<!-- /agent:queue -->\n";
        assert!(operator_rearmed_queue_item_keys(base, base).is_empty());
        let keys = operator_rearmed_queue_item_keys(
            base,
            "<!-- agent:queue -->\n- release + publish\n<!-- /agent:queue -->\n",
        );
        with_operator_rearmed_queue_items(keys, || {
            assert_eq!(
                operator_rearm_override(
                    "- ~~release + publish~~\n",
                    "- release + publish\n",
                    Some("- ~~release + publish~~\n"),
                )
                .as_deref(),
                Some("- release + publish\n")
            );
            assert_eq!(
                operator_rearm_override(
                    "- ~~release + publish v2~~\n",
                    "- release + publish\n",
                    Some("- ~~release + publish~~\n"),
                ),
                None,
                "a revised struck instruction is not the re-armed head"
            );
            assert_eq!(
                operator_rearm_override(
                    "- ~~release + publish~~\n",
                    "- release + publish\n",
                    Some("- release + publish\n"),
                ),
                None,
                "a base-live head is a fresh strike, not an operator re-arm"
            );
        });
    }

    #[test]
    fn merge_by_component_struck_free_text_head_not_resurrected_by_stale_unstrike() {
        let base = "<!-- agent:queue -->\n- ~~Still getting JB File Cache Conflict dialogs.~~\n<!-- /agent:queue -->\n";
        let ours = "<!-- agent:queue -->\n- Still getting JB File Cache Conflict dialogs.\n<!-- /agent:queue -->\n";
        let theirs = "<!-- agent:queue -->\n- ~~Still getting JB File Cache Conflict dialogs.~~\n<!-- /agent:queue -->\n";

        let base_state = CrdtDoc::from_text(base).encode_state();
        let merged = merge_by_component(Some(&base_state), ours, theirs).unwrap();

        let queue_body = merged
            .split("<!-- agent:queue -->")
            .nth(1)
            .and_then(|s| s.split("<!-- /agent:queue -->").next())
            .unwrap();
        assert!(
            queue_body.contains("~~Still getting JB File Cache Conflict dialogs.~~"),
            "struck free-text head must stay struck:\n{queue_body}"
        );
        let live = queue_body
            .lines()
            .filter(|l| {
                l.contains("Still getting JB File Cache Conflict dialogs.") && !l.contains("~~")
            })
            .count();
        assert_eq!(
            live, 0,
            "stale un-strike resurrected the struck free-text head LIVE:\n{queue_body}"
        );
    }

    /// Multi-cycle no-churn proof (`#qheadresidue`): strike a head, persist the
    /// struck state as the next cycle's base, then re-merge with a stale un-strike
    /// agent side every cycle. The head must stay struck across every cycle with
    /// no re-emit churn (struck stays struck, never re-added live then re-struck).
    #[test]
    fn merge_by_component_struck_head_stable_across_cycles_no_churn() {
        // Cycle 0 starts from a struck base.
        let mut base =
            "<!-- agent:queue -->\n- ~~do [#abcd] answered~~\n<!-- /agent:queue -->\n".to_string();
        for cycle in 0..3 {
            let base_state = CrdtDoc::from_text(&base).encode_state();
            // Agent side keeps regenerating the head LIVE (stale un-strike).
            let ours = "<!-- agent:queue -->\n- do [#abcd] answered\n<!-- /agent:queue -->\n";
            // Disk stays correctly struck.
            let theirs = "<!-- agent:queue -->\n- ~~do [#abcd] answered~~\n<!-- /agent:queue -->\n";
            let merged = merge_by_component(Some(&base_state), ours, theirs).unwrap();
            let queue_body = merged
                .split("<!-- agent:queue -->")
                .nth(1)
                .and_then(|s| s.split("<!-- /agent:queue -->").next())
                .unwrap();
            let live = queue_body
                .lines()
                .filter(|l| l.contains("do [#abcd]") && !l.contains("~~"))
                .count();
            assert_eq!(
                live, 0,
                "cycle {cycle}: head resurrected LIVE (churn):\n{queue_body}"
            );
            assert!(
                queue_body.contains("~~do [#abcd] answered~~"),
                "cycle {cycle}: struck head lost:\n{queue_body}"
            );
            assert_eq!(
                queue_body.matches("do [#abcd] answered").count(),
                1,
                "cycle {cycle}: head duplicated:\n{queue_body}"
            );
            // Persist the merged (lawful, struck) state as the next cycle's base.
            base = merged;
        }
    }

    // ---- #qcellmerge1: cross-cell contamination is impossible by construction --

    /// Build a 3-component template doc (`status`, `exchange`, `queue`) for the
    /// multi-component concurrent-edit case.
    fn doc_with_status_exchange_queue(status: &str, exchange: &str, queue: &str) -> String {
        format!(
            "---\nagent_doc_format: template\n---\n\n## Status\n\n<!-- agent:status -->\n{status}\n<!-- /agent:status -->\n\n## Exchange\n\n<!-- agent:exchange -->\n{exchange}\n<!-- /agent:exchange -->\n\n## Queue\n\n<!-- agent:queue -->\n{queue}\n<!-- /agent:queue -->\n"
        )
    }

    fn body_of<'a>(merged: &'a str, name: &str) -> &'a str {
        let open = format!("<!-- agent:{name} -->");
        let close = format!("<!-- /agent:{name} -->");
        merged
            .split(&open)
            .nth(1)
            .and_then(|s| s.split(&close).next())
            .unwrap_or("")
    }

    /// The headline `#qcellmerge1` invariant, asserted as one test in all three
    /// required directions: forward, inverse, and a multi-component concurrent
    /// edit. Each `agent:*` component is its own CRDT merge unit, so content from
    /// one component can NEVER splice into another — the live 2026-06-20
    /// console-output-in-`agent:queue` corruption class is unreproducible by
    /// construction.
    #[test]
    fn cross_cell_contamination_is_impossible() {
        let console = "```\n● Supervisor is now fresh (recycled to 0.34.35).\n```";

        // --- Forward: extra content in A (exchange) must NOT leak into B (queue).
        // The documented real failure shape: an `agent:exchange` console block
        // must never appear inside `agent:queue`. The agent appends the console
        // block to `exchange` while the operator concurrently types in `queue`.
        {
            let base = doc_with_exchange_queue("Q.", "- operator typing");
            let base_state = CrdtDoc::from_text(&base).encode_state();
            let ours = doc_with_exchange_queue(
                &format!("Q.\n\n### Re: q — opus\n\n{console}"),
                "- operator typing",
            );
            let theirs = doc_with_exchange_queue("Q.", "- operator typing more");

            let merged = merge_by_component(Some(&base_state), &ours, &theirs).unwrap();
            assert!(
                !body_of(&merged, "queue").contains("Supervisor is now fresh"),
                "FORWARD: exchange console block spliced into queue:\n{}",
                body_of(&merged, "queue")
            );
            // Both real edits survived, in their own cells.
            assert!(
                body_of(&merged, "exchange").contains("Supervisor is now fresh"),
                "FORWARD: console block lost from its own (exchange) cell:\n{merged}"
            );
            assert!(
                body_of(&merged, "queue").contains("typing more"),
                "FORWARD: operator queue edit lost:\n{merged}"
            );
        }

        // --- Inverse: extra content in B (queue) must NOT leak into A (exchange).
        // The operator pastes a multi-line fenced block into a `queue` item while
        // the agent concurrently appends a `### Re:` block to `exchange`. The
        // queue paste must never appear inside the exchange cell.
        {
            let queue_paste = "- here is my log:\n  ```\n  panic at line 9000\n  ```";
            let base = doc_with_exchange_queue("Q.", "- placeholder");
            let base_state = CrdtDoc::from_text(&base).encode_state();
            let ours =
                doc_with_exchange_queue("Q.\n\n### Re: q — opus\n\nAgent answer.", "- placeholder");
            let theirs = doc_with_exchange_queue("Q.", queue_paste);

            let merged = merge_by_component(Some(&base_state), &ours, &theirs).unwrap();
            assert!(
                !body_of(&merged, "exchange").contains("panic at line 9000"),
                "INVERSE: queue paste spliced into exchange:\n{}",
                body_of(&merged, "exchange")
            );
            assert!(
                body_of(&merged, "queue").contains("panic at line 9000"),
                "INVERSE: queue paste lost from its own cell:\n{merged}"
            );
            assert!(
                body_of(&merged, "exchange").contains("Agent answer."),
                "INVERSE: agent exchange edit lost:\n{merged}"
            );
        }

        // --- Multi-component concurrent edit: three cells (status, exchange,
        // queue) edited concurrently across ours/theirs. Each cell keeps exactly
        // its own edit and nothing crosses a cell boundary.
        {
            let base = doc_with_status_exchange_queue("idle", "Q.", "- do [#a1]");
            let base_state = CrdtDoc::from_text(&base).encode_state();
            // ours: agent flips status + appends an exchange response block.
            let ours = doc_with_status_exchange_queue(
                "running OURS_STATUS",
                &format!("Q.\n\n### Re: q — opus\n\n{console}"),
                "- do [#a1]",
            );
            // theirs: operator adds a queue item (and leaves status/exchange alone).
            let theirs =
                doc_with_status_exchange_queue("idle", "Q.", "- do [#a1]\n- do [#THEIRS_ITEM]");

            let merged = merge_by_component(Some(&base_state), &ours, &theirs).unwrap();

            let status_body = body_of(&merged, "status");
            let exchange_body = body_of(&merged, "exchange");
            let queue_body = body_of(&merged, "queue");

            // Each edit landed in its own cell.
            assert!(
                status_body.contains("OURS_STATUS"),
                "MULTI: status edit lost:\n{merged}"
            );
            assert!(
                exchange_body.contains("Supervisor is now fresh"),
                "MULTI: exchange edit lost:\n{merged}"
            );
            assert!(
                queue_body.contains("[#THEIRS_ITEM]"),
                "MULTI: queue edit lost:\n{merged}"
            );

            // Nothing crossed a cell boundary, in any direction.
            assert!(
                !status_body.contains("Supervisor is now fresh")
                    && !status_body.contains("[#THEIRS_ITEM]"),
                "MULTI: foreign content spliced into status:\n{status_body}"
            );
            assert!(
                !exchange_body.contains("OURS_STATUS") && !exchange_body.contains("[#THEIRS_ITEM]"),
                "MULTI: foreign content spliced into exchange:\n{exchange_body}"
            );
            assert!(
                !queue_body.contains("Supervisor is now fresh")
                    && !queue_body.contains("OURS_STATUS"),
                "MULTI: foreign content spliced into queue:\n{queue_body}"
            );
        }
    }

    /// A generated `[#q-…]` inserted at the list-marker origin sorts ahead of a
    /// concurrent replacement of that marker and publishes ` [#q-id]- …`.
    /// The row then no longer parses as a list item.
    #[test]
    fn generated_q_id_concurrent_with_line_replace_does_not_precede_the_list_marker() {
        use lazily::TextCrdt;

        let base = "- 🟡 [#subagent:blanksub#1] In sdk-dev.md, a blank subitem was created.\n";
        let annotation = " [#q-4cc5f6de6590]";
        let replacement = "- 🟡 [#subagent:orphansub#1] sdk-dev.md has some orphaned subitems. agent-doc seems to be deleting the root item and orphaning subitems.\n";
        let base_len = base.chars().count();
        let bump = base_len + replacement.chars().count() + 8;

        let base_crdt = TextCrdt::from_str(1, base);
        let mut agent = base_crdt.fork(2);
        let mut editor = base_crdt.fork(3);
        editor.delete_range(0, base_len);
        editor.insert_str(0, replacement);
        agent.insert_str(base_len, &"x".repeat(bump));
        agent.delete_range(base_len, bump);
        agent.insert_str(0, annotation);
        agent.merge(&editor);
        editor.merge(&agent);
        let union = agent.text();
        assert_eq!(union, editor.text(), "replicas diverged:\n{union}");
        assert!(
            union.contains(" [#q-4cc5f6de6590]-"),
            "raw union did not place the generated id ahead of the list marker:\n{union}"
        );
        assert!(
            !union.contains('x'),
            "clock padding stayed visible:\n{union}"
        );

        let repaired = agent_doc_element_queue::repair_generated_id_before_list_marker(&union);
        let repaired_line = repaired
            .lines()
            .find(|line| line.contains("orphansub"))
            .expect("orphansub row missing");
        assert!(
            repaired_line.trim_start().starts_with("- "),
            "repaired row is not a list item: {repaired_line}"
        );
        assert!(
            repaired_line.trim_end().ends_with("[#q-4cc5f6de6590]"),
            "generated id is not trailing: {repaired_line}"
        );
        assert!(
            !repaired.contains(" [#q-4cc5f6de6590]-"),
            "repair left the splice:\n{repaired}"
        );

        let mut trailing_agent = base_crdt.fork(2);
        let mut trailing_editor = base_crdt.fork(3);
        trailing_editor.delete_range(0, base_len);
        trailing_editor.insert_str(0, replacement);
        trailing_agent.insert_str(base_len, &"x".repeat(bump));
        trailing_agent.delete_range(base_len, bump);
        let newline_at = base_len - 1;
        trailing_agent.insert_str(newline_at, annotation);
        trailing_agent.merge(&trailing_editor);
        let trailing_union = trailing_agent.text();
        assert!(
            !trailing_union.contains(" [#q-4cc5f6de6590]-"),
            "an end-of-line id insert spliced ahead of the marker:\n{trailing_union}"
        );
        let trailing_repaired =
            agent_doc_element_queue::repair_generated_id_before_list_marker(&trailing_union);
        assert_eq!(trailing_repaired.as_ref(), trailing_union);

        let spliced = "<!-- agent:queue -->\n [#q-4cc5f6de6590]- 🟡 [#subagent:orphansub#1] orphaned subitems\n<!-- /agent:queue -->\n";
        let plan = crate::merge(crate::MergeRequest::cell(spliced, spliced, spliced));
        assert!(
            !plan.merged_doc.contains(" [#q-4cc5f6de6590]-"),
            "cell merge published the splice:\n{}",
            plan.merged_doc
        );
        assert!(
            plan.merged_doc
                .contains("- 🟡 [#subagent:orphansub#1] orphaned subitems [#q-4cc5f6de6590]"),
            "cell merge dropped the repaired row:\n{}",
            plan.merged_doc
        );
        let component = merge_by_component(None, spliced, spliced).expect("component merge");
        assert!(
            !component.contains(" [#q-4cc5f6de6590]-"),
            "component merge published the splice:\n{component}"
        );

        let clean = "<!-- agent:queue -->\n- 🟡 work [#q-4cc5f6de6590]\n<!-- /agent:queue -->\n";
        let kept = crate::merge(crate::MergeRequest::cell(clean, clean, clean));
        assert_eq!(kept.merged_doc, clean);

        let bare = "- blank subitem [#q-4cc5f6de6590]\n";
        assert_eq!(
            project_generated_id_onto_live(bare, ""),
            "",
            "an empty live cell must not become a bare generated-id token"
        );
    }
}
