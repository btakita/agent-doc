//! Per-cell document projection (`#qcellmerge1` groundwork).
//!
//! agent-doc's shipped [`crdt::merge`](crate::crdt::merge) reconciles concurrent
//! edits with a **whole-document** CRDT merge. When two sides touch unrelated
//! cells the yrs text merge can still splice content across component / item
//! boundaries — the recurring corruption class where, e.g., a queue head's text
//! ends up inside an exchange block.
//!
//! This module is **additive groundwork** for the eventual per-cell cutover. It
//! does *not* change `crdt::merge`. Instead it:
//!
//! 1. Projects a parsed agent-doc document into an **ordered, keyed, per-component
//!    model** ([`project_document`]): for each component occurrence an ordered
//!    `Vec<(NodeKey, ItemValue)>` keyed by the stable
//!    `component:occurrence:item-id:index` node-key scheme.
//! 2. Computes **minimal per-item ops** between two document revisions
//!    ([`diff_document`]) using the lazily [`reconcile`] LIS keyed-diff — so a
//!    structural edit becomes a handful of `Insert`/`Remove`/`Move`/`Update`
//!    ops scoped to one component, never a whole-component (or whole-document)
//!    replace.
//! 3. Drives a reactive [`SourceTree`]/[`SourceMap`] representation
//!    ([`DocumentCellTree`]) so an edit to one item invalidates only that item's
//!    value cell — the core anti-corruption property that the eventual
//!    per-cell merge needs.
//!
//! ## Reuse of the existing parse + key scheme
//!
//! - Component framing is parsed with [`agent_doc_element::element::parse`] (the single
//!   document-component parser).
//! - Item segmentation reuses the crdt module's keyed-child splitters
//!   ([`crate::crdt::split_list_children`] /
//!   [`crate::crdt::split_exchange_children`]) and their durable
//!   `list_item_key` identity (`id:<id>` / `txt:<normalized>`),
//!   so the same items that the live merge keys on are the items projected
//!   here. The crdt module's `PREAMBLE_KEY` leading-text child is preserved.
//!
//! The exposed [`NodeKey`] is the `component:occurrence:item-id:index` string
//! used throughout `turn_scope` / `op_log` (e.g. `queue:0:beta:0`), where
//! `item-id` is the durable child key.

use lazily::{
    Context, DiffOp, SemTree, SourceMap, SourceTree, TextCrdt, ThreadSafeContext,
    ThreadSafeSemTree, ThreadSafeSourceMap, ThreadSafeSourceTree, apply_to_map,
    apply_to_thread_safe_tree, apply_to_tree, reconcile,
};
use std::fmt;

use crate::crdt::{
    EditorOp, PREAMBLE_KEY, is_keyed_item_component, is_list_component, replay_editor_ops,
    split_exchange_children, split_list_children,
};
use agent_doc_element::element::{self, Component};
use agent_doc_element_queue::QueueItemLifecycle;

/// Environment variable that gates the live CRDT merge per-cell
/// 3-way path ([`merge_3way`], routed from [`crate::crdt::merge_by_component`]).
/// **Default ON** with an env kill-switch: per-cell merge is the production
/// default. Only an explicit falsy value (`0`/`false`/`off`/`no`) turns it off;
/// absent / empty / any other value ⇒ ON. See [`document_cell_merge_enabled`].
pub const CELL_MERGE_ENV: &str = "AGENT_DOC_CELL_MERGE";

/// Process-global serialization lock for tests that mutate the
/// `AGENT_DOC_CELL_MERGE` env var. The env var is process-wide, so flag-toggling
/// tests across modules (`document_cell`, `crdt`) must serialize through this single
/// lock to avoid racing each other. `pub(crate)` so sibling test modules share it.
#[cfg(test)]
pub(crate) static CELL_MERGE_ENV_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

/// Environment variable that opts a same-cell *both-sides-changed* divergence
/// into the op-level [`TextCrdt`] 3-way merge (`#qcellmerge1` opcapture rung).
///
/// **Sub-gate of [`CELL_MERGE_ENV`], default ON** with an env kill-switch. With
/// the per-cell merge seam ON ([`document_cell_merge_enabled`]), the `(both changed)`
/// branch first attempts a deterministic character-granular 3-way merge: two
/// edits to DISJOINT regions of one cell converge with BOTH preserved and NO
/// conflict; a true same-region overlap still records a [`CellConflict`] and
/// applies the policy. An explicit falsy value (`0`/`false`/`off`/`no`) restores
/// the legacy policy-only behavior. Forced OFF when the master switch is
/// explicitly disabled. See [`cell_merge_opcapture_enabled`] / [`op_level_merge`].
pub const CELL_MERGE_OPCAPTURE_ENV: &str = "AGENT_DOC_CELL_MERGE_OPCAPTURE";

/// Environment variable that opts a recorded same-region [`CellConflict`] into an
/// **operator-visible in-band conflict marker** in the merged document
/// (`#qcellconflict` conflict-surfacing rung).
///
/// **Sub-gate of [`CELL_MERGE_ENV`], default ON** with an env kill-switch. With
/// the per-cell merge seam ON, each genuine same-region content conflict appends
/// a deterministic, framing-safe HTML-comment conflict block to the conflicted
/// node's value, surfacing BOTH versions verbatim while keeping ours as the
/// active/structural text (never a fabricated blend). An explicit falsy value
/// (`0`/`false`/`off`/`no`) restores the legacy behavior: the conflict is
/// resolved ours-wins and only logged to stderr ([`log_conflicts`]) — the
/// operator never sees the losing side in the document. Forced OFF when the
/// master switch is explicitly disabled. A lawful lifecycle join is never a
/// conflict and never marked. See [`surface_conflict_markers`] / [`conflict_marker`].
pub const CELL_MERGE_CONFLICT_MARKERS_ENV: &str = "AGENT_DOC_CELL_MERGE_CONFLICT_MARKERS";

/// Parse an *explicitly* falsy on/off env value (`0`/`false`/`off`/`no`,
/// case/space-insensitive). The kill-switch counterpart for the default-ON
/// per-cell merge gates: an absent var, an empty value, or any unrecognized
/// value is NOT falsy — only the recognized kill-switch tokens disable a gate.
fn env_falsy(name: &str) -> bool {
    match std::env::var(name) {
        Ok(v) => {
            let v = v.trim().to_ascii_lowercase();
            matches!(v.as_str(), "0" | "false" | "off" | "no")
        }
        Err(_) => false,
    }
}

fn env_truthy(name: &str) -> bool {
    match std::env::var(name) {
        Ok(v) => {
            let v = v.trim().to_ascii_lowercase();
            matches!(v.as_str(), "1" | "true" | "on" | "yes")
        }
        Err(_) => false,
    }
}

/// Whether the per-cell 3-way merge routing seam is enabled. **Default ON** with
/// an env kill-switch: per-cell merge is the production default and only an
/// explicit falsy `AGENT_DOC_CELL_MERGE` (`0`/`false`/`off`/`no`, case/space-
/// insensitive) turns it off. Absent / empty / any non-falsy value ⇒ ON.
pub fn document_cell_merge_enabled() -> bool {
    !env_falsy(CELL_MERGE_ENV)
}

/// Whether the op-level [`TextCrdt`] 3-way merge for same-cell both-sides edits is
/// enabled (`#qcellmerge1` opcapture). **Default ON** with an env kill-switch:
/// only an explicit falsy `AGENT_DOC_CELL_MERGE_OPCAPTURE` turns it off. As a
/// sub-feature of the per-cell merge stack, it is also forced OFF whenever the
/// master switch [`document_cell_merge_enabled`] is explicitly disabled — disabling the
/// master kills the whole stack regardless of the sub-gate value.
pub fn cell_merge_opcapture_enabled() -> bool {
    document_cell_merge_enabled() && !env_falsy(CELL_MERGE_OPCAPTURE_ENV)
}

/// Whether recorded same-region [`CellConflict`]s are surfaced as operator-visible
/// in-band conflict markers (`#qcellconflict`). **Default OFF** as of
/// #provauth1/#provauth4: same-cell conflicts now resolve by component
/// authorship (operator-owned cells keep the operator's edit, agent-owned cells
/// keep the binary's — see [`component_conflict_policy`]), so an in-band
/// `<<<<<<<` marker would re-surface an operator action as a suspicious conflict,
/// which is exactly what the provenance principle forbids. The marker machinery
/// is retained behind an explicit opt-in (`AGENT_DOC_CELL_MERGE_CONFLICT_MARKERS`
/// truthy) for debugging/inspection only. As a sub-feature of the per-cell merge
/// stack it is still forced OFF whenever [`document_cell_merge_enabled`] is disabled.
pub fn cell_merge_conflict_markers_enabled() -> bool {
    document_cell_merge_enabled() && env_truthy(CELL_MERGE_CONFLICT_MARKERS_ENV)
}

/// The stable per-item identity: `component:occurrence:item-id:index`, matching
/// the node-key scheme used by `turn_scope`/`op_log` (e.g. `queue:0:beta:0`).
///
/// `item-id` is the durable child key (`id:<id>` or `txt:<normalized>`), which
/// is stable across strike / text edits; `index` is the child's position within
/// the occurrence at projection time and is informational only (the durable
/// identity is `component:occurrence:item-id`, so a pure reorder keeps the key
/// minus its trailing index — see [`node_key_identity`]).
pub type NodeKey = String;

/// An item's content: the exact source slice of the keyed child (lossless —
/// concatenating an occurrence's item values reproduces its component body).
pub type ItemValue = String;

/// Build the `component:occurrence:item-id:index` node key.
fn make_node_key(component: &str, occurrence: usize, item_id: &str, index: usize) -> NodeKey {
    format!("{component}:{occurrence}:{item_id}:{index}")
}

/// True when an occurrence projected to the reserved single whole-body item
/// (unsplittable / non-item component — `split_keyed_children` returned `None`)
/// rather than real keyed children. The keyed compose is only sound when ours
/// and theirs agree on splittability; a body-only-vs-keyed mismatch mirrors the
/// legacy `reconcile_component_body` `split(...)?` guard (either side
/// unsplittable ⇒ whole-component leaf merge).
fn is_body_only(occ: &ComponentOccurrence) -> bool {
    occ.items.len() == 1
        && occ.items[0].0 == make_node_key(&occ.component, occ.occurrence, "body", 0)
}

/// The reorder-stable identity of a node key: everything but the trailing
/// `:index`. Two revisions of the same item (same component/occurrence/item-id)
/// share this even if the item moved, so the keyed diff matches them.
pub fn node_key_identity(key: &str) -> &str {
    match key.rfind(':') {
        Some(i) => &key[..i],
        None => key,
    }
}

fn duplicate_primary_identity(key: &str) -> Option<&str> {
    // `:duplicate:` is the exchange response-heading disambiguator.
    // `:repeat:` is an operator row that matched no base row. A base-matched
    // `:slot:` is the row itself, so it is not a replay marker.
    for marker in [":duplicate:", ":repeat:"] {
        if let Some((primary, ordinal)) = key.rsplit_once(marker)
            && !ordinal.is_empty()
            && ordinal.bytes().all(|byte| byte.is_ascii_digit())
        {
            return Some(primary);
        }
    }
    None
}

/// Strip a within-document disambiguator so cross-version matching does not
/// use a position count. `:occ:` exists only inside one projection.
fn repeat_disambiguator_primary(identity: &str) -> &str {
    for marker in [":duplicate:", ":repeat:", ":slot:", ":occ:"] {
        if let Some((primary, ordinal)) = identity.rsplit_once(marker)
            && !ordinal.is_empty()
            && ordinal.bytes().all(|byte| byte.is_ascii_digit())
        {
            return primary;
        }
    }
    identity
}

/// One component occurrence projected into an ordered keyed item sequence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComponentOccurrence {
    /// Component name (`queue`, `backlog`, `exchange`, …).
    pub component: String,
    /// 0-based occurrence index of this component name within the document.
    pub occurrence: usize,
    /// Ordered `(node_key, item_value)` pairs for this occurrence's keyed items.
    /// Keyed by [`NodeKey`]; values are the lossless source slices.
    pub items: Vec<(NodeKey, ItemValue)>,
}

impl ComponentOccurrence {
    /// The diff-stable keyed view (`identity` → value), dropping the positional
    /// `:index` suffix so a pure reorder is matched as a `Move`, not
    /// remove+insert. This is what feeds the lazily [`reconcile`].
    fn keyed_for_diff(&self) -> Vec<(String, ItemValue)> {
        self.items
            .iter()
            .map(|(k, v)| (node_key_identity(k).to_string(), v.clone()))
            .collect()
    }
}

/// Per-component diff between two document revisions: the component identity plus
/// the minimal lazily op set for its item level.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComponentDiff {
    /// Component name.
    pub component: String,
    /// 0-based occurrence index.
    pub occurrence: usize,
    /// Minimal per-item ops (`Insert`/`Remove`/`Move`/`Update`) keyed by the
    /// reorder-stable node-key identity (`component:occurrence:item-id`).
    pub ops: Vec<DiffOp<String, ItemValue>>,
}

impl ComponentDiff {
    /// True when this component has no item-level changes (no cross-cell splice
    /// touched it).
    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }
}

/// A focused mutation against one semantic document cell.
///
/// The identity is the reorder-stable cell identity returned by
/// [`node_key_identity`], for example `queue:0:id:alpha` or
/// `status:0:body`. Values are exact source slices for that cell; the renderer
/// only replaces/reorders the targeted component occurrence's item sequence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DocumentCellMutation {
    Set {
        component: String,
        occurrence: usize,
        identity: String,
        value: ItemValue,
    },
    Insert {
        component: String,
        occurrence: usize,
        identity: String,
        value: ItemValue,
        index: usize,
    },
    Remove {
        component: String,
        occurrence: usize,
        identity: String,
    },
    Move {
        component: String,
        occurrence: usize,
        identity: String,
        to: usize,
    },
}

impl DocumentCellMutation {
    pub fn component(&self) -> &str {
        match self {
            Self::Set { component, .. }
            | Self::Insert { component, .. }
            | Self::Remove { component, .. }
            | Self::Move { component, .. } => component,
        }
    }

    pub fn occurrence(&self) -> usize {
        match self {
            Self::Set { occurrence, .. }
            | Self::Insert { occurrence, .. }
            | Self::Remove { occurrence, .. }
            | Self::Move { occurrence, .. } => *occurrence,
        }
    }

    pub fn identity(&self) -> &str {
        match self {
            Self::Set { identity, .. }
            | Self::Insert { identity, .. }
            | Self::Remove { identity, .. }
            | Self::Move { identity, .. } => identity,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DocumentCellMutationError {
    Parse(String),
    ComponentNotFound {
        component: String,
        occurrence: usize,
    },
    CellNotFound {
        component: String,
        occurrence: usize,
        identity: String,
    },
    CellAlreadyExists {
        component: String,
        occurrence: usize,
        identity: String,
    },
    DuplicateCellIdentity {
        component: String,
        occurrence: usize,
        identity: String,
    },
    InvalidIndex {
        component: String,
        occurrence: usize,
        index: usize,
        len: usize,
    },
}

impl fmt::Display for DocumentCellMutationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Parse(err) => write!(f, "failed to parse document components: {err}"),
            Self::ComponentNotFound {
                component,
                occurrence,
            } => write!(
                f,
                "component `{component}` occurrence {occurrence} was not found"
            ),
            Self::CellNotFound {
                component,
                occurrence,
                identity,
            } => write!(
                f,
                "cell `{identity}` was not found in component `{component}` occurrence {occurrence}"
            ),
            Self::CellAlreadyExists {
                component,
                occurrence,
                identity,
            } => write!(
                f,
                "cell `{identity}` already exists in component `{component}` occurrence {occurrence}"
            ),
            Self::DuplicateCellIdentity {
                component,
                occurrence,
                identity,
            } => write!(
                f,
                "duplicate cell identity `{identity}` in component `{component}` occurrence {occurrence}"
            ),
            Self::InvalidIndex {
                component,
                occurrence,
                index,
                len,
            } => write!(
                f,
                "cell index {index} is out of range for component `{component}` occurrence {occurrence} with {len} cells"
            ),
        }
    }
}

impl std::error::Error for DocumentCellMutationError {}

/// Project a parsed document body into ordered keyed item sequences, one per
/// component occurrence.
///
/// Components whose body is not item-structured (not a list component and not
/// `exchange`, or with no splittable / uniquely-keyed children) are projected as
/// a single whole-component item keyed `component:occurrence:body:0` — so the
/// diff degrades to a whole-component `Update` (still scoped to that occurrence,
/// never cross-component) exactly where the live merge would fall back to the
/// flat path.
pub fn project_document(doc: &str) -> Vec<ComponentOccurrence> {
    let components = match element::parse(doc) {
        Ok(c) => c,
        Err(_) => return Vec::new(),
    };
    let mut occurrence_counts: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    let mut out = Vec::with_capacity(components.len());
    for comp in &components {
        let occ = occurrence_counts.entry(comp.name.clone()).or_insert(0);
        let occurrence = *occ;
        *occ += 1;
        out.push(project_component(doc, comp, occurrence));
    }
    out
}

/// Apply one focused semantic-cell mutation and render the resulting markdown
/// projection.
///
/// This is the string boundary for the per-cell document model: callers name one
/// cell, while this function replaces only the owning component occurrence's
/// item sequence and preserves surrounding document text and markers verbatim.
pub fn apply_document_cell_mutation(
    doc: &str,
    mutation: &DocumentCellMutation,
) -> Result<String, DocumentCellMutationError> {
    let comps =
        element::parse(doc).map_err(|err| DocumentCellMutationError::Parse(err.to_string()))?;
    let mut occurrence_counts: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();

    for comp in &comps {
        let occurrence = occurrence_counts.entry(comp.name.clone()).or_insert(0);
        let current_occurrence = *occurrence;
        *occurrence += 1;

        if comp.name == mutation.component() && current_occurrence == mutation.occurrence() {
            let occurrence = project_component(doc, comp, current_occurrence);
            let mut items = occurrence
                .items
                .iter()
                .map(|(key, value)| (node_key_identity(key).to_string(), value.clone()))
                .collect::<Vec<_>>();
            ensure_unique_cell_identities(mutation.component(), mutation.occurrence(), &items)?;
            apply_document_cell_mutation_to_items(&mut items, mutation)?;
            let body = items
                .into_iter()
                .map(|(_, value)| value)
                .collect::<String>();
            return Ok(comp.replace_content(doc, &body));
        }
    }

    Err(DocumentCellMutationError::ComponentNotFound {
        component: mutation.component().to_string(),
        occurrence: mutation.occurrence(),
    })
}

fn ensure_unique_cell_identities(
    component: &str,
    occurrence: usize,
    items: &[(String, ItemValue)],
) -> Result<(), DocumentCellMutationError> {
    let mut seen = std::collections::HashSet::new();
    for (identity, _) in items {
        if !seen.insert(identity.clone()) {
            return Err(DocumentCellMutationError::DuplicateCellIdentity {
                component: component.to_string(),
                occurrence,
                identity: identity.clone(),
            });
        }
    }
    Ok(())
}

fn apply_document_cell_mutation_to_items(
    items: &mut Vec<(String, ItemValue)>,
    mutation: &DocumentCellMutation,
) -> Result<(), DocumentCellMutationError> {
    let component = mutation.component().to_string();
    let occurrence = mutation.occurrence();
    match mutation {
        DocumentCellMutation::Set {
            identity, value, ..
        } => {
            let Some((_, existing)) = items.iter_mut().find(|(id, _)| id == identity) else {
                return Err(DocumentCellMutationError::CellNotFound {
                    component,
                    occurrence,
                    identity: identity.clone(),
                });
            };
            let mut replacement = value.clone();
            // The source cell owns the separator before its neighbour. A
            // focused annotation update may carry only the visible row bytes;
            // retain that separator so composing cells cannot glue the next
            // prompt's lifecycle markers onto this one.
            if existing.ends_with('\n') && !replacement.ends_with('\n') {
                replacement.push_str(if existing.ends_with("\r\n") {
                    "\r\n"
                } else {
                    "\n"
                });
            }
            *existing = replacement;
        }
        DocumentCellMutation::Insert {
            identity,
            value,
            index,
            ..
        } => {
            if items.iter().any(|(id, _)| id == identity) {
                return Err(DocumentCellMutationError::CellAlreadyExists {
                    component,
                    occurrence,
                    identity: identity.clone(),
                });
            }
            if *index > items.len() {
                return Err(DocumentCellMutationError::InvalidIndex {
                    component,
                    occurrence,
                    index: *index,
                    len: items.len(),
                });
            }
            items.insert(*index, (identity.clone(), value.clone()));
        }
        DocumentCellMutation::Remove { identity, .. } => {
            let Some(index) = items.iter().position(|(id, _)| id == identity) else {
                return Err(DocumentCellMutationError::CellNotFound {
                    component,
                    occurrence,
                    identity: identity.clone(),
                });
            };
            items.remove(index);
        }
        DocumentCellMutation::Move { identity, to, .. } => {
            let Some(index) = items.iter().position(|(id, _)| id == identity) else {
                return Err(DocumentCellMutationError::CellNotFound {
                    component,
                    occurrence,
                    identity: identity.clone(),
                });
            };
            if *to >= items.len() {
                return Err(DocumentCellMutationError::InvalidIndex {
                    component,
                    occurrence,
                    index: *to,
                    len: items.len(),
                });
            }
            let item = items.remove(index);
            items.insert(*to, item);
        }
    }
    Ok(())
}

/// Project a single component occurrence into ordered keyed items.
fn project_component(doc: &str, comp: &Component, occurrence: usize) -> ComponentOccurrence {
    let body = comp.content(doc);
    let children = split_keyed_children(&comp.name, body);
    let items = match children {
        Some(children) => children
            .into_iter()
            .enumerate()
            .map(|(index, (key, text))| (make_node_key(&comp.name, occurrence, &key, index), text))
            .collect(),
        // Unsplittable / non-item component: one whole-body item. The reserved
        // `body` item-id never collides with a real child key (`id:`/`txt:`/
        // PREAMBLE) so a body-only component still gets a stable key.
        None => vec![(
            make_node_key(&comp.name, occurrence, "body", 0),
            body.to_string(),
        )],
    };
    ComponentOccurrence {
        component: comp.name.clone(),
        occurrence,
        items,
    }
}

// ---------------------------------------------------------------------------
// Op-capture rung (`#qcellmerge1` op routing): span-aware projection.
//
// `project_document` exposes `(NodeKey, ItemValue)` without byte spans, so a
// captured absolute-offset [`EditorOp`] cannot be located in a cell. This rung
// adds a parallel *span-aware* projection ([`project_document_spans`]) that, for
// each keyed item, records its **byte span** `(start, end)` in the FULL source
// document. A component body sits at `&doc[comp.open_end..comp.close_start]`
// (see `element::Component::content`), and the splitters are lossless
// (`children.map(text).collect() == body`), so each item's full-doc span is
// `comp.open_end + accumulated_child_len .. + item_len`. An absolute op offset
// then resolves to the unique containing item — or to none (structural framing /
// boundary-crossing), which forces a conservative fallback.
// ---------------------------------------------------------------------------

/// A half-open byte span `[start, end)` into the full source document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteSpan {
    /// Inclusive start byte offset in the full document.
    pub start: usize,
    /// Exclusive end byte offset in the full document.
    pub end: usize,
}

impl ByteSpan {
    /// True when `offset` lies within `[start, end)`.
    fn contains_offset(&self, offset: usize) -> bool {
        offset >= self.start && offset < self.end
    }

    /// True when the whole half-open range `[lo, hi)` lies within this span
    /// (`lo == hi` permitted at any in-span boundary — an empty edit point).
    fn contains_range(&self, lo: usize, hi: usize) -> bool {
        lo >= self.start && hi <= self.end && lo <= hi
    }
}

/// One projected item plus its full-document byte span. `node_key` /  `value`
/// mirror [`ComponentOccurrence::items`]; `span` is the lossless source range of
/// `value` in the full document (so concatenating an occurrence's spans in order
/// reproduces its body, and the spans tile the body with no gaps).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemSpan {
    /// Component name (`queue`, `exchange`, …).
    pub component: String,
    /// 0-based occurrence index of that component name.
    pub occurrence: usize,
    /// Full `component:occurrence:item-id:index` node key.
    pub node_key: NodeKey,
    /// Reorder-stable identity (`component:occurrence:item-id`).
    pub identity: String,
    /// The item's exact source text.
    pub value: ItemValue,
    /// The item's byte span in the FULL document.
    pub span: ByteSpan,
}

/// Project a document into span-aware items, one entry per keyed item across all
/// component occurrences, in document order. Back-compatible companion to
/// [`project_document`] (which the 26 existing callers/tests keep using).
///
/// Only the **item interiors** are projected: the component open/close markers,
/// frontmatter, and any inter-component interstitial text are deliberately NOT
/// covered, so an op landing in that structural framing resolves to no item and
/// forces the conservative fallback in [`route_ops_to_cells`].
///
/// Returns `None` on a parse error (caller falls back).
pub fn project_document_spans(doc: &str) -> Option<Vec<ItemSpan>> {
    let components = element::parse(doc).ok()?;
    // Top-level components only (mirror `parse_doc_nodes` / `segment_into_nodes`).
    let top: Vec<&Component> = components
        .iter()
        .filter(|c| {
            !components.iter().any(|o| {
                !std::ptr::eq(o, *c) && o.open_start <= c.open_start && c.close_end <= o.close_end
            })
        })
        .collect();
    let mut top = top;
    top.sort_by_key(|c| c.open_start);

    let mut occurrence_counts: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    let mut out = Vec::new();
    for comp in top {
        let occ = occurrence_counts.entry(comp.name.clone()).or_insert(0);
        let occurrence = *occ;
        *occ += 1;
        // Body sits at [open_end, close_start); each item span is body-relative
        // offset translated by `open_end` into the full document.
        let body_start = comp.open_end;
        let body = comp.content(doc);
        let occ_proj = project_component(doc, comp, occurrence);
        let mut cursor = body_start;
        for (node_key, value) in occ_proj.items {
            let start = cursor;
            let end = start + value.len();
            cursor = end;
            out.push(ItemSpan {
                component: comp.name.clone(),
                occurrence,
                identity: node_key_identity(&node_key).to_string(),
                node_key,
                value,
                span: ByteSpan { start, end },
            });
        }
        // Lossless invariant: the item spans must exactly tile the body. If the
        // splitter ever drifted from `content`, decline (caller falls back) — we
        // never want an op routed against a mis-tiled body.
        debug_assert_eq!(cursor, body_start + body.len(), "item spans must tile body");
        if cursor != body_start + body.len() {
            return None;
        }
    }
    Some(out)
}

/// Split a component body into `(item_key, text)` pairs reusing the crdt module's
/// keyed-child segmentation. Returns `None` (caller falls back to a single
/// whole-body item) when the body is not item-structured or its keys are not
/// unique — mirroring the live merge's fall-back-to-flat condition.
fn split_keyed_children(name: &str, body: &str) -> Option<Vec<(String, String)>> {
    let children = if name == "exchange" {
        split_exchange_children(body)
    } else if is_keyed_item_component(name) {
        split_list_children(body)
    } else {
        None
    }?;
    // Duplicate prompt text — including duplicate durable `[#id]` prompts — can
    // be intentional operator input. Preserve every occurrence. Exchange
    // response headings keep a forward `:duplicate:N` so two `### Re:` turns
    // stay distinct (`#dupreheadingcollide`); that keying is lossless and is
    // not an operator-row identity. Operator rows use `:occ:N` only so this
    // projection's map keys stay unique. Compose strips it and matches rows by
    // instruction text against the base, so a same-key row inserted ahead
    // cannot renumber the others (`#duplicateordinalshift`).
    let mut occurrences = std::collections::HashMap::<String, usize>::new();
    let mut pairs = Vec::with_capacity(children.len());
    for child in &children {
        let base_key = if child.key == PREAMBLE_KEY {
            "preamble".to_string()
        } else {
            child.key.clone()
        };
        let ordinal = occurrences.entry(base_key.clone()).or_default();
        let key = if *ordinal == 0 {
            base_key
        } else if name == "exchange" {
            format!("{base_key}:duplicate:{ordinal}")
        } else {
            format!("{base_key}:occ:{ordinal}")
        };
        *ordinal += 1;
        pairs.push((key, child.text.clone()));
    }
    Some(pairs)
}

/// Longest common subsequence, reconstructed from the end so that when several
/// alignments are equally long (byte-identical rows) the later rows keep the
/// match and the extra row is the earlier one. An ahead insert then does not
/// take an existing row's identity. Distinct texts have one alignment, so an
/// end insert of a different row stays an end insert.
fn lcs_index_pairs(left: &[String], right: &[String]) -> Vec<(usize, usize)> {
    let n = left.len();
    let m = right.len();
    let mut dp = vec![vec![0usize; m + 1]; n + 1];
    for i in 0..n {
        for j in 0..m {
            if left[i] == right[j] {
                dp[i + 1][j + 1] = dp[i][j] + 1;
            } else {
                dp[i + 1][j + 1] = dp[i][j + 1].max(dp[i + 1][j]);
            }
        }
    }
    let mut pairs = Vec::new();
    let (mut i, mut j) = (n, m);
    while i > 0 && j > 0 {
        if left[i - 1] == right[j - 1] && dp[i][j] == dp[i - 1][j - 1] + 1 {
            pairs.push((i - 1, j - 1));
            i -= 1;
            j -= 1;
        } else if dp[i - 1][j] >= dp[i][j - 1] {
            i -= 1;
        } else {
            j -= 1;
        }
    }
    pairs.reverse();
    pairs
}

/// Which of several equally good alignments of byte-identical
/// rows a repeat match takes. `Late` keeps the later copies matched (an ahead
/// insert keeps a fresh id); `Early` keeps the earlier ones. A merge whose
/// result depends on the choice cannot tell the copies apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RepeatBias {
    Late,
    Early,
}

/// [`lcs_index_pairs`] under `bias`: `Early` aligns the reversed sequences,
/// so ties keep the earlier copies.
fn lcs_index_pairs_biased(
    left: &[String],
    right: &[String],
    bias: RepeatBias,
) -> Vec<(usize, usize)> {
    match bias {
        RepeatBias::Late => lcs_index_pairs(left, right),
        RepeatBias::Early => {
            let rev = |rows: &[String]| rows.iter().rev().cloned().collect::<Vec<_>>();
            let (n, m) = (left.len(), right.len());
            let mut pairs: Vec<(usize, usize)> = lcs_index_pairs(&rev(left), &rev(right))
                .into_iter()
                .map(|(i, j)| (n - 1 - i, m - 1 - j))
                .collect();
            pairs.reverse();
            pairs
        }
    }
}

/// Edit-distance alignment (match 0, substitute 1, insert/delete 1), returning
/// the matched pairs. Unlike an LCS, a row edited in place pairs with the base
/// row at its position, so the copies around it keep their ordinal places.
/// Ties keep the later copies matched, like [`lcs_index_pairs`].
fn edit_alignment_late(left: &[String], right: &[String]) -> Vec<(usize, usize)> {
    let n = left.len();
    let m = right.len();
    let mut dp = vec![vec![0usize; m + 1]; n + 1];
    for (i, row) in dp.iter_mut().enumerate() {
        row[0] = i;
    }
    for (j, cell) in dp[0].iter_mut().enumerate() {
        *cell = j;
    }
    for i in 0..n {
        for j in 0..m {
            let diagonal = dp[i][j] + usize::from(left[i] != right[j]);
            dp[i + 1][j + 1] = diagonal.min(dp[i][j + 1] + 1).min(dp[i + 1][j] + 1);
        }
    }
    let mut pairs = Vec::new();
    let (mut i, mut j) = (n, m);
    while i > 0 && j > 0 {
        let same = left[i - 1] == right[j - 1];
        if same && dp[i][j] == dp[i - 1][j - 1] {
            pairs.push((i - 1, j - 1));
            i -= 1;
            j -= 1;
        } else if !same && dp[i][j] == dp[i - 1][j - 1] + 1 {
            i -= 1;
            j -= 1;
        } else if dp[i][j] == dp[i - 1][j] + 1 {
            i -= 1;
        } else {
            j -= 1;
        }
    }
    pairs.reverse();
    pairs
}

fn edit_alignment(left: &[String], right: &[String], bias: RepeatBias) -> Vec<(usize, usize)> {
    match bias {
        RepeatBias::Late => edit_alignment_late(left, right),
        RepeatBias::Early => {
            let rev = |rows: &[String]| rows.iter().rev().cloned().collect::<Vec<_>>();
            let (n, m) = (left.len(), right.len());
            let mut pairs: Vec<(usize, usize)> = edit_alignment_late(&rev(left), &rev(right))
                .into_iter()
                .map(|(i, j)| (n - 1 - i, m - 1 - j))
                .collect();
            pairs.reverse();
            pairs
        }
    }
}

/// Which base row each side row is, by position in the whole
/// component, not only among its identical copies. Two `#rebase` rows under
/// one head share a parent and a text, so the per-copy match could only guess,
/// and an LCS over the copies alone kept the last one: an edit to the second
/// copy read as an edit to the first, and a strike on the first then landed
/// on the wrong row or was lost. Aligning every row (unchanged neighbours
/// anchor the copies, an edited row keeps its ordinal slot) settles the copy.
///
/// `pins` are side rows whose base row is known from the editor's captured
/// ops (a cell no op touched is that base cell, byte for byte). They are fixed
/// anchors; the rows between them align on their own.
fn positional_matches(
    side_sig: &[String],
    base_sig: &[String],
    bias: RepeatBias,
    pins: Option<&[Option<usize>]>,
) -> Vec<Option<usize>> {
    let mut matched = vec![None; side_sig.len()];
    let mut anchors: Vec<(usize, usize)> = pins
        .map(|pins| {
            pins.iter()
                .enumerate()
                .filter_map(|(side, base)| base.map(|base| (side, base)))
                .filter(|&(side, base)| side < side_sig.len() && base < base_sig.len())
                .collect()
        })
        .unwrap_or_default();
    if !anchors
        .windows(2)
        .all(|w| w[0].0 < w[1].0 && w[0].1 < w[1].1)
    {
        anchors.clear();
    }
    let (mut side_from, mut base_from) = (0usize, 0usize);
    for anchor in anchors
        .iter()
        .copied()
        .map(Some)
        .chain(std::iter::once(None))
    {
        let side_end = anchor.map_or(side_sig.len(), |(side, _)| side);
        let base_end = anchor.map_or(base_sig.len(), |(_, base)| base);
        for (side, base) in edit_alignment(
            &side_sig[side_from..side_end],
            &base_sig[base_from..base_end],
            bias,
        ) {
            matched[side_from + side] = Some(base_from + base);
        }
        if let Some((side, base)) = anchor {
            matched[side] = Some(base);
            side_from = side + 1;
            base_from = base + 1;
        }
    }
    matched
}

fn repeat_indices(ids: &[String], primary: &str) -> Vec<usize> {
    ids.iter()
        .enumerate()
        .filter(|(_, id)| repeat_disambiguator_primary(id) == primary)
        .map(|(index, _)| index)
        .collect()
}

fn repeat_side_needs_align(ids: &[String], indexes: &[usize], primary: &str) -> bool {
    indexes.len() > 1 || indexes.iter().any(|&index| ids[index] != primary)
}

/// Match `side` onto `base` by instruction text. When the unmatched counts are
/// equal, pair those leftovers in order so a pure edit of one repeated row
/// still lands on that row. Unequal leftovers are inserts or deletes.
///
/// `#e107moved`: byte-identical nested rows (three `~~#justdoit~~` answers
/// under three different parents) are matched by the row they hang under
/// first. Text alone gave the deletion of the last copy to the first one: the
/// LCS keeps the later rows, so the removed row under the struck
/// `[#q-e107b04c1cd5]` head was read as the answer under a Remaining entry.
/// The head then survived as that answer's parent anchor, inside another
/// response tree, and the answer it lost was written back as a duplicate.
/// Rows whose parent changed fall back to the text-only pass.
///
/// `positional` is the first pass, read from the whole-component
/// alignment ([`positional_matches`]), so copies under one parent pair by
/// their place among their neighbours rather than by the copies alone.
fn match_repeat_side(
    positional: &[(usize, usize)],
    side_texts: &[String],
    base_texts: &[String],
    bias: RepeatBias,
) -> Vec<Option<usize>> {
    let mut matched = vec![None; side_texts.len()];
    let mut base_taken = vec![false; base_texts.len()];
    for &(side, base) in positional {
        matched[side] = Some(base);
        base_taken[base] = true;
    }
    let side_left: Vec<usize> = (0..side_texts.len())
        .filter(|&index| matched[index].is_none())
        .collect();
    let base_left: Vec<usize> = (0..base_texts.len())
        .filter(|&index| !base_taken[index])
        .collect();
    let side_left_texts: Vec<String> = side_left
        .iter()
        .map(|&index| side_texts[index].clone())
        .collect();
    let base_left_texts: Vec<String> = base_left
        .iter()
        .map(|&index| base_texts[index].clone())
        .collect();
    for (side, base) in lcs_index_pairs_biased(&side_left_texts, &base_left_texts, bias) {
        matched[side_left[side]] = Some(base_left[base]);
        base_taken[base_left[base]] = true;
    }
    let unmatched_side: Vec<usize> = matched
        .iter()
        .enumerate()
        .filter(|(_, slot)| slot.is_none())
        .map(|(index, _)| index)
        .collect();
    let unmatched_base: Vec<usize> = base_taken
        .iter()
        .enumerate()
        .filter(|(_, taken)| !**taken)
        .map(|(index, _)| index)
        .collect();
    if unmatched_side.len() == unmatched_base.len() {
        for (side, base) in unmatched_side.into_iter().zip(unmatched_base) {
            matched[side] = Some(base);
        }
    }
    matched
}

/// One side's rows for repeat alignment: instruction text, and the base row
/// each row is by its place in the whole component ([`positional_matches`];
/// `None` for the base itself).
struct RepeatRows<'a> {
    text: &'a [String],
    positional: Option<&'a [Option<usize>]>,
}

/// The group-local first-pass pairs of one side: side rows whose positional
/// base row is a copy in the same group.
fn positional_group_pairs(
    rows: &RepeatRows<'_>,
    side_at: &[usize],
    base_at: &[usize],
) -> Vec<(usize, usize)> {
    let Some(positional) = rows.positional else {
        return Vec::new();
    };
    side_at
        .iter()
        .enumerate()
        .filter_map(|(pos, &index)| {
            let base = positional.get(index).copied().flatten()?;
            let slot = base_at.iter().position(|&at| at == base)?;
            Some((pos, slot))
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn align_repeat_primary(
    primary: &str,
    bias: RepeatBias,
    base_ids: &mut [String],
    base_rows: &RepeatRows<'_>,
    ours_ids: &mut [String],
    ours_rows: &RepeatRows<'_>,
    theirs_ids: &mut [String],
    theirs_rows: &RepeatRows<'_>,
) {
    let (base_text, ours_text, theirs_text) = (base_rows.text, ours_rows.text, theirs_rows.text);
    let base_at = repeat_indices(base_ids, primary);
    let ours_at = repeat_indices(ours_ids, primary);
    let theirs_at = repeat_indices(theirs_ids, primary);
    if !repeat_side_needs_align(base_ids, &base_at, primary)
        && !repeat_side_needs_align(ours_ids, &ours_at, primary)
        && !repeat_side_needs_align(theirs_ids, &theirs_at, primary)
    {
        return;
    }
    for (slot, &index) in base_at.iter().enumerate() {
        base_ids[index] = if slot == 0 {
            primary.to_string()
        } else {
            format!("{primary}:slot:{slot}")
        };
    }
    let base_texts: Vec<String> = base_at
        .iter()
        .map(|&index| base_text[index].clone())
        .collect();
    let ours_texts: Vec<String> = ours_at
        .iter()
        .map(|&index| ours_text[index].clone())
        .collect();
    let theirs_texts: Vec<String> = theirs_at
        .iter()
        .map(|&index| theirs_text[index].clone())
        .collect();
    let ours_match = match_repeat_side(
        &positional_group_pairs(ours_rows, &ours_at, &base_at),
        &ours_texts,
        &base_texts,
        bias,
    );
    let theirs_match = match_repeat_side(
        &positional_group_pairs(theirs_rows, &theirs_at, &base_at),
        &theirs_texts,
        &base_texts,
        bias,
    );
    for (pos, slot) in ours_match.iter().enumerate() {
        if let Some(slot) = slot {
            ours_ids[ours_at[pos]] = base_ids[base_at[*slot]].clone();
        }
    }
    for (pos, slot) in theirs_match.iter().enumerate() {
        if let Some(slot) = slot {
            theirs_ids[theirs_at[pos]] = base_ids[base_at[*slot]].clone();
        }
    }
    let ours_left: Vec<usize> = ours_match
        .iter()
        .enumerate()
        .filter(|(_, slot)| slot.is_none())
        .map(|(pos, _)| pos)
        .collect();
    let theirs_left: Vec<usize> = theirs_match
        .iter()
        .enumerate()
        .filter(|(_, slot)| slot.is_none())
        .map(|(pos, _)| pos)
        .collect();
    let ours_left_texts: Vec<String> = ours_left
        .iter()
        .map(|&pos| ours_texts[pos].clone())
        .collect();
    let theirs_left_texts: Vec<String> = theirs_left
        .iter()
        .map(|&pos| theirs_texts[pos].clone())
        .collect();
    let mut ours_taken = vec![false; ours_left.len()];
    let mut theirs_taken = vec![false; theirs_left.len()];
    for (shared, (ours_pos, theirs_pos)) in
        lcs_index_pairs_biased(&ours_left_texts, &theirs_left_texts, bias)
            .into_iter()
            .enumerate()
    {
        let id = if base_at.is_empty() && shared == 0 {
            primary.to_string()
        } else {
            format!("{primary}:repeat:{shared}")
        };
        ours_ids[ours_at[ours_left[ours_pos]]] = id.clone();
        theirs_ids[theirs_at[theirs_left[theirs_pos]]] = id;
        ours_taken[ours_pos] = true;
        theirs_taken[theirs_pos] = true;
    }
    let mut ours_only = 0usize;
    for (pos, taken) in ours_taken.iter().enumerate() {
        if !*taken {
            ours_ids[ours_at[ours_left[pos]]] = format!("{primary}:repeat:{}", 1000 + ours_only);
            ours_only += 1;
        }
    }
    let mut theirs_only = 0usize;
    for (pos, taken) in theirs_taken.iter().enumerate() {
        if !*taken {
            theirs_ids[theirs_at[theirs_left[pos]]] =
                format!("{primary}:repeat:{}", 2000 + theirs_only);
            theirs_only += 1;
        }
    }
}

fn rewrite_occurrence(
    occ: &ComponentOccurrence,
    ids: &[String],
    skip: &std::collections::HashSet<usize>,
) -> ComponentOccurrence {
    let items = occ
        .items
        .iter()
        .enumerate()
        .filter(|(index, _)| !skip.contains(index))
        .map(|(index, (key, value))| {
            if node_key_identity(key) == ids[index] {
                (key.clone(), value.clone())
            } else {
                (format!("{}:{index}", ids[index]), value.clone())
            }
        })
        .collect();
    ComponentOccurrence {
        component: occ.component.clone(),
        occurrence: occ.occurrence,
        items,
    }
}

/// `#e107moved`: each row's instruction text prefixed with the identity of the
/// row it hangs under (the nearest earlier row with less indentation; none for
/// a top-level row). The parent's key ignores strikes and lifecycle markers, so
/// a parent struck on one side keeps the scope of its children.
fn repeat_scopes(occ: &ComponentOccurrence, texts: &[String]) -> Vec<String> {
    let preamble = format!("{}:{}:preamble", occ.component, occ.occurrence);
    let mut open: Vec<(usize, String)> = Vec::new();
    occ.items
        .iter()
        .zip(texts)
        .map(|((key, value), text)| {
            let identity = node_key_identity(key);
            if identity == preamble {
                return format!("\u{1f}{text}");
            }
            let indent = value.len() - value.trim_start_matches([' ', '\t']).len();
            while open.last().is_some_and(|(parent, _)| *parent >= indent) {
                open.pop();
            }
            let scope = open.last().map_or("", |(_, parent)| parent.as_str());
            let scoped = format!("{scope}\u{1f}{text}");
            open.push((indent, repeat_disambiguator_primary(identity).to_string()));
            scoped
        })
        .collect()
}

/// Give operator repeats a base-relative identity. A row inserted ahead keeps
/// a fresh id; rows whose instruction text already existed keep the base row's
/// id, so a strike on the original row does not slide onto the new one.
fn align_operator_repeats(
    base: &ComponentOccurrence,
    ours: &ComponentOccurrence,
    theirs: &ComponentOccurrence,
    bias: RepeatBias,
    theirs_pins: Option<&[Option<usize>]>,
) -> (
    ComponentOccurrence,
    ComponentOccurrence,
    ComponentOccurrence,
    std::collections::HashSet<String>,
) {
    let mut base_ids: Vec<String> = base
        .items
        .iter()
        .map(|(key, _)| node_key_identity(key).to_string())
        .collect();
    let mut ours_ids: Vec<String> = ours
        .items
        .iter()
        .map(|(key, _)| node_key_identity(key).to_string())
        .collect();
    let mut theirs_ids: Vec<String> = theirs
        .items
        .iter()
        .map(|(key, _)| node_key_identity(key).to_string())
        .collect();
    let base_text: Vec<String> = base
        .items
        .iter()
        .map(|(_, value)| crate::crdt::queue_instruction_text(value))
        .collect();
    let ours_text: Vec<String> = ours
        .items
        .iter()
        .map(|(_, value)| crate::crdt::queue_instruction_text(value))
        .collect();
    let theirs_text: Vec<String> = theirs
        .items
        .iter()
        .map(|(_, value)| crate::crdt::queue_instruction_text(value))
        .collect();

    // Admission can concurrently promote a free-text row to a durable q-id.
    // Match that projection back to its unique base row before repeat
    // disambiguation, so the pre-id and id-bearing cuts stay one cell and the
    // live/operator child position remains authoritative.
    // `#composefault` root: the alias is a cell identity, so it carries the
    // `component:occurrence:` prefix every node key identity carries. Without
    // it no alias ever equals a base identity, and an admitted row re-keyed
    // from `txt:` to `id:` reads as a delete plus an insert.
    let promotion_aliases = |occ: &ComponentOccurrence| {
        occ.items
            .iter()
            .map(|(key, value)| {
                crate::crdt::generated_id_promotion_alias(value)
                    .map(|alias| format!("{}:{}:{alias}", occ.component, occ.occurrence))
                    .unwrap_or_else(|| node_key_identity(key).to_string())
            })
            .collect::<Vec<_>>()
    };
    let base_aliases = promotion_aliases(base);
    let ours_aliases = promotion_aliases(ours);
    let theirs_aliases = promotion_aliases(theirs);
    // `#composefault` root: re-key a promoted row onto its base row only while the
    // other side still holds that base row, so the two are one cell. When the
    // other side deleted (or reworded) the base row, the promoted row stays
    // its own cell: the admitted id is never lost to that delete, and the
    // steering alignment below decides any rewording.
    let ours_held = ours_aliases
        .iter()
        .cloned()
        .collect::<std::collections::HashSet<_>>();
    let theirs_held = theirs_aliases
        .iter()
        .cloned()
        .collect::<std::collections::HashSet<_>>();
    let align_to_base = |side: &ComponentOccurrence,
                         side_ids: &mut [String],
                         side_aliases: &[String],
                         other_held: &std::collections::HashSet<String>| {
        let mut base_counts = std::collections::HashMap::<&str, usize>::new();
        let mut side_counts = std::collections::HashMap::<&str, usize>::new();
        for alias in &base_aliases {
            *base_counts.entry(alias).or_default() += 1;
        }
        for alias in side_aliases {
            *side_counts.entry(alias).or_default() += 1;
        }
        for (index, alias) in side_aliases.iter().enumerate() {
            if base_counts.get(alias.as_str()) != Some(&1)
                || side_counts.get(alias.as_str()) != Some(&1)
            {
                continue;
            }
            if !other_held.contains(alias) {
                continue;
            }
            let base_index = base_aliases
                .iter()
                .position(|base_alias| base_alias == alias)
                .expect("unique base promotion alias exists");
            let promotion_changed_key = side_ids[index] != base_ids[base_index]
                && (crate::crdt::generated_id_promotion_alias(&side.items[index].1).is_some()
                    || crate::crdt::generated_id_promotion_alias(&base.items[base_index].1)
                        .is_some());
            if promotion_changed_key {
                side_ids[index] = base_ids[base_index].clone();
            }
        }
    };
    align_to_base(ours, &mut ours_ids, &ours_aliases, &theirs_held);
    align_to_base(theirs, &mut theirs_ids, &theirs_aliases, &ours_held);

    // A live editor may continue typing after admission has projected a q-id
    // onto the same row. Align only a unique one-to-one progressive revision.
    // An unsettled mid-word or whitespace prefix of another live candidate is
    // that continuation, not a second row (GH #465). Ambiguous siblings that
    // are not a prefix pair stay distinct operator-authored work.
    let base_id_set = base_ids
        .iter()
        .map(String::as_str)
        .collect::<std::collections::HashSet<_>>();
    let ours_id_set = ours_ids
        .iter()
        .map(String::as_str)
        .collect::<std::collections::HashSet<_>>();
    let theirs_id_set = theirs_ids
        .iter()
        .map(String::as_str)
        .collect::<std::collections::HashSet<_>>();
    let shared_anchors = ours_id_set
        .intersection(&theirs_id_set)
        .copied()
        .filter(|id| !id.contains(":txt:") || base_id_set.contains(id))
        .collect::<std::collections::HashSet<_>>();
    let anchor_gap = |ids: &[String], index: usize| {
        let before = ids[..index]
            .iter()
            .rev()
            .find(|id| shared_anchors.contains(id.as_str()))
            .cloned();
        let after = ids[index + 1..]
            .iter()
            .find(|id| shared_anchors.contains(id.as_str()))
            .cloned();
        (before, after)
    };
    let mut progressive_candidates = Vec::new();
    let base_works = base
        .items
        .iter()
        .map(|(_, text)| crate::crdt::admitted_queue_work(text))
        .collect::<Vec<_>>();
    for (ours_index, (_, promoted)) in ours.items.iter().enumerate() {
        if crate::crdt::generated_id_promotion_alias(promoted).is_none() {
            continue;
        }
        let ours_gap = anchor_gap(&ours_ids, ours_index);
        let matches = theirs
            .items
            .iter()
            .enumerate()
            .filter(|(theirs_index, (_, live))| {
                anchor_gap(&theirs_ids, *theirs_index) == ours_gap
                    && crate::crdt::generated_id_progressive_revision(promoted, live)
            })
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        let Some(theirs_index) = crate::crdt::sole_unsettled_prefix_continuation(
            &matches,
            |index| crate::crdt::admitted_queue_work(&theirs.items[index].1),
            &base_works,
        ) else {
            continue;
        };
        progressive_candidates.push((ours_index, theirs_index));
    }
    let mut live_counts = std::collections::HashMap::<usize, usize>::new();
    for (_, theirs_index) in &progressive_candidates {
        *live_counts.entry(*theirs_index).or_default() += 1;
    }
    let mut progressive_promotion_keys = std::collections::HashSet::new();
    for (ours_index, theirs_index) in progressive_candidates {
        if live_counts.get(&theirs_index) != Some(&1) {
            continue;
        }
        let key = ours_ids[ours_index].clone();
        theirs_ids[theirs_index] = key.clone();
        progressive_promotion_keys.insert(key);
    }
    // `#editsteer`: a mid-clause reword of the admitted row is the same
    // occurrence. A copy the operator's cut does not have is not reinserted.
    let mut drop_ours = std::collections::HashSet::new();
    if ours.component == "queue" {
        let rows = |ids: &[String], items: &[(NodeKey, ItemValue)]| {
            ids.iter()
                .zip(items.iter())
                .map(|(id, (_, text))| (id.clone(), text.clone()))
                .collect::<Vec<_>>()
        };
        let steering = crate::crdt::admission_steering_plan(
            &rows(&base_ids, &base.items),
            &rows(&ours_ids, &ours.items),
            &rows(&theirs_ids, &theirs.items),
        );
        for (theirs_index, key) in steering.align_theirs {
            theirs_ids[theirs_index] = key.clone();
            progressive_promotion_keys.insert(key);
        }
        drop_ours.extend(steering.drop_ours);
    }
    let mut primaries = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for id in base_ids
        .iter()
        .chain(ours_ids.iter())
        .chain(theirs_ids.iter())
    {
        let primary = repeat_disambiguator_primary(id).to_string();
        if seen.insert(primary.clone()) {
            primaries.push(primary);
        }
    }
    // Every row's signature is its key primary plus its
    // parent-scoped instruction text ([`repeat_scopes`]), so the whole-component
    // alignment matches a row only to the same row under the same parent.
    let signatures = |occ: &ComponentOccurrence, ids: &[String], texts: &[String]| {
        repeat_scopes(occ, texts)
            .into_iter()
            .zip(ids)
            .map(|(scoped, id)| format!("{}\u{1e}{scoped}", repeat_disambiguator_primary(id)))
            .collect::<Vec<_>>()
    };
    let base_sig = signatures(base, &base_ids, &base_text);
    let ours_positional = positional_matches(
        &signatures(ours, &ours_ids, &ours_text),
        &base_sig,
        bias,
        None,
    );
    let theirs_positional = positional_matches(
        &signatures(theirs, &theirs_ids, &theirs_text),
        &base_sig,
        bias,
        theirs_pins,
    );
    let base_rows = RepeatRows {
        text: &base_text,
        positional: None,
    };
    let ours_rows = RepeatRows {
        text: &ours_text,
        positional: Some(&ours_positional),
    };
    let theirs_rows = RepeatRows {
        text: &theirs_text,
        positional: Some(&theirs_positional),
    };
    for primary in &primaries {
        align_repeat_primary(
            primary,
            bias,
            &mut base_ids,
            &base_rows,
            &mut ours_ids,
            &ours_rows,
            &mut theirs_ids,
            &theirs_rows,
        );
    }
    (
        rewrite_occurrence(base, &base_ids, &std::collections::HashSet::new()),
        rewrite_occurrence(ours, &ours_ids, &drop_ours),
        rewrite_occurrence(theirs, &theirs_ids, &std::collections::HashSet::new()),
        progressive_promotion_keys,
    )
}

/// The minimal per-item op set between two revisions of one component
/// occurrence. Pure groundwork: a structural edit becomes minimal per-item ops
/// (the per-cell-merge enabler), not a whole-component replace.
fn diff_occurrence(old: &ComponentOccurrence, new: &ComponentOccurrence) -> ComponentDiff {
    let aligned = if old.component == "exchange" || new.component == "exchange" {
        None
    } else {
        Some(align_operator_repeats(
            old,
            new,
            new,
            RepeatBias::Late,
            None,
        ))
    };
    let (old, new) = match &aligned {
        Some((old, new, _, _)) => (old, new),
        None => (old, new),
    };
    let ops = reconcile(&old.keyed_for_diff(), &new.keyed_for_diff());
    ComponentDiff {
        component: new.component.clone(),
        occurrence: new.occurrence,
        ops,
    }
}

/// Diff two document revisions into per-component minimal op sets.
///
/// Matches component occurrences by `(component, occurrence)`. A component that
/// exists in only one revision yields a diff that inserts / removes its items.
/// Crucially, ops are **scoped per component occurrence**: an edit in component
/// A produces no ops for component B (no cross-cell splice). Components with no
/// item-level change are omitted (use the full vector if you need empties).
pub fn diff_document(old_doc: &str, new_doc: &str) -> Vec<ComponentDiff> {
    let old = project_document(old_doc);
    let new = project_document(new_doc);

    let mut old_by_key: std::collections::HashMap<(String, usize), &ComponentOccurrence> =
        std::collections::HashMap::new();
    for occ in &old {
        old_by_key.insert((occ.component.clone(), occ.occurrence), occ);
    }
    let mut new_keys: std::collections::HashSet<(String, usize)> = std::collections::HashSet::new();

    let mut diffs = Vec::new();

    // Components present in `new` (matched or inserted).
    for occ in &new {
        new_keys.insert((occ.component.clone(), occ.occurrence));
        let diff = match old_by_key.get(&(occ.component.clone(), occ.occurrence)) {
            Some(old_occ) => diff_occurrence(old_occ, occ),
            None => {
                // Wholly new occurrence → insert every item.
                let empty = ComponentOccurrence {
                    component: occ.component.clone(),
                    occurrence: occ.occurrence,
                    items: Vec::new(),
                };
                diff_occurrence(&empty, occ)
            }
        };
        if !diff.is_empty() {
            diffs.push(diff);
        }
    }

    // Components present only in `old` → remove every item.
    for occ in &old {
        if !new_keys.contains(&(occ.component.clone(), occ.occurrence)) {
            let empty = ComponentOccurrence {
                component: occ.component.clone(),
                occurrence: occ.occurrence,
                items: Vec::new(),
            };
            let diff = diff_occurrence(occ, &empty);
            if !diff.is_empty() {
                diffs.push(diff);
            }
        }
    }

    diffs
}

// ---------------------------------------------------------------------------
// Phase 2 (`#qcellmerge1` cutover): 3-way per-cell merge.
//
// `crdt::merge` is a *3-way* merge: `merge(base, ours, theirs)`. The 2-way
// `diff_document` above projects/diffs two revisions; the cutover composes TWO
// keyed diffs (base→ours and base→theirs) per component occurrence into one
// merged item list, surfacing a real conflict when the SAME item is updated to
// different text on both sides (`#qnodemerge5`: never fabricate a blend).
// ---------------------------------------------------------------------------

/// What kind of same-item-both-sides divergence produced a [`CellConflict`].
///
/// Only a [`ConflictKind::Content`] divergence is a *genuine* conflict — two
/// sides edited the SAME item to different text at the SAME lawful lifecycle
/// level (both `Live`, or both `Struck`), so neither side's intent subsumes the
/// other and a deterministic [`ConflictPolicy`] must pick a winner. A
/// strike-vs-unstrike is NOT a conflict (it is a lawful `Live < Struck`
/// lifecycle join, struck wins) and is never recorded here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConflictKind {
    /// Both sides at the same lifecycle level edited the item to different text.
    #[default]
    Content,
}

/// A surfaced 3-way conflict: the same keyed item was updated to different text
/// on both sides at the SAME lawful lifecycle level. The merge applies a
/// deterministic policy (ours-wins, see [`ConflictPolicy`]) and records the
/// conflict here so callers never silently lose the losing side.
///
/// Lifecycle joins (a strike vs. a stale un-strike) are *not* conflicts — they
/// resolve deterministically to the struck side (`Live < Struck`) and are
/// excluded from this list. Only genuine same-level content disagreements count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CellConflict {
    /// Component name (`queue`, `exchange`, …) the conflict occurred in.
    pub component: String,
    /// 0-based occurrence index of that component.
    pub occurrence: usize,
    /// Reorder-stable item identity (`component:occurrence:item-id`).
    pub identity: String,
    /// The kind of divergence (currently always [`ConflictKind::Content`]; a
    /// lifecycle join is never recorded as a conflict).
    pub kind: ConflictKind,
    /// The value chosen by the merge policy (kept in `merged_text`).
    pub chosen: ItemValue,
    /// `ours` side's value (the agent / committed-snapshot side).
    pub ours: ItemValue,
    /// `theirs` side's value (the live editor / disk side).
    pub theirs: ItemValue,
}

/// How a same-item-both-sides conflict is resolved deterministically. Recorded
/// in the outcome regardless; the chosen value lands in `merged_text`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConflictPolicy {
    /// Keep `ours` (the agent / committed-snapshot side). Default — mirrors the
    /// `exchange` committed-history spine in `reconcile_component_body`.
    #[default]
    OursWins,
    /// Keep `theirs` (the live editor / disk side).
    TheirsWins,
}

/// Per-component **authorship** conflict policy (#provauth1/#provauth4 — operator
/// provenance authority). When the same keyed cell was edited on both sides, the
/// *owner* of that component wins, deterministically and cleanly — no in-band
/// conflict marker.
///
/// - **Agent-owned** components (`exchange`, `status`, `recap`, `log`) → [`OursWins`]:
///   the binary authors the response/status/log spine, so the committed (ours)
///   side is authoritative there (mirrors the `exchange` history spine and the
///   `#pcwcwarn` "agent owns exchange" reconcile rule).
/// - **Operator-owned** components (`queue`, `backlog`, `review`, `done`,
///   `icebox`, and any other) → [`TheirsWins`]: the operator edits these in the
///   live editor, so their edit is authoritative and must never be reset or
///   surfaced as a suspicious conflict ("all operator actions should never be
///   reset or treated as suspicious"). This is what makes the operator the
///   authority over their own cells instead of ours-wins + a `<<<<<<<` marker.
///
/// [`OursWins`]: ConflictPolicy::OursWins
/// [`TheirsWins`]: ConflictPolicy::TheirsWins
pub fn component_conflict_policy(component: &str) -> ConflictPolicy {
    match component {
        "exchange" | "status" | "recap" | "log" => ConflictPolicy::OursWins,
        _ => ConflictPolicy::TheirsWins,
    }
}

/// Outcome of a 3-way per-cell merge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CellMergeOutcome {
    /// The merged document text. When `fell_back` is true this is empty and the
    /// caller must run the legacy whole-doc / `merge_by_component` path instead.
    pub merged_text: String,
    /// Real conflicts surfaced (never silently dropped). Empty for a clean merge.
    pub conflicts: Vec<CellConflict>,
    /// True when the per-cell merge declined (structural divergence, duplicate
    /// keys, unsplittable framing). The caller falls back; `merged_text` is empty.
    pub fell_back: bool,
}

impl CellMergeOutcome {
    fn fallback() -> Self {
        CellMergeOutcome {
            merged_text: String::new(),
            conflicts: Vec::new(),
            fell_back: true,
        }
    }
}

/// One top-level node of a document: an interstitial text slot or a component
/// occurrence (framing + projected keyed items).
enum DocNode {
    Interstitial(String),
    Component {
        framing: ComponentFraming,
        occurrence: ComponentOccurrence,
    },
}

/// A component occurrence's exact open/close marker slices, so a merged body can
/// be reframed losslessly (`open + merged_body + close`).
struct ComponentFraming {
    open: String,
    close: String,
}

fn render_occurrence(framing: &ComponentFraming, occurrence: &ComponentOccurrence) -> String {
    let body_len: usize = occurrence.items.iter().map(|(_, value)| value.len()).sum();
    let mut rendered = String::with_capacity(framing.open.len() + body_len + framing.close.len());
    rendered.push_str(&framing.open);
    for (_, value) in &occurrence.items {
        rendered.push_str(value);
    }
    rendered.push_str(&framing.close);
    rendered
}

/// Parse a document into ordered top-level [`DocNode`]s: interstitials around
/// each top-level component, with each component projected into keyed items.
/// `None` on a parse error (caller falls back).
fn parse_doc_nodes(doc: &str) -> Option<Vec<DocNode>> {
    let comps = element::parse(doc).ok()?;
    // Top-level components only (mirror `crdt::segment_into_nodes`).
    let mut top: Vec<&Component> = comps
        .iter()
        .filter(|c| {
            !comps.iter().any(|o| {
                !std::ptr::eq(o, *c) && o.open_start <= c.open_start && c.close_end <= o.close_end
            })
        })
        .collect();
    top.sort_by_key(|c| c.open_start);

    let mut occurrence_counts: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    let mut nodes = Vec::with_capacity(top.len() * 2 + 1);
    let mut cursor = 0usize;
    for c in top {
        nodes.push(DocNode::Interstitial(doc[cursor..c.open_start].to_string()));
        let occ_idx = occurrence_counts.entry(c.name.clone()).or_insert(0);
        let occurrence = *occ_idx;
        *occ_idx += 1;
        let framing = ComponentFraming {
            open: doc[c.open_start..c.open_end].to_string(),
            close: doc[c.close_start..c.close_end].to_string(),
        };
        nodes.push(DocNode::Component {
            framing,
            occurrence: project_component(doc, c, occurrence),
        });
        cursor = c.close_end;
    }
    nodes.push(DocNode::Interstitial(doc[cursor..].to_string()));
    Some(nodes)
}

/// Reconcile one component marker line operator-authoritatively (`#qmarkerauth`).
///
/// The marker (`<!-- agent:name attrs -->` / `<!-- /agent:name -->`) is
/// operator-authored configuration (priority / preset / `go` / activation / custom
/// attributes), so `theirs` (the live editor / disk side) wins over `ours` (the
/// agent / snapshot side) whenever the operator changed it; an agent-side change is
/// honored only when the operator left the marker at base. With no base, `theirs`
/// (operator) is authoritative. The marker analogue of the field-wise frontmatter
/// merge (`#fmreset`): an operator marker edit is never reverted by the merge path.
fn reconcile_marker_operator_authoritative<'a>(
    base: Option<&str>,
    ours: &'a str,
    theirs: &'a str,
) -> &'a str {
    if ours == theirs {
        return ours;
    }
    match base {
        Some(b) if theirs != b => theirs,
        Some(_) => ours,
        None => theirs,
    }
}

/// The ordered component-name sequence of a node list (for structural pairing).
fn component_name_sequence(nodes: &[DocNode]) -> Vec<&str> {
    nodes
        .iter()
        .filter_map(|n| match n {
            DocNode::Component { occurrence, .. } => Some(occurrence.component.as_str()),
            DocNode::Interstitial(_) => None,
        })
        .collect()
}

/// True for an item-structured component occurrence whose keys are unique. The
/// whole-body fallback occurrence (single `…:body` item) is treated as
/// item-structured too — its single keyed item still composes cleanly.
fn keys_unique(occ: &ComponentOccurrence) -> bool {
    let mut seen = std::collections::HashSet::new();
    occ.items
        .iter()
        .all(|(k, _)| seen.insert(node_key_identity(k).to_string()))
}

/// The result of composing one occurrence: the merged ordered `(identity,
/// value)` item list plus any conflicts surfaced.
type ComposedOccurrence = (Vec<(String, ItemValue)>, Vec<CellConflict>);

/// Compose the base→ours and base→theirs keyed item lists for one component
/// occurrence into a merged ordered `(identity, value)` list, recording any
/// same-item-both-sides conflicts.
///
/// Ordering policy mirrors `reconcile_component_body`: list components
/// (`queue`/`backlog`/`review`/`done`) use `theirs` (the live/operator side) as
/// the order spine; `exchange` uses `ours` (append-only committed history) as
/// the spine. Items present on only one side weave in after their nearest placed
/// predecessor.
fn list_item_id_from_node_key(key: &str) -> &str {
    let identity = repeat_disambiguator_primary(node_key_identity(key));
    let Some((_, rest)) = identity.split_once(':') else {
        return identity;
    };
    rest.split_once(':')
        .map(|(_, item_id)| item_id)
        .unwrap_or(rest)
}

/// `#claimtypingprefix`: drop a strict prefix fragment, and extra copies of the
/// row it continues, before repeat alignment gives those copies stable ids.
fn collapse_queue_typing_copies(
    base: &ComponentOccurrence,
    ours: &ComponentOccurrence,
    theirs: &ComponentOccurrence,
) -> (
    ComponentOccurrence,
    ComponentOccurrence,
    ComponentOccurrence,
) {
    let free = |occ: &ComponentOccurrence| {
        occ.items
            .iter()
            .map(|(key, text)| {
                crate::crdt::free_text_instruction(list_item_id_from_node_key(key), text)
            })
            .collect::<Vec<_>>()
    };
    let marked = |occ: &ComponentOccurrence| {
        occ.items
            .iter()
            .map(|(_, text)| crate::crdt::line_carries_attempt_projection(text))
            .collect::<Vec<_>>()
    };
    let base_free = free(base);
    let ours_free = free(ours);
    let theirs_free = free(theirs);
    let ours_marked = marked(ours);
    let theirs_marked = marked(theirs);
    let projection = |occ: &ComponentOccurrence, marked: &[bool]| {
        occ.items
            .iter()
            .enumerate()
            .map(|(index, (_, text))| {
                marked
                    .get(index)
                    .copied()
                    .unwrap_or(false)
                    .then(|| crate::crdt::attempt_projection_tokens(text))
                    .flatten()
            })
            .collect::<Vec<_>>()
    };
    let ours_projection = projection(ours, &ours_marked);
    let theirs_projection = projection(theirs, &theirs_marked);
    let (ours_keep, theirs_keep) = crate::crdt::typing_fragment_keep_masks(
        &base_free,
        &ours_free,
        &theirs_free,
        &ours_marked,
        &theirs_marked,
    );
    let (dropped_marked, surviving) = crate::crdt::typing_projection_state(
        &ours_free,
        &theirs_free,
        &ours_keep,
        &theirs_keep,
        &ours_projection,
        &theirs_projection,
    );
    let ours_paint = crate::crdt::continuation_paints(
        &ours_free,
        &ours_keep,
        &ours_marked,
        &dropped_marked,
        &surviving,
    );
    let theirs_paint = crate::crdt::continuation_paints(
        &theirs_free,
        &theirs_keep,
        &theirs_marked,
        &dropped_marked,
        &surviving,
    );
    let filter = |occ: &ComponentOccurrence, keep: &[bool], paint: &[Option<String>]| {
        let items = occ
            .items
            .iter()
            .enumerate()
            .filter(|(index, _)| keep.get(*index).copied().unwrap_or(true))
            .map(|(index, (key, text))| {
                let painted = match paint.get(index).and_then(Option::as_ref) {
                    Some(projection) => crate::crdt::paint_attempt_projection(text, projection),
                    None => text.clone(),
                };
                (key.clone(), painted)
            })
            .collect();
        ComponentOccurrence {
            component: occ.component.clone(),
            occurrence: occ.occurrence,
            items,
        }
    };
    (
        base.clone(),
        filter(ours, &ours_keep, &ours_paint),
        filter(theirs, &theirs_keep, &theirs_paint),
    )
}

fn compose_occurrence(
    base: &ComponentOccurrence,
    ours: &ComponentOccurrence,
    theirs: &ComponentOccurrence,
    policy: ConflictPolicy,
    retain_operator_items: bool,
    theirs_pins: Option<&[Option<usize>]>,
) -> Option<ComposedOccurrence> {
    let collapsed =
        (ours.component == "queue").then(|| collapse_queue_typing_copies(base, ours, theirs));
    let base = collapsed.as_ref().map(|(base, _, _)| base).unwrap_or(base);
    let ours = collapsed.as_ref().map(|(_, ours, _)| ours).unwrap_or(ours);
    // Pins index the projected theirs rows; a collapsed copy shifts them.
    let theirs_pins = theirs_pins.filter(|pins| {
        collapsed
            .as_ref()
            .is_none_or(|(_, _, collapsed)| collapsed.items.len() == pins.len())
    });
    let theirs = collapsed
        .as_ref()
        .map(|(_, _, theirs)| theirs)
        .unwrap_or(theirs);
    if ours.component == "exchange" {
        return compose_aligned(
            base,
            ours,
            theirs,
            &std::collections::HashSet::new(),
            policy,
            retain_operator_items,
        );
    }
    let late = align_operator_repeats(base, ours, theirs, RepeatBias::Late, theirs_pins);
    let early = align_operator_repeats(base, ours, theirs, RepeatBias::Early, theirs_pins);
    let compose = |(base, ours, theirs, progressive): &(
        ComponentOccurrence,
        ComponentOccurrence,
        ComponentOccurrence,
        std::collections::HashSet<String>,
    )| {
        compose_aligned(
            base,
            ours,
            theirs,
            progressive,
            policy,
            retain_operator_items,
        )
    };
    if late == early {
        return compose(&late);
    }
    // Byte-identical copies whose place does not settle which
    // base row each one is (a side added or removed a copy and no op says
    // which). When both readings merge to the same rows the choice is moot.
    // Otherwise a reading in which the two sides changed different rows (the
    // operator deleted the copy the agent did not strike) is the one that
    // keeps both changes; take it when it is the only one. With no such
    // single reading, a strike or edit would land on a copy the merge only
    // guessed at: refuse the keyed cut instead of editing the wrong row.
    let composed = compose(&late)?;
    let other = compose(&early)?;
    let rows = |composed: &ComposedOccurrence| {
        composed
            .0
            .iter()
            .map(|(_, value)| value.clone())
            .collect::<Vec<_>>()
    };
    if rows(&composed) == rows(&other) {
        return Some(composed);
    }
    match (sides_touch_one_row(&late), sides_touch_one_row(&early)) {
        (false, true) => Some(composed),
        (true, false) => Some(other),
        _ => {
            eprintln!(
                "[cell_merge] refusing keyed cut of {}:{}: identical sibling rows are ambiguous",
                ours.component, ours.occurrence
            );
            None
        }
    }
}

/// True when ours and theirs each removed or updated the same base row.
fn sides_touch_one_row(
    (base, ours, theirs, _): &(
        ComponentOccurrence,
        ComponentOccurrence,
        ComponentOccurrence,
        std::collections::HashSet<String>,
    ),
) -> bool {
    let touched = |side: &ComponentOccurrence| {
        let ops = reconcile(&base.keyed_for_diff(), &side.keyed_for_diff());
        let mut keys = removed_keys(&ops);
        keys.extend(updated_keys(&ops));
        keys
    };
    !touched(ours).is_disjoint(&touched(theirs))
}

fn compose_aligned(
    base: &ComponentOccurrence,
    ours: &ComponentOccurrence,
    theirs: &ComponentOccurrence,
    progressive_promotion_keys: &std::collections::HashSet<String>,
    policy: ConflictPolicy,
    retain_operator_items: bool,
) -> Option<ComposedOccurrence> {
    // The two keyed op sets the cutover composes: base→ours and base→theirs,
    // each via the lazily LIS keyed `reconcile`. From each we read which item
    // identities that side *touched* (Insert/Update/Move) and which it *removed*.
    // The per-key resolution below composes the two op streams: an identity
    // touched on one side but not the other takes that side; an identity updated
    // on BOTH sides to different text is a real conflict; an identity removed by
    // the authoritative owner is dropped even if the other side updated it.
    // Clean one-sided removes keep the legacy behavior otherwise.
    let base_to_ours = reconcile(&base.keyed_for_diff(), &ours.keyed_for_diff());
    let base_to_theirs = reconcile(&base.keyed_for_diff(), &theirs.keyed_for_diff());
    let ours_removed = removed_keys(&base_to_ours);
    let theirs_removed = removed_keys(&base_to_theirs);
    let ours_updated = updated_keys(&base_to_ours);
    let theirs_updated = updated_keys(&base_to_theirs);

    // Reorder-stable identity → value, for each side.
    let to_map = |occ: &ComponentOccurrence| -> std::collections::HashMap<String, ItemValue> {
        occ.items
            .iter()
            .map(|(k, v)| (node_key_identity(k).to_string(), v.clone()))
            .collect()
    };
    let base_map = to_map(base);
    let ours_map = to_map(ours);
    let theirs_map = to_map(theirs);

    let ours_rows = ours
        .items
        .iter()
        .map(|(key, value)| (node_key_identity(key), value.as_str()))
        .collect::<Vec<_>>();
    let theirs_rows = theirs
        .items
        .iter()
        .map(|(key, value)| (node_key_identity(key), value.as_str()))
        .collect::<Vec<_>>();
    let ours_parents_required = if ours.component == "queue" {
        crate::crdt::queue_parent_anchors_for_surviving_descendants(&ours_rows, &theirs_rows)
    } else {
        Default::default()
    };
    let theirs_parents_required = if ours.component == "queue" {
        crate::crdt::queue_parent_anchors_for_surviving_descendants(&theirs_rows, &ours_rows)
    } else {
        Default::default()
    };

    let identity_seq = |occ: &ComponentOccurrence| -> Vec<String> {
        occ.items
            .iter()
            .map(|(k, _)| node_key_identity(k).to_string())
            .collect()
    };

    let is_exchange = ours.component == "exchange";
    // `#queuestatemachine2`/`#qheadresidue`: list components (queue/backlog/
    // review/done) carry per-item strike lifecycle, so a matched-but-different
    // item is first routed through the `Live < Struck` join (anti-resurrection),
    // mirroring `crdt::reconcile_list_item_lifecycle`. A struck side beats a stale
    // un-strike from the persisted base/agent side regardless of the ours/theirs
    // content policy. `exchange` blocks are not strike-bearing and keep the
    // content-policy path.
    let lifecycle_governed = is_list_component(&ours.component);
    let ours_generated_parents = if ours.component == "queue" {
        crate::crdt::generated_response_parent_keys_for_rows(&ours_rows)
    } else {
        Default::default()
    };
    let theirs_generated_parents = if ours.component == "queue" {
        crate::crdt::generated_response_parent_keys_for_rows(&theirs_rows)
    } else {
        Default::default()
    };
    // Order spine: theirs (live) for list components, ours (history) for exchange.
    let order = if is_exchange {
        weave_order(&identity_seq(ours), &identity_seq(theirs))
    } else {
        let theirs_order = theirs
            .items
            .iter()
            .map(|(key, value)| (node_key_identity(key), value.as_str()))
            .collect::<Vec<_>>();
        let ours_order = ours
            .items
            .iter()
            .map(|(key, value)| (node_key_identity(key), value.as_str()))
            .collect::<Vec<_>>();
        crate::crdt::order_list_children(&theirs_order, &ours_order)
    };

    let mut merged: Vec<(String, ItemValue)> = Vec::with_capacity(order.len());
    let mut merged_keys = std::collections::HashSet::new();
    let mut conflicts = Vec::new();
    for id in &order {
        let in_b = base_map.contains_key(id);
        let in_o = ours_map.get(id);
        let in_t = theirs_map.get(id);
        let resolved: Option<ItemValue> = match (in_o, in_t) {
            (Some(o), Some(t)) => {
                if o == t {
                    Some(o.clone())
                } else if ours.component == "queue"
                    && progressive_promotion_keys.contains(id)
                    // `#composefault` root: the live row is a progressive revision
                    // only when the operator revised it. An untouched base row
                    // carries no operator text to keep over the admission.
                    && base_map.get(id) != Some(t)
                {
                    Some(crate::crdt::project_generated_id_onto_live(o, t))
                } else if ours.component == "queue"
                    && base_map.get(id).is_some_and(|base| {
                        crate::crdt::queue_instruction_text(t)
                            != crate::crdt::queue_instruction_text(base)
                            && crate::crdt::queue_instruction_text(o)
                                == crate::crdt::queue_instruction_text(base)
                    })
                {
                    // A lifecycle receipt applies to one instruction revision.
                    // Preserve a newer operator revision before joining an old
                    // completion or replaying selection decoration onto it.
                    Some(t.clone())
                } else if lifecycle_governed
                    && let Some(rearmed) = crate::crdt::operator_rearm_override(
                        o,
                        t,
                        base_map.get(id).map(|b| b.as_str()),
                    )
                {
                    // `#unstrikelost`: an operator-op-proven un-strike re-arms the
                    // head; it is not a stale re-emit for the join below.
                    Some(rearmed)
                } else if lifecycle_governed {
                    // Lifecycle-aware join (`Live < Struck`). Classify each side's
                    // visible lifecycle and join: if exactly one side is at the
                    // joined (higher-ranked) level, that side's text governs — a
                    // struck side can never be resurrected by a stale un-strike,
                    // and this is NOT a conflict (lawful lifecycle progression).
                    let o_life = QueueItemLifecycle::classify(o);
                    let t_life = QueueItemLifecycle::classify(t);
                    let joined = o_life.join(t_life);
                    match (o_life == joined, t_life == joined) {
                        // Only ours is at the lawful level → ours' text governs.
                        (true, false) => Some(o.clone()),
                        // Only theirs is at the lawful level → theirs' text governs.
                        (false, true) => Some(t.clone()),
                        // Both at the same lifecycle level but text differs → fall
                        // through to the content-conflict resolution below.
                        _ => Some(resolve_content_divergence(
                            id,
                            o,
                            t,
                            in_b,
                            base_map.get(id),
                            &ours_updated,
                            &theirs_updated,
                            ours,
                            policy,
                            &mut conflicts,
                        )),
                    }
                } else {
                    // Non-lifecycle component (exchange): content policy only.
                    Some(resolve_content_divergence(
                        id,
                        o,
                        t,
                        in_b,
                        base_map.get(id),
                        &ours_updated,
                        &theirs_updated,
                        ours,
                        policy,
                        &mut conflicts,
                    ))
                }
            }
            // Present only in ours: ours kept/edited it, or theirs removed it.
            // For operator-owned components (`TheirsWins`), an operator delete
            // is authoritative even if the agent side concurrently updated or
            // struck the same item; otherwise the stale agent side resurrects a
            // queue line the operator explicitly removed. `exchange` remains
            // protected append-only history.
            (Some(o), None) => {
                if ours_parents_required.contains_key(id) {
                    Some(o.clone())
                } else {
                    let authoritative_theirs_delete =
                        policy == ConflictPolicy::TheirsWins || !ours_updated.contains(id);
                    // An ours-only `:repeat:` (or exchange `:duplicate:`) whose primary
                    // the operator still has is a replay copy, not a second operator row.
                    let replayed_duplicate_omitted_by_operator = policy
                        == ConflictPolicy::TheirsWins
                        && !in_b
                        && duplicate_primary_identity(id)
                            .is_some_and(|primary| theirs_map.contains_key(primary));
                    // The unsplittable agent body is one placeholder cell. Restoring
                    // the operator's list rows must not weave that placeholder back.
                    let agent_body_placeholder = retain_operator_items
                        && id
                            .rsplit_once(':')
                            .is_some_and(|(_, item_id)| item_id == "body")
                        && o.trim().is_empty();
                    if agent_body_placeholder
                        || (theirs_removed.contains(id)
                            && authoritative_theirs_delete
                            && !is_exchange)
                        || replayed_duplicate_omitted_by_operator
                    {
                        None
                    } else {
                        Some(o.clone())
                    }
                }
            }
            // Present only in theirs: symmetric.
            (None, Some(t)) => {
                if theirs_parents_required.contains_key(id) {
                    Some(t.clone())
                } else {
                    // `#keepqueueitems`: a byte-identical operator row, or the struck
                    // base under a stale unstrike, stays. GH #74 still drops a
                    // decoration-only re-key when this returns nothing.
                    let retained = retain_operator_items
                        .then(|| base_map.get(id))
                        .flatten()
                        .and_then(|base| {
                            crate::crdt::retained_queue_row_after_agent_omission(base, t)
                        });
                    if let Some(kept) = retained {
                        Some(kept.to_string())
                    } else {
                        // GH #74: a decoration-only theirs update (marker / strike, same
                        // instruction text) carries no operator content and cannot veto
                        // ours' delete — mirrors `crdt::reconcile_component_body`.
                        let theirs_update_is_decoration_only = lifecycle_governed
                            && base_map.get(id).is_some_and(|base| {
                                crate::crdt::queue_instruction_text(t)
                                    == crate::crdt::queue_instruction_text(base)
                            });
                        if ours_removed.contains(id)
                            && (!theirs_updated.contains(id) || theirs_update_is_decoration_only)
                            && !is_exchange
                        {
                            None
                        } else {
                            Some(t.clone())
                        }
                    }
                }
            }
            (None, None) => None,
        };
        if let Some(v) = resolved {
            // `#responsechildowner`: response metadata is an atomic child
            // projection of its owning queue row. A retained completion may
            // add the child while the operator-side cut deletes the owner;
            // honor that deletion without
            // promoting the generated child to an orphaned queue row.
            let generated_parent = ours_generated_parents
                .get(id)
                .or_else(|| theirs_generated_parents.get(id));
            if generated_parent.is_some_and(|parent| !merged_keys.contains(parent)) {
                continue;
            }
            merged.push((id.clone(), v));
            merged_keys.insert(id.clone());
        }
    }
    Some((merged, conflicts))
}

/// Resolve a same-item-both-sides text divergence that is NOT subsumed by a
/// lifecycle join (either a non-lifecycle component, or both sides at the same
/// lifecycle level). Records a genuine [`ConflictKind::Content`] conflict when
/// both sides changed the item vs base, applying the deterministic
/// [`ConflictPolicy`]. Returns the chosen value.
#[allow(clippy::too_many_arguments)]
fn resolve_content_divergence(
    id: &str,
    o: &ItemValue,
    t: &ItemValue,
    in_b: bool,
    base_value: Option<&ItemValue>,
    ours_updated: &std::collections::HashSet<String>,
    theirs_updated: &std::collections::HashSet<String>,
    occ: &ComponentOccurrence,
    policy: ConflictPolicy,
    conflicts: &mut Vec<CellConflict>,
) -> ItemValue {
    // Each side's change is read from its reconcile op set (Update/Insert).
    let o_changed = ours_updated.contains(id) || !in_b;
    let t_changed = theirs_updated.contains(id) || !in_b;
    match (o_changed, t_changed) {
        // Only ours changed → take ours.
        (true, false) => o.clone(),
        // Only theirs changed → take theirs.
        (false, true) => t.clone(),
        // Both changed to different text at the same lifecycle level. With the
        // opcapture sub-gate ON (the default), first attempt a real op-level
        // 3-way merge: if the two sides edited DISJOINT regions of the cell, that
        // converges cleanly with both edits preserved and is NOT a conflict. Only
        // a genuine same-region overlap falls through to policy. With opcapture
        // explicitly OFF (the legacy behavior), every both-changed cell is a REAL
        // content conflict resolved by the deterministic policy.
        (true, true) => {
            if occ.component == "queue"
                && let Some(kept) =
                    crate::crdt::projection_only_queue_line(o, t, base_value.map(String::as_str))
            {
                return kept.to_string();
            }
            if cell_merge_opcapture_enabled()
                && let Some(base) = base_value
                && let Some(merged) = op_level_merge(base, o, t)
            {
                // Disjoint edits converged op-by-op — no information was lost, so
                // no conflict is recorded.
                return merged;
            }
            let chosen = match policy {
                ConflictPolicy::OursWins => o.clone(),
                ConflictPolicy::TheirsWins => t.clone(),
            };
            conflicts.push(CellConflict {
                component: occ.component.clone(),
                occurrence: occ.occurrence,
                identity: id.to_string(),
                kind: ConflictKind::Content,
                chosen: chosen.clone(),
                ours: o.clone(),
                theirs: t.clone(),
            });
            chosen
        }
        // Neither side changed vs base but o != t — impossible (both equal base ⇒
        // o == t). Defensive: take ours.
        (false, false) => o.clone(),
    }
}

/// One contiguous character-range replacement of `base[start..end)` (char
/// indices, half-open) by `replacement`, derived from a common-prefix /
/// common-suffix diff. A pure insertion has `start == end`; a pure deletion has
/// an empty `replacement`. This is the minimal single-span edit that turns base
/// into the side.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CharSpanEdit {
    /// First differing char index in base (inclusive).
    start: usize,
    /// One past the last replaced char index in base (exclusive).
    end: usize,
    /// The replacement characters inserted in `[start, end)`.
    replacement: Vec<char>,
}

/// Compute the minimal single contiguous `base → side` character edit by peeling
/// the shared prefix and suffix. Deterministic and allocation-light. Returns
/// `None` when the strings are identical (no edit). The middle (between the
/// common prefix and suffix) is treated as one replaced region — this is exactly
/// the granularity the disjoint-region test needs, and matches how a localized
/// human/agent edit shows up (one inserted/replaced run).
fn char_span_edit(base: &[char], side: &[char]) -> Option<CharSpanEdit> {
    if base == side {
        return None;
    }
    // Common prefix length.
    let mut start = 0usize;
    let max_pre = base.len().min(side.len());
    while start < max_pre && base[start] == side[start] {
        start += 1;
    }
    // Common suffix length, not overlapping the already-matched prefix.
    let mut suffix = 0usize;
    let max_suf = (base.len() - start).min(side.len() - start);
    while suffix < max_suf && base[base.len() - 1 - suffix] == side[side.len() - 1 - suffix] {
        suffix += 1;
    }
    let end = base.len() - suffix;
    let replacement = side[start..side.len() - suffix].to_vec();
    Some(CharSpanEdit {
        start,
        end,
        replacement,
    })
}

/// Whether two base-relative replaced ranges overlap. Adjacent (touching but not
/// crossing) ranges are treated as **overlapping** because two edits that meet at
/// the same boundary are not information-theoretically independent — keep them on
/// the conflict path. Empty ranges (pure insertions) at the *same* point also
/// overlap (both sides inserted at one anchor); distinct insertion points do not.
fn ranges_overlap(a: &CharSpanEdit, b: &CharSpanEdit) -> bool {
    // Two pure insertions (empty range) collide only at the identical anchor.
    if a.start == a.end && b.start == b.end {
        return a.start == b.start;
    }
    // Otherwise overlap iff the half-open intervals intersect, treating a pure
    // insertion as touching the char boundary it sits at (closed at that point).
    let (a_lo, a_hi) = (a.start, a.end.max(a.start));
    let (b_lo, b_hi) = (b.start, b.end.max(b.start));
    a_lo < b_hi && b_lo < a_hi
        // Insertion exactly inside the other side's replaced span boundary.
        || (a.start == a.end && a.start > b_lo && a.start < b_hi)
        || (b.start == b.end && b.start > a_lo && b.start < a_hi)
}

/// Apply one [`CharSpanEdit`] (a base-relative replace) to a forked [`TextCrdt`]
/// via visible-index `delete`/`insert`. The fork still holds the base characters
/// at base indices, so `start`/`end` are valid visible indices on it.
fn apply_span_edit(crdt: &mut TextCrdt, edit: &CharSpanEdit) {
    // Delete the replaced base chars (from the back so earlier indices stay valid).
    for idx in (edit.start..edit.end).rev() {
        crdt.delete(idx);
    }
    // Insert the replacement at the span start.
    for (i, ch) in edit.replacement.iter().enumerate() {
        crdt.insert(edit.start + i, *ch);
    }
}

/// Op-level 3-way merge of one cell's text (`#qcellmerge1` opcapture).
///
/// Builds a base [`TextCrdt`], forks it to a deterministic "ours" peer (`1`) and
/// "theirs" peer (`2`), replays each side's single-span char edit onto its fork,
/// then merges. Returns `Some(merged_text)` ONLY when the two edits touch
/// **disjoint** regions of the base (so the merge is unambiguous and preserves
/// both edits); returns `None` for a true same-region overlap, leaving the caller
/// on the conflict + [`ConflictPolicy`] path. Fully deterministic: fixed peer ids
/// (ours-before-theirs), no clocks or randomness.
fn op_level_merge(base: &str, ours: &str, theirs: &str) -> Option<String> {
    let base_chars: Vec<char> = base.chars().collect();
    let ours_edit = char_span_edit(&base_chars, &ours.chars().collect::<Vec<_>>())?;
    let theirs_edit = char_span_edit(&base_chars, &theirs.chars().collect::<Vec<_>>())?;

    // Overlapping edits are an irreducible same-region conflict (`#qnodemerge5`):
    // do NOT op-merge them — fall through to the policy path.
    if ranges_overlap(&ours_edit, &theirs_edit) {
        return None;
    }

    // Deterministic peer ids: ours=1, theirs=2 (stable ordering, no time/random).
    let base_crdt = TextCrdt::from_str(1, base);
    let mut ours_fork = base_crdt.fork(1);
    let mut theirs_fork = base_crdt.fork(2);
    apply_span_edit(&mut ours_fork, &ours_edit);
    apply_span_edit(&mut theirs_fork, &theirs_edit);
    ours_fork.merge(&theirs_fork);
    Some(ours_fork.text())
}

/// Identities the side `Remove`d relative to base.
fn removed_keys(ops: &[DiffOp<String, ItemValue>]) -> std::collections::HashSet<String> {
    ops.iter()
        .filter_map(|op| match op {
            DiffOp::Remove { key } => Some(key.clone()),
            _ => None,
        })
        .collect()
}

/// Identities the side `Update`d (changed value) relative to base.
fn updated_keys(ops: &[DiffOp<String, ItemValue>]) -> std::collections::HashSet<String> {
    ops.iter()
        .filter_map(|op| match op {
            DiffOp::Update { key, .. } => Some(key.clone()),
            _ => None,
        })
        .collect()
}

/// Weave `weave`-only keys into the `spine` order: keep the spine order, then
/// insert each weave-only key after its nearest preceding already-placed weave
/// key (mirrors `crdt::order_union`).
fn weave_order(spine: &[String], weave: &[String]) -> Vec<String> {
    let spine_set: std::collections::HashSet<&str> = spine.iter().map(|s| s.as_str()).collect();
    let mut result: Vec<String> = spine.to_vec();
    for (i, k) in weave.iter().enumerate() {
        if spine_set.contains(k.as_str()) || result.iter().any(|r| r == k) {
            continue;
        }
        let mut insert_pos = 0usize;
        for j in (0..i).rev() {
            if let Some(p) = result.iter().position(|r| r == &weave[j]) {
                insert_pos = p + 1;
                break;
            }
        }
        result.insert(insert_pos, k.clone());
    }
    result
}

/// 3-way per-cell merge (`#qcellmerge1` cutover): the lazily-`reconcile`-based
/// counterpart of [`crate::crdt::merge`].
///
/// For each top-level component occurrence (keyed by `node_key_identity`), the
/// base→ours and base→theirs op sets ([`reconcile`]) are composed into one merged
/// item list:
/// - an item changed on only one side → that side's value/position,
/// - an item removed on one side and untouched on the other → removed,
/// - the **same item updated on BOTH sides to different text → a real conflict**
///   ([`CellConflict`]) resolved by [`ConflictPolicy`] (default ours-wins),
///   never a fabricated blend.
///
/// List components order by `theirs` (operator/live order wins); `exchange`
/// stays append-only (ordered by `ours`, base blocks protected from deletion).
/// Merged components are recombined in document order inside ours' framing /
/// interstitials.
///
/// On any **structural divergence** — unequal component-name sequences, a
/// duplicate key, or an unsplittable component — the outcome signals `fell_back`
/// and the caller runs the existing whole-doc / `merge_by_component` path. The
/// merge never emits malformed framing.
pub fn merge_3way(base_doc: &str, ours_doc: &str, theirs_doc: &str) -> CellMergeOutcome {
    merge_3way_pinned(base_doc, ours_doc, theirs_doc, None)
}

/// For each `(component, occurrence)`, the base row index of
/// each theirs row known from the editor's captured ops (`None` when the row
/// is in a cell the ops touched).
type TheirsPins = std::collections::HashMap<(String, usize), Vec<Option<usize>>>;

fn merge_3way_pinned(
    base_doc: &str,
    ours_doc: &str,
    theirs_doc: &str,
    theirs_pins: Option<&TheirsPins>,
) -> CellMergeOutcome {
    if ours_doc == theirs_doc {
        return CellMergeOutcome {
            merged_text: agent_doc_element_queue::repair_generated_id_before_list_marker(ours_doc)
                .into_owned(),
            conflicts: Vec::new(),
            fell_back: false,
        };
    }

    let ours_nodes = match parse_doc_nodes(ours_doc) {
        Some(n) => n,
        None => return CellMergeOutcome::fallback(),
    };
    let theirs_nodes = match parse_doc_nodes(theirs_doc) {
        Some(n) => n,
        None => return CellMergeOutcome::fallback(),
    };
    let base_nodes = parse_doc_nodes(base_doc).unwrap_or_default();

    let ours_names = component_name_sequence(&ours_nodes);
    let theirs_names = component_name_sequence(&theirs_nodes);
    // Structural divergence in the component set/order → fall back.
    if ours_names != theirs_names {
        return CellMergeOutcome::fallback();
    }
    // Inline-mode doc (no components): per-cell merge has nothing to isolate.
    if ours_names.is_empty() {
        return CellMergeOutcome::fallback();
    }

    // Index base occurrences + framings by (component, occurrence) for per-cell
    // base resolution. The framing map (`#qmarkerauth`) lets the component branch
    // reconcile the operator-owned marker line 3-way instead of always reframing
    // with ours' marker.
    let mut base_by_key: std::collections::HashMap<(String, usize), &ComponentOccurrence> =
        std::collections::HashMap::new();
    let mut base_framing_by_key: std::collections::HashMap<(String, usize), &ComponentFraming> =
        std::collections::HashMap::new();
    for n in &base_nodes {
        if let DocNode::Component {
            framing,
            occurrence,
        } = n
        {
            base_by_key.insert(
                (occurrence.component.clone(), occurrence.occurrence),
                occurrence,
            );
            base_framing_by_key.insert(
                (occurrence.component.clone(), occurrence.occurrence),
                framing,
            );
        }
    }

    // Collect base interstitials positionally so the per-cell merge can do a
    // 3-way merge of the structural text AROUND components (not just whitespace —
    // it can carry operator scratch comments / late tail edits). Only valid when
    // base has the SAME top-level component-name sequence as ours/theirs; on any
    // structural divergence we leave it empty and fall back to ours-wins.
    let base_interstitials: Vec<&str> = if component_name_sequence(&base_nodes) == ours_names {
        base_nodes
            .iter()
            .filter_map(|n| match n {
                DocNode::Interstitial(s) => Some(s.as_str()),
                DocNode::Component { .. } => None,
            })
            .collect()
    } else {
        Vec::new()
    };

    // Walk ours/theirs in lockstep (same component-name sequence ⇒ same shape).
    // Conflict policy is chosen per component by authorship (#provauth1/#provauth4)
    // inside the component branch, not a single global default.
    let mut out = String::new();
    let mut all_conflicts = Vec::new();
    let empty_occurrence = |o: &ComponentOccurrence| ComponentOccurrence {
        component: o.component.clone(),
        occurrence: o.occurrence,
        items: Vec::new(),
    };

    let mut theirs_iter = theirs_nodes.iter();
    let mut interstitial_index = 0usize;
    for ours_node in &ours_nodes {
        let theirs_node = theirs_iter.next().expect("node sequences aligned");
        match (ours_node, theirs_node) {
            (DocNode::Interstitial(o), DocNode::Interstitial(t)) => {
                // Interstitial framing (whitespace + operator scratch text around
                // components). 3-way merge it so a one-sided addition (e.g. a
                // scratch comment or late tail edit on the live/disk side only) is
                // preserved instead of being clobbered by the other side. Base is
                // aligned positionally; absent base ⇒ legacy ours-wins.
                let base = base_interstitials.get(interstitial_index).copied();
                let chosen = match base {
                    Some(b) if *o == b => t.clone(), // only theirs diverged
                    Some(b) if t == b => o.clone(),  // only ours diverged
                    // `#retainedprojectionclobber`: both diverged from a known
                    // base. "Ours wins" silently deleted the other side's text,
                    // and theirs is the operator's editor cut on every rebase
                    // path. Merge the slot 3-way so both sides' edits survive;
                    // only a merge failure keeps the legacy ours-wins.
                    Some(b) => {
                        let base_state = crate::crdt::CrdtDoc::from_text(b).encode_state();
                        crate::crdt::merge(Some(&base_state), o, t).unwrap_or_else(|_| o.clone())
                    }
                    None => o.clone(), // no base ⇒ ours-wins
                };
                out.push_str(&chosen);
                interstitial_index += 1;
            }
            (
                DocNode::Component {
                    framing: o_framing,
                    occurrence: o_occ,
                },
                DocNode::Component {
                    framing: t_framing,
                    occurrence: t_occ,
                },
            ) => {
                let base_occ = base_by_key
                    .get(&(o_occ.component.clone(), o_occ.occurrence))
                    .copied();
                let base_framing = base_framing_by_key
                    .get(&(o_occ.component.clone(), o_occ.occurrence))
                    .copied();
                // `#qmarkerauth` / `#keepqueueitems`: the marker is operator-owned.
                // Resolve it before the body so a `keep` or `loop` queue can refuse
                // an agent deletion of rows the operator still has.
                let open = reconcile_marker_operator_authoritative(
                    base_framing.map(|f| f.open.as_str()),
                    &o_framing.open,
                    &t_framing.open,
                );
                let close = reconcile_marker_operator_authoritative(
                    base_framing.map(|f| f.close.as_str()),
                    &o_framing.close,
                    &t_framing.close,
                );
                let retain_operator_items =
                    o_occ.component == "queue" && crate::crdt::marker_retains_queue_items(open);
                // Keyed reconciliation is only sound when ours AND theirs agree on
                // component splittability. A response append commonly makes OURS'
                // exchange keyed while the live editor cut still has one body-only
                // prompt. Isolate that mismatch to this component and invoke the
                // proven legacy leaf merge for it. Falling the whole document back
                // here lets an already-merged queue body re-enter the flat CRDT with
                // the original base on every retained-write retry, multiplying queue
                // items. Other components must remain on their ownership-aware keyed
                // merge path.
                if is_body_only(o_occ) != is_body_only(t_occ) {
                    let body_only_side = if is_body_only(o_occ) { o_occ } else { t_occ };
                    let body_only_has_content = body_only_side
                        .items
                        .iter()
                        .any(|(_, value)| !value.trim().is_empty());
                    // An emptied agent body is body-only with no content, so the
                    // keyed compose below would read every operator row as removed.
                    // A `keep` or `loop` queue delegates that shape to the legacy
                    // component merge, which restores the operator rows.
                    let agent_emptied_kept_queue =
                        retain_operator_items && is_body_only(o_occ) && !body_only_has_content;
                    if body_only_has_content || agent_emptied_kept_queue {
                        let ours_component = render_occurrence(o_framing, o_occ);
                        let theirs_component = render_occurrence(t_framing, t_occ);
                        let base_component = base_occ
                            .zip(base_framing)
                            .map(|(occ, framing)| render_occurrence(framing, occ));
                        match crate::crdt::merge_one_component(
                            &o_occ.component,
                            base_component.as_deref(),
                            &ours_component,
                            &theirs_component,
                        ) {
                            Ok(merged_component) => {
                                out.push_str(&merged_component);
                                continue;
                            }
                            Err(_) => return CellMergeOutcome::fallback(),
                        }
                    }
                }
                let base_holder;
                let base_ref = match base_occ {
                    Some(b) => b,
                    None => {
                        base_holder = empty_occurrence(o_occ);
                        &base_holder
                    }
                };
                // Free-text queue revisions have text-derived identities. When
                // the base predates a progressive operator rewrite, the generic
                // cell projection sees every draft as an unrelated insertion.
                // Delegate that exact ambiguous shape to the queue policy owner
                // in `crdt`, which treats the live/editor run in one anchored gap
                // as authoritative while preserving durable-id and other-gap
                // additions.
                if o_occ.component == "queue" {
                    let ours_body: String = o_occ
                        .items
                        .iter()
                        .map(|(_, value)| value.as_str())
                        .collect();
                    let theirs_body: String = t_occ
                        .items
                        .iter()
                        .map(|(_, value)| value.as_str())
                        .collect();
                    let base_body = base_occ.map(|occ| {
                        occ.items
                            .iter()
                            .map(|(_, value)| value.as_str())
                            .collect::<String>()
                    });
                    if crate::crdt::has_operator_free_text_queue_revision(
                        base_body.as_deref(),
                        &ours_body,
                        &theirs_body,
                    ) {
                        let ours_component = render_occurrence(o_framing, o_occ);
                        let theirs_component = render_occurrence(t_framing, t_occ);
                        let base_component = base_occ
                            .zip(base_framing)
                            .map(|(occ, framing)| render_occurrence(framing, occ));
                        match crate::crdt::merge_one_component(
                            &o_occ.component,
                            base_component.as_deref(),
                            &ours_component,
                            &theirs_component,
                        ) {
                            Ok(merged_component) => {
                                out.push_str(&merged_component);
                                continue;
                            }
                            Err(_) => return CellMergeOutcome::fallback(),
                        }
                    }
                }
                // Duplicate keys ⇒ keyed reconciliation unsound ⇒ fall back whole-doc.
                if !keys_unique(o_occ) || !keys_unique(t_occ) || !keys_unique(base_ref) {
                    return CellMergeOutcome::fallback();
                }
                // #provauth1/#provauth4: resolve same-cell conflicts by component
                // AUTHORSHIP — operator-owned cells (queue/backlog/…) keep the
                // operator's (theirs) edit, agent-owned cells (exchange/status/log)
                // keep the binary's (ours). The owner wins cleanly; no in-band
                // `<<<<<<<` marker is injected (operator actions are never reset or
                // surfaced as suspicious), superseding the legacy #qcellconflict
                // ours-wins+marker behavior.
                let comp_policy = component_conflict_policy(&o_occ.component);
                let pins = theirs_pins
                    .and_then(|pins| pins.get(&(t_occ.component.clone(), t_occ.occurrence)))
                    .filter(|pins| pins.len() == t_occ.items.len())
                    .map(Vec::as_slice);
                let (mut merged_items, conflicts) = match compose_occurrence(
                    base_ref,
                    o_occ,
                    t_occ,
                    comp_policy,
                    retain_operator_items,
                    pins,
                ) {
                    Some(r) => r,
                    None => return CellMergeOutcome::fallback(),
                };
                // In-band conflict markers are OFF by default (#provauth1/#provauth4):
                // the owner already won cleanly above, so surfacing a `<<<<<<<`
                // marker would re-expose an operator action as a suspicious
                // conflict. Retained behind the explicit opt-in env gate only.
                if cell_merge_conflict_markers_enabled() {
                    surface_conflict_markers(&mut merged_items, &conflicts);
                }
                all_conflicts.extend(conflicts);
                // Recombine the body losslessly from the merged item values, then
                // reframe with the operator-authoritative marker (`#qmarkerauth`).
                // Previously this always reframed with OURS' marker, so an operator
                // attribute edit on the `<!-- agent:queue … -->` marker was silently
                // deleted on the next merge. The marker is operator-owned config, so
                // an operator change (theirs ≠ base) wins; an agent change wins only
                // when the operator left the marker at base.
                let body: String = merged_items.iter().map(|(_, v)| v.as_str()).collect();
                out.push_str(open);
                out.push_str(&body);
                out.push_str(close);
            }
            // Shape mismatch despite equal name sequences (interstitial vs
            // component): structural — fall back.
            _ => return CellMergeOutcome::fallback(),
        }
    }

    // Structural safety net: the recombined document must re-segment to the same
    // top-level component name sequence (never emit malformed framing).
    let repaired =
        agent_doc_element_queue::repair_generated_id_before_list_marker(&out).into_owned();
    let out = repaired;
    match parse_doc_nodes(&out) {
        Some(merged_nodes) if component_name_sequence(&merged_nodes) == ours_names => {
            log_conflicts(&all_conflicts);
            CellMergeOutcome {
                merged_text: out,
                conflicts: all_conflicts,
                fell_back: false,
            }
        }
        _ => CellMergeOutcome::fallback(),
    }
}

/// Build the deterministic, framing-safe in-band conflict marker for one
/// [`CellConflict`] (`#qcellconflict`).
///
/// The marker is a single **HTML comment** (`<!-- … -->`) — git-style
/// `<<<<<<< / ======= / >>>>>>>` rails showing BOTH sides verbatim, with `ours`
/// (the active/structural text already present in the body) named first. Its
/// inner content begins with `cell-merge-conflict` (deliberately **not** an
/// `agent:` / `/agent:` prefix), so [`agent_doc_element::element::parse`] treats it as an
/// ordinary comment and never as a component open/close marker. It is emitted as
/// a comment specifically so it can never:
/// - introduce a new top-level component (its inner text never starts with
///   `agent:` / `/agent:`, and the verbatim sides are guarded by
///   [`marker_is_framing_safe`]), so `component_name_sequence` is unchanged, and
/// - create a new keyed list item or `### Re:` block (a comment line is neither a
///   `- ` list line nor a `### Re:` heading), so item segmentation is unchanged.
///
/// The block always ends in `\n` and is appended *after* the conflicted node's
/// verbatim value (which itself already ends in `\n`), so the body stays
/// line-structured and round-trips. Fully deterministic: stable rail tokens,
/// fixed ours-before-theirs ordering, no clocks/randomness.
fn conflict_marker(conflict: &CellConflict) -> String {
    let policy_chose_ours = conflict.chosen == conflict.ours;
    let chosen_side = if policy_chose_ours { "ours" } else { "theirs" };
    // Trim a single trailing newline from each side so the verbatim text sits on
    // its own line(s) inside the rails without a spurious blank line; the rails
    // themselves provide the line structure.
    let ours = conflict.ours.strip_suffix('\n').unwrap_or(&conflict.ours);
    let theirs = conflict
        .theirs
        .strip_suffix('\n')
        .unwrap_or(&conflict.theirs);
    format!(
        "<!-- cell-merge-conflict component={} occurrence={} identity={} kind={:?} chosen={} (operator: resolve; ours kept active)\n\
         <<<<<<< ours\n{ours}\n=======\n{theirs}\n>>>>>>> theirs\n-->\n",
        conflict.component, conflict.occurrence, conflict.identity, conflict.kind, chosen_side,
    )
}

/// Defensive guard: a conflict marker must not contain any agent component
/// framing marker (`<!-- agent:NAME -->` / `<!-- /agent:NAME -->`), which would
/// change the document's top-level component-name sequence. Verbatim side text is
/// operator/agent content, so in principle a side could itself contain such a
/// marker; if so we decline to surface that conflict in-band (it stays
/// stderr-only) rather than risk corrupting framing. Returns true when safe.
fn marker_is_framing_safe(conflict: &CellConflict) -> bool {
    // The rails/comment scaffolding is fixed and safe; only the verbatim side
    // text could carry framing. `element::parse` keys off `<!-- agent:` /
    // `<!-- /agent:` openers, so reject either side carrying one.
    let carries_framing =
        |s: &str| s.contains("<!-- agent:") || s.contains("<!-- /agent:") || s.contains("-->");
    !(carries_framing(&conflict.ours) || carries_framing(&conflict.theirs))
}

/// Append an operator-visible in-band conflict marker after each conflicted
/// node's value in `merged_items` (`#qcellconflict`). The conflicted node keeps
/// its active value (ours under the default policy); the marker surfaces BOTH
/// versions verbatim so the operator can resolve. A conflict whose side text
/// would itself perturb framing ([`marker_is_framing_safe`]) is skipped (left
/// stderr-only). Mutates the merged item values in place; never reorders.
fn surface_conflict_markers(merged_items: &mut [(String, ItemValue)], conflicts: &[CellConflict]) {
    for conflict in conflicts {
        if !marker_is_framing_safe(conflict) {
            eprintln!(
                "cell_merge conflict identity={} not surfaced in-band (side text carries framing); stderr-only",
                conflict.identity,
            );
            continue;
        }
        // Find the conflicted node by identity and append the marker to its
        // active value. The node's value is the chosen (active) side, already in
        // the body; appending after it keeps it the structural text.
        if let Some((_, value)) = merged_items
            .iter_mut()
            .find(|(id, _)| id == &conflict.identity)
        {
            // Keep the value line-terminated, then append the marker block. If the
            // value somehow lacks a trailing newline (last item, no EOL), add one
            // so the comment starts on its own line.
            if !value.ends_with('\n') {
                value.push('\n');
            }
            value.push_str(&conflict_marker(conflict));
        }
    }
}

/// Emit one structured stderr line per surfaced conflict (honest operator-visible
/// surface, beyond a bare count). Lifecycle joins are never in this list, so each
/// line is a genuine same-level content disagreement that the policy resolved.
fn log_conflicts(conflicts: &[CellConflict]) {
    for c in conflicts {
        eprintln!(
            "cell_merge conflict kind={:?} component={} occurrence={} identity={} policy_chose_ours={}",
            c.kind,
            c.component,
            c.occurrence,
            c.identity,
            c.chosen == c.ours,
        );
    }
}

/// Admission-time projection of a disk branch after editor-op lineage removes
/// queue revisions that the same operator subsequently edited away.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdmissionDiskLineageProjection {
    /// Disk text with only op-proven superseded queue rows removed.
    pub disk_text: String,
    /// Number of exact queue-row occurrences suppressed.
    pub suppressed_queue_revisions: usize,
    /// Whether replaying every captured op reconstructed
    /// `op_replayed_authority` exactly.
    pub authority_lineage_proven: bool,
}

fn queue_item_spans(doc: &str) -> Vec<ItemSpan> {
    project_document_spans(doc)
        .unwrap_or_default()
        .into_iter()
        .filter(|item| item.component == "queue" && item.value.trim_start().starts_with("- "))
        .collect()
}

fn queue_item_counts(doc: &str) -> std::collections::HashMap<String, usize> {
    let mut counts = std::collections::HashMap::new();
    for item in queue_item_spans(doc) {
        *counts.entry(item.value).or_insert(0) += 1;
    }
    counts
}

/// True when replaying `ops` onto `base` passes through `cut` at any op
/// boundary, including before the first op and after the last (`opcutahead`).
pub fn replay_reaches_cut(base: &str, ops: &[EditorOp], cut: &str) -> bool {
    let mut running = base.to_string();
    if running == cut {
        return true;
    }
    for op in ops {
        if crate::crdt::apply_editor_op_to_text(&mut running, op).is_none() {
            return false;
        }
        if running == cut {
            return true;
        }
    }
    false
}

/// Suppress stale disk queue revisions proven to be intermediate states of the
/// live authority's captured editor-op lineage (`#admissionopancestor`).
///
/// This is deliberately occurrence-conservative. A disk row is eligible only
/// when it is excess relative to both the common base and current authority,
/// and the exact row appeared in an intermediate replay revision before
/// disappearing from `op_replayed_authority`. The two authority inputs differ
/// on a bounded retry: `authority` may already include an independent disk
/// addition, while `op_replayed_authority` remains the original operator cut
/// proved by the ops. At most the lineage-proven occurrence count is removed,
/// so unrelated disk additions (including additional identical rows) survive
/// for the ordinary three-way merge.
///
/// The lineage is proven when `op_replayed_authority` is ANY replay state of the
/// ops from `base` -- the final one or an intermediate one (`opcutahead`). The
/// op epoch is recorded keystroke by keystroke while the authority's CRDT cut
/// advances in batched deltas, and admission reads the ops AFTER it observes the
/// authority. An operator still typing during admission therefore leaves the
/// epoch a few keystrokes ahead of the cut. Requiring the final replay to equal
/// the cut threw the proof away exactly when the operator was mid-burst, which is
/// when a native save is most likely to hold a stale revision (live 2026-10-15:
/// disk held `...which is not f`, the operator had backspaced the `f` and typed
/// on, and the adopted merge carried both lines). A suppressed row must be absent
/// from both the cut and the final replay: the newest operator text never loses a
/// row the operator still has.
pub fn suppress_superseded_disk_queue_revisions(
    base: &str,
    disk: &str,
    authority: &str,
    op_replayed_authority: &str,
    authority_ops: &[EditorOp],
) -> AdmissionDiskLineageProjection {
    let unchanged = || AdmissionDiskLineageProjection {
        disk_text: disk.to_string(),
        suppressed_queue_revisions: 0,
        authority_lineage_proven: false,
    };
    if authority_ops.is_empty() {
        return unchanged();
    }

    let base_counts = queue_item_counts(base);
    let authority_counts = queue_item_counts(authority);
    let op_replayed_authority_counts = queue_item_counts(op_replayed_authority);
    let disk_items = queue_item_spans(disk);
    let mut disk_counts = std::collections::HashMap::<String, usize>::new();
    for item in &disk_items {
        *disk_counts.entry(item.value.clone()).or_insert(0) += 1;
    }
    let candidates: std::collections::HashSet<String> = disk_counts
        .iter()
        .filter_map(|(text, disk_count)| {
            let retained_count = base_counts
                .get(text)
                .copied()
                .unwrap_or(0)
                .max(authority_counts.get(text).copied().unwrap_or(0));
            (*disk_count > retained_count).then(|| text.clone())
        })
        .collect();
    if candidates.is_empty() {
        return AdmissionDiskLineageProjection {
            authority_lineage_proven: replay_reaches_cut(
                base,
                authority_ops,
                op_replayed_authority,
            ),
            ..unchanged()
        };
    }

    let mut running = base.to_string();
    let mut cut_reached = running == op_replayed_authority;
    let mut intermediate_max = std::collections::HashMap::<String, usize>::new();
    for op in authority_ops {
        if crate::crdt::apply_editor_op_to_text(&mut running, op).is_none() {
            return unchanged();
        }
        cut_reached = cut_reached || running == op_replayed_authority;
        if candidates
            .iter()
            .any(|candidate| running.contains(candidate))
        {
            let counts = queue_item_counts(&running);
            for candidate in &candidates {
                let count = counts.get(candidate).copied().unwrap_or(0);
                intermediate_max
                    .entry(candidate.clone())
                    .and_modify(|seen| *seen = (*seen).max(count))
                    .or_insert(count);
            }
        }
    }
    if !cut_reached {
        return unchanged();
    }
    // `opcutahead`: ops past the cut are the operator's newer keystrokes. A row
    // either the cut or the newest replay still holds is not superseded.
    let final_replay_counts = queue_item_counts(&running);

    let mut quotas = std::collections::HashMap::<String, usize>::new();
    for candidate in candidates {
        let disk_count = disk_counts.get(&candidate).copied().unwrap_or(0);
        let retained_count = base_counts
            .get(&candidate)
            .copied()
            .unwrap_or(0)
            .max(authority_counts.get(&candidate).copied().unwrap_or(0));
        let excess_disk = disk_count.saturating_sub(retained_count);
        let disappeared_from_lineage = intermediate_max
            .get(&candidate)
            .copied()
            .unwrap_or(0)
            .saturating_sub(
                op_replayed_authority_counts
                    .get(&candidate)
                    .copied()
                    .unwrap_or(0)
                    .max(final_replay_counts.get(&candidate).copied().unwrap_or(0)),
            );
        let suppress = excess_disk.min(disappeared_from_lineage);
        if suppress > 0 {
            quotas.insert(candidate, suppress);
        }
    }

    let mut removals = Vec::new();
    for item in disk_items {
        let Some(remaining) = quotas.get_mut(&item.value) else {
            continue;
        };
        if *remaining == 0 {
            continue;
        }
        removals.push(item.span);
        *remaining -= 1;
    }
    removals.sort_by_key(|span| std::cmp::Reverse(span.start));
    let mut disk_text = disk.to_string();
    for span in &removals {
        disk_text.replace_range(span.start..span.end, "");
    }
    AdmissionDiskLineageProjection {
        disk_text,
        suppressed_queue_revisions: removals.len(),
        authority_lineage_proven: true,
    }
}

// ---------------------------------------------------------------------------
// Op-capture rung (`#qcellmerge1` op routing): route captured editor ops to the
// cell whose span contains them, replay per cell, then run the SAME per-cell
// 3-way join as `merge_3way` — true per-cell op isolation instead of a text-diff
// guess.
//
// Scope boundary (NOT built here): if the SAME cell is changed by BOTH ours and
// theirs (ours edited it AND theirs has routed ops for it), this rung does NOT
// character-level interleave — that is plan Phase 6 `#lztextcrdt`. The reused
// `merge_3way` join treats such a cell via the existing same-level conflict
// policy (ours-wins, recorded as a conflict; surfaced as an in-band conflict
// marker when conflict-surfacing is enabled). The win here is: ops in DIFFERENT
// cells are perfectly isolated and intention-preserved via real replay, and a
// single-sided same-cell op replays exactly — and because the join delegates to
// `merge_3way`, the disjoint-edit `op_level_merge` and conflict-surfacing
// additions on this branch are inherited automatically by the op-routed path.
// ---------------------------------------------------------------------------

/// Route captured editor ops to the cell (item span) that contains each one,
/// translating each op's absolute offset to a **cell-local** offset
/// (`op.offset - span.start`).
///
/// Returns `None` (the conservative bail — caller falls back to the text-diff
/// path) if ANY op:
/// - lands in structural framing (a component open/close marker, frontmatter, or
///   inter-item / inter-component interstitial text), i.e. is covered by no item
///   span;
/// - crosses a cell boundary (for a `Delete`, the whole `[offset, offset+len)`
///   range must lie within ONE item span);
/// - cannot be unambiguously placed (out-of-bounds, or the document failed to
///   project into spans).
///
/// Insert ops use `[offset, offset]` (a point), so an insert exactly at a cell's
/// trailing boundary is attributed to that cell only when the point is `< end`;
/// an insert at the very end of an item (== next item's start) attributes to the
/// next item, matching the editor's left-gravity-free absolute offset.
pub fn route_ops_to_cells(
    doc: &str,
    ops: &[EditorOp],
) -> Option<std::collections::HashMap<NodeKey, Vec<EditorOp>>> {
    if ops.is_empty() {
        return Some(std::collections::HashMap::new());
    }
    let spans = project_document_spans(doc)?;
    let mut routed: std::collections::HashMap<NodeKey, Vec<EditorOp>> =
        std::collections::HashMap::new();
    for op in ops {
        let (node_key, span) = match op {
            EditorOp::Insert { offset, .. } => {
                // A point edit: the containing item is the one whose half-open
                // span includes `offset`. An offset at the document's end, or in
                // framing, is covered by no item span → bail.
                let found = spans
                    .iter()
                    .find(|s| s.span.contains_offset(*offset))
                    .or_else(|| {
                        // Allow an insert exactly at an item's exclusive end only
                        // when no later item starts there (i.e. it is the trailing
                        // edge of the last item body). This keeps an append at the
                        // end of a cell body inside that cell rather than bailing.
                        spans.iter().find(|s| {
                            s.span.end == *offset && !spans.iter().any(|o| o.span.start == *offset)
                        })
                    });
                let s = found?;
                (s.node_key.clone(), s.span)
            }
            EditorOp::Delete { offset, len } => {
                let hi = offset.checked_add(*len)?;
                // The WHOLE delete range must lie within one item span.
                let found = spans.iter().find(|s| s.span.contains_range(*offset, hi));
                let s = found?;
                (s.node_key.clone(), s.span)
            }
        };
        let local = translate_to_cell_local(op, span.start)?;
        routed.entry(node_key).or_default().push(local);
    }
    Some(routed)
}

/// Translate an absolute-offset op into a cell-local op by subtracting the
/// containing span's start. `None` if the offset is below the span start
/// (should not happen once routed, but a conservative guard).
fn translate_to_cell_local(op: &EditorOp, span_start: usize) -> Option<EditorOp> {
    match op {
        EditorOp::Insert { offset, text } => Some(EditorOp::Insert {
            offset: offset.checked_sub(span_start)?,
            text: text.clone(),
        }),
        EditorOp::Delete { offset, len } => Some(EditorOp::Delete {
            offset: offset.checked_sub(span_start)?,
            len: *len,
        }),
    }
}

/// Op-aware 3-way per-cell merge: build the `theirs` side per cell by **replaying
/// the real captured ops** routed to that cell (not a text-diff guess), then run
/// the SAME per-cell 3-way join as [`merge_3way`].
///
/// When routing succeeds, every cell that received ops is reconstructed via
/// `replay_editor_ops(base_cell_text, routed_ops)`; cells with no routed ops keep
/// their base text. The reconstructed bodies are reassembled into a synthetic
/// `theirs` document inside the base framing, and the merge delegates to
/// [`merge_3way`] (base, ours, theirs-from-ops) so the lifecycle `Live<Struck`
/// join, the disjoint-edit `op_level_merge`, and honest conflict recording (plus
/// conflict-surfacing when enabled) all apply unchanged — the real-op path
/// inherits every engine addition on this branch.
///
/// If routing returns `None` (an op crossed a boundary or hit framing), the
/// outcome has `fell_back = true` and the caller uses the text-diff / legacy
/// path. A reconstructed `theirs` whose per-cell replay fails (stale ops) also
/// falls back.
pub fn merge_3way_with_ops(
    base: &str,
    ours: &str,
    theirs: &str,
    theirs_ops: &[EditorOp],
) -> CellMergeOutcome {
    // Route the live (theirs) ops against the BASE document — the captured ops
    // are absolute offsets into the document the editor mutated FROM, which is
    // the merge base.
    let routed = match route_ops_to_cells(base, theirs_ops) {
        Some(r) => r,
        None => return CellMergeOutcome::fallback(),
    };

    // Reconstruct theirs per cell from the base, replaying routed ops in place,
    // then reframe losslessly. We rebuild the full theirs text and delegate to
    // `merge_3way` so the per-cell join is the single shared implementation.
    let reconstructed_theirs = match reconstruct_theirs_from_ops(base, &routed) {
        Some(t) => t,
        None => return CellMergeOutcome::fallback(),
    };

    // Safety gate (mirrors the crdt op-replay invariant): the per-cell replay
    // must reproduce the editor-observed `theirs` byte-for-byte. If it does not,
    // the ops were captured against a divergent base (missed event / stale) — do
    // not trust them; fall back so the result is never worse than the diff path.
    if reconstructed_theirs != theirs {
        eprintln!(
            "[cell_merge] op-routing replay != theirs (stale/misaligned ops) — falling back to text-diff path"
        );
        return CellMergeOutcome::fallback();
    }

    let pins = theirs_pins_from_ops(base, &routed, &reconstructed_theirs);
    merge_3way_pinned(base, ours, &reconstructed_theirs, pins.as_ref())
}

/// Op origin for the repeat match. A base cell no captured op
/// touched is copied into theirs byte for byte, so the theirs row at that
/// cell's (shifted) offset with the same text IS that base row. Two
/// identical copies under one parent then need no guess: the copy the
/// operator did not touch is pinned to its base row.
fn theirs_pins_from_ops(
    base: &str,
    routed: &std::collections::HashMap<NodeKey, Vec<EditorOp>>,
    theirs: &str,
) -> Option<TheirsPins> {
    let base_spans = project_document_spans(base)?;
    let theirs_spans = project_document_spans(theirs)?;
    // Where each untouched base cell starts in theirs: base offsets shift by
    // the length change of every touched cell before it.
    let mut base_index_in_occ = std::collections::HashMap::<(String, usize), usize>::new();
    let mut untouched_at = std::collections::HashMap::<usize, (String, usize, usize, &str)>::new();
    let mut shift: isize = 0;
    for item in &base_spans {
        let slot = base_index_in_occ
            .entry((item.component.clone(), item.occurrence))
            .or_default();
        let index = *slot;
        *slot += 1;
        match routed.get(&item.node_key) {
            Some(ops) => {
                let replayed = replay_editor_ops(&item.value, ops)?;
                shift += replayed.len() as isize - item.value.len() as isize;
            }
            None => {
                let start = usize::try_from(item.span.start as isize + shift).ok()?;
                untouched_at.insert(
                    start,
                    (
                        item.component.clone(),
                        item.occurrence,
                        index,
                        item.value.as_str(),
                    ),
                );
            }
        }
    }
    let mut pins = TheirsPins::new();
    for item in &theirs_spans {
        let pin =
            untouched_at
                .get(&item.span.start)
                .and_then(|(component, occurrence, index, value)| {
                    (*component == item.component
                        && *occurrence == item.occurrence
                        && *value == item.value)
                        .then_some(*index)
                });
        pins.entry((item.component.clone(), item.occurrence))
            .or_default()
            .push(pin);
    }
    Some(pins)
}

/// Rebuild a full document from `base`, replacing each routed cell's body slice
/// with its op-replayed text. Cells with no routed ops keep base text. Returns
/// `None` if the base fails to project into spans or any cell's replay is
/// out-of-bounds (stale ops).
fn reconstruct_theirs_from_ops(
    base: &str,
    routed: &std::collections::HashMap<NodeKey, Vec<EditorOp>>,
) -> Option<String> {
    let spans = project_document_spans(base)?;
    // Rebuild the document by walking the base bytes and substituting each item
    // span's text with its op-replayed value. Item spans tile each component body
    // with no gaps; framing between/around them is copied verbatim from base.
    let mut out = String::new();
    let mut cursor = 0usize;
    for item in &spans {
        // Copy verbatim framing before this item (markers, frontmatter, gaps).
        out.push_str(&base[cursor..item.span.start]);
        let cell_text = match routed.get(&item.node_key) {
            Some(ops) => replay_editor_ops(&item.value, ops)?,
            None => item.value.clone(),
        };
        out.push_str(&cell_text);
        cursor = item.span.end;
    }
    out.push_str(&base[cursor..]);
    Some(out)
}

/// A reactive, per-item representation of a document: a [`SourceTree`] root whose
/// children are component-occurrence subtrees, each of whose children are item
/// value cells.
///
/// The tree id scheme: the root id is `""`, a component-occurrence node id is
/// `component:occurrence`, and an item leaf id is its reorder-stable node-key
/// identity (`component:occurrence:item-id`). Applying [`ComponentDiff`] ops via
/// [`DocumentCellTree::apply`] mutates only the touched item cells / order signals —
/// a single-item edit invalidates exactly that leaf's value cell and nothing
/// else (per-cell isolation).
pub struct DocumentCellTree {
    root: SourceTree<String, String>,
    /// Per component-occurrence ordered item map (parallel to the tree's item
    /// children) so ops apply via the LIS-driven [`SourceMap`] path.
    occurrences: std::collections::HashMap<(String, usize), SourceMap<String, String>>,
}

impl DocumentCellTree {
    /// Build a reactive tree from a document revision.
    pub fn from_document(ctx: &Context, doc: &str) -> Self {
        let root: SourceTree<String, String> = SourceTree::leaf(ctx, String::new(), String::new());
        let mut occurrences = std::collections::HashMap::new();
        for occ in project_document(doc) {
            let occ_id = format!("{}:{}", occ.component, occ.occurrence);
            let occ_node = root.insert_child(ctx, occ_id.clone(), String::new());
            let map: SourceMap<String, String> = SourceMap::new(ctx);
            for (key, value) in &occ.items {
                let identity = node_key_identity(key).to_string();
                occ_node.insert_child(ctx, identity.clone(), value.clone());
                map.entry(ctx, identity, value.clone());
            }
            occurrences.insert((occ.component.clone(), occ.occurrence), map);
        }
        Self { root, occurrences }
    }

    /// Root tree handle (for wiring derived computeds).
    pub fn root(&self) -> &SourceTree<String, String> {
        &self.root
    }

    /// Reactively read an item's value by its reorder-stable identity, or `None`
    /// if absent. A reader is invalidated only when *that* item changes.
    pub fn item_value(
        &self,
        ctx: &Context,
        component: &str,
        occurrence: usize,
        identity: &str,
    ) -> Option<String> {
        self.occurrences
            .get(&(component.to_string(), occurrence))
            .and_then(|m| m.get(ctx, &identity.to_string()))
    }

    /// Reactive ordered item identities for a component occurrence.
    pub fn item_ids(&self, ctx: &Context, component: &str, occurrence: usize) -> Vec<String> {
        self.occurrences
            .get(&(component.to_string(), occurrence))
            .map(|m| m.keys(ctx))
            .unwrap_or_default()
    }

    /// Incrementally update this tree from `old_doc` to `new_doc`, using the
    /// document diff + apply path instead of rebuilding every occurrence.
    pub fn update_to(&mut self, ctx: &Context, old_doc: &str, new_doc: &str) {
        for diff in diff_document(old_doc, new_doc) {
            self.apply(ctx, &diff);
        }

        let new_occurrences: std::collections::HashSet<(String, usize)> = project_document(new_doc)
            .into_iter()
            .map(|occ| (occ.component, occ.occurrence))
            .collect();
        let existing: Vec<(String, usize)> = self.occurrences.keys().cloned().collect();
        for (component, occurrence) in existing {
            if !new_occurrences.contains(&(component.clone(), occurrence)) {
                self.occurrences.remove(&(component.clone(), occurrence));
                self.root
                    .remove_child(ctx, &format!("{component}:{occurrence}"));
            }
        }
    }

    /// A small agent-doc semantic query over the reactive tree: unresolved
    /// prompt counts per subtree, memoized by lazily's `SemTree`.
    pub fn unresolved_prompt_counts(&self, ctx: &Context) -> SemTree<String, usize> {
        SemTree::build(ctx, &self.root, |value: &String, kids: &[usize]| {
            unresolved_prompt_count(value) + kids.iter().sum::<usize>()
        })
    }

    /// Apply a component diff's minimal ops to the corresponding occurrence's
    /// item cells, driving the reactive tree to the new shape with minimal
    /// invalidation (stable items untouched, moves atomic, only changed values
    /// rewritten). Keeps the [`SourceTree`] children in sync with the [`SourceMap`].
    pub fn apply(&mut self, ctx: &Context, diff: &ComponentDiff) {
        let occ_key = (diff.component.clone(), diff.occurrence);
        let occ_id = format!("{}:{}", diff.component, diff.occurrence);
        let occ_node = self
            .root
            .child(&occ_id)
            .unwrap_or_else(|| self.root.insert_child(ctx, occ_id.clone(), String::new()));
        let map = self
            .occurrences
            .entry(occ_key)
            .or_insert_with(|| SourceMap::new(ctx));
        apply_to_map(ctx, map, &diff.ops);
        apply_to_tree(ctx, &occ_node, &diff.ops);
    }
}

/// `Send + Sync` live-session companion to [`DocumentCellTree`].
///
/// The projection is designed to live inside a relay hub and share that hub's
/// [`ThreadSafeContext`]. [`Self::update_to`] applies per-node deltas and reports
/// whether semantic slots must be rebuilt because the document gained a node.
pub struct ThreadSafeDocumentCellTree {
    root: ThreadSafeSourceTree<String, String>,
    occurrences: std::collections::HashMap<(String, usize), ThreadSafeSourceMap<String, String>>,
}

impl ThreadSafeDocumentCellTree {
    /// Build a thread-safe reactive projection from one document revision.
    pub fn from_document(ctx: &ThreadSafeContext, doc: &str) -> Self {
        let root = ThreadSafeSourceTree::leaf(ctx, String::new(), String::new());
        let mut occurrences = std::collections::HashMap::new();
        for occurrence in project_document(doc) {
            let occurrence_id = format!("{}:{}", occurrence.component, occurrence.occurrence);
            let occurrence_node = root.insert_child(ctx, occurrence_id.clone(), String::new());
            let map = ThreadSafeSourceMap::new(ctx);
            for (key, value) in &occurrence.items {
                let identity = node_key_identity(key).to_string();
                occurrence_node.insert_child(ctx, identity.clone(), value.clone());
                map.set(ctx, identity, value.clone());
            }
            occurrences.insert((occurrence.component.clone(), occurrence.occurrence), map);
        }
        Self { root, occurrences }
    }

    /// Root handle for semantic derivations.
    pub fn root(&self) -> &ThreadSafeSourceTree<String, String> {
        &self.root
    }

    /// Reactively read a projected item value.
    pub fn item_value(
        &self,
        ctx: &ThreadSafeContext,
        component: &str,
        occurrence: usize,
        identity: &str,
    ) -> Option<String> {
        self.occurrences
            .get(&(component.to_string(), occurrence))
            .and_then(|map| map.observe(ctx, &identity.to_string()))
    }

    /// Reactively read ordered item identities for a component occurrence.
    pub fn item_ids(
        &self,
        ctx: &ThreadSafeContext,
        component: &str,
        occurrence: usize,
    ) -> Vec<String> {
        self.occurrences
            .get(&(component.to_string(), occurrence))
            .map(|map| map.keys(ctx))
            .unwrap_or_default()
    }

    /// Incrementally update the live tree. Returns `true` when a node was added
    /// and a semantic-tree rebuild is required to allocate its computed slot.
    pub fn update_to(&mut self, ctx: &ThreadSafeContext, old_doc: &str, new_doc: &str) -> bool {
        let mut semantic_rebuild_required = false;
        for diff in diff_document(old_doc, new_doc) {
            semantic_rebuild_required |= self.apply(ctx, &diff);
        }

        let new_occurrences: std::collections::HashSet<(String, usize)> = project_document(new_doc)
            .into_iter()
            .map(|occurrence| (occurrence.component, occurrence.occurrence))
            .collect();
        let existing: Vec<(String, usize)> = self.occurrences.keys().cloned().collect();
        for (component, occurrence) in existing {
            if !new_occurrences.contains(&(component.clone(), occurrence)) {
                self.occurrences.remove(&(component.clone(), occurrence));
                self.root
                    .remove_child(ctx, &format!("{component}:{occurrence}"));
            }
        }
        semantic_rebuild_required
    }

    /// Build the memoized unresolved-prompt count query.
    pub fn unresolved_prompt_counts(
        &self,
        ctx: &ThreadSafeContext,
    ) -> ThreadSafeSemTree<String, usize> {
        ThreadSafeSemTree::build(ctx, &self.root, |value: &String, children: &[usize]| {
            unresolved_prompt_count(value) + children.iter().sum::<usize>()
        })
    }

    /// Apply one component diff. The return value reports structural growth.
    pub fn apply(&mut self, ctx: &ThreadSafeContext, diff: &ComponentDiff) -> bool {
        let occurrence_key = (diff.component.clone(), diff.occurrence);
        let occurrence_id = format!("{}:{}", diff.component, diff.occurrence);
        let occurrence_existed = self.root.child(&occurrence_id).is_some();
        let occurrence_node = self.root.child(&occurrence_id).unwrap_or_else(|| {
            self.root
                .insert_child(ctx, occurrence_id.clone(), String::new())
        });
        let map = self
            .occurrences
            .entry(occurrence_key)
            .or_insert_with(|| ThreadSafeSourceMap::new(ctx));
        for operation in &diff.ops {
            match operation {
                DiffOp::Remove { key } => {
                    map.remove(ctx, key);
                }
                DiffOp::Insert { key, value, index } => {
                    map.set(ctx, key.clone(), value.clone());
                    map.move_to(ctx, key, *index);
                }
                DiffOp::Move { key, to } => {
                    map.move_to(ctx, key, *to);
                }
                DiffOp::Update { key, value } => {
                    map.set(ctx, key.clone(), value.clone());
                }
            }
        }
        apply_to_thread_safe_tree(ctx, &occurrence_node, &diff.ops);
        !occurrence_existed
            || diff
                .ops
                .iter()
                .any(|operation| matches!(operation, DiffOp::Insert { .. }))
    }
}

fn unresolved_prompt_count(value: &str) -> usize {
    value
        .lines()
        .filter(|line| line.contains("[#") && !line.contains("~~"))
        .count()
}

#[cfg(test)]
#[path = "document_cell_repeat_scope_tests.rs"]
mod repeat_scope_tests;

#[cfg(test)]
#[path = "document_cell_twin_sibling_tests.rs"]
mod twin_sibling_tests;

#[cfg(test)]
#[path = "document_cell_promotion_rekey_tests.rs"]
mod promotion_rekey_tests;

#[cfg(test)]
mod tests {
    use super::*;

    /// `#queueorphansub`: a queue tree root and its descendants are one
    /// structural deletion unit. Neither merge side may remove only the root
    /// and leave its still-live descendants at the component edge.
    #[test]
    fn queue_merge_never_orphans_descendants_when_one_side_drops_the_root() {
        let doc = |rows: &str| {
            format!(
                "## Contracts <!-- agent:run id=\"haiven-contracts-prs\" subagents keep -->\n{rows}<!-- /agent:run -->\n"
            )
        };
        let rooted = concat!(
            "- ### https://github.com/haiven-dev/haiven-contracts/pull/206\n",
            "  - %% ci(promotion): keep an sdk-dev to main pull request open %%\n",
            "  - %% closed %%\n",
            "  - Close this PR. We will no longer have the sdk-dev branch on haiven-contracts\n",
        );
        let orphaned = concat!(
            "  - %% ci(promotion): keep an sdk-dev to main pull request open %%\n",
            "  - %% closed %%\n",
            "  - Close this PR. We will no longer have the sdk-dev branch on haiven-contracts\n",
        );
        let base = doc(rooted);

        for (agent, operator) in [(doc(orphaned), base.clone()), (base.clone(), doc(orphaned))] {
            for engine in [crate::MergeEngine::Cell, crate::MergeEngine::Semantic] {
                let outcome = crate::merge(crate::MergeRequest {
                    base: &base,
                    agent: &agent,
                    operator: &operator,
                    engine,
                });
                assert!(!outcome.fell_back, "fixture must exercise {engine:?}");
                assert_eq!(
                    outcome.merged_doc, base,
                    "a partial root deletion must not orphan the surviving subtree ({engine:?})"
                );
            }
        }

        // The guard is structural, not a blanket deletion veto: removing the
        // complete tree from the operator side still removes it.
        for engine in [crate::MergeEngine::Cell, crate::MergeEngine::Semantic] {
            let empty = doc("");
            let outcome = crate::merge(crate::MergeRequest {
                base: &base,
                agent: &base,
                operator: &empty,
                engine,
            });
            assert_eq!(
                outcome.merged_doc, empty,
                "whole-tree deletion ({engine:?})"
            );
        }
    }

    /// `#queuerowworkidentity` compatibility: the per-cell CRDT keys list
    /// children through `list_item_key`, which already skips the owner
    /// annotation and strips lifecycle markers. A claimed row, its
    /// re-projections, and its struck copy keep ONE persisted cell key, and
    /// that key is the one existing replicas hold (`queue:0:id:<id>` /
    /// `queue:0:txt:<work text>`), so the overlay identity change needs no
    /// replica migration.
    #[test]
    fn queuerowworkidentity_cell_keys_are_stable_across_claim_and_strike() {
        let key = |row: &str| {
            let doc = format!("<!-- agent:queue -->\n- {row}\n<!-- /agent:queue -->\n");
            let occ = project_document(&doc)
                .into_iter()
                .find(|occ| occ.component == "queue")
                .unwrap();
            assert_eq!(occ.items.len(), 1, "{row:?}");
            node_key_identity(&occ.items[0].0).to_string()
        };
        for row in [
            "do [#foo]",
            "☑️ [#subagent:x#1] do [#foo]",
            "🔄 [#subagent:x#1] do [#foo]",
            "~~do [#foo]~~",
        ] {
            assert_eq!(key(row), "queue:0:id:foo", "{row:?}");
        }
        for row in [
            "fix the parser",
            "☑️ [#subagent:x#1] fix the parser",
            "~~fix the parser~~",
        ] {
            assert_eq!(key(row), "queue:0:txt:fix the parser", "{row:?}");
        }
    }

    const DOC: &str = "\
---
agent_doc_format: template
---
<!-- agent:queue -->
- do [#alpha] first task
- do [#beta] second task
- do [#gamma] third task
<!-- /agent:queue -->
<!-- agent:backlog -->
- [#one] backlog item one
- [#two] backlog item two
<!-- /agent:backlog -->
";

    fn queue_diff(diffs: &[ComponentDiff]) -> &ComponentDiff {
        diffs
            .iter()
            .find(|d| d.component == "queue")
            .expect("queue diff present")
    }

    #[test]
    fn project_keys_use_component_occurrence_item_index_scheme() {
        let occs = project_document(DOC);
        let queue = occs
            .iter()
            .find(|o| o.component == "queue")
            .expect("queue projected");
        assert_eq!(queue.occurrence, 0);
        let keys: Vec<&str> = queue.items.iter().map(|(k, _)| k.as_str()).collect();
        // component:occurrence:item-id:index — item-id is the durable `id:<id>`.
        assert_eq!(keys[0], "queue:0:id:alpha:0");
        assert_eq!(keys[1], "queue:0:id:beta:1");
        assert_eq!(keys[2], "queue:0:id:gamma:2");
    }

    #[test]
    fn document_cell_mutations_render_only_target_component() {
        let updated = apply_document_cell_mutation(
            DOC,
            &DocumentCellMutation::Set {
                component: "queue".into(),
                occurrence: 0,
                identity: "queue:0:id:alpha".into(),
                value: "- do [#alpha] updated task\n".into(),
            },
        )
        .unwrap();
        assert!(updated.contains("- do [#alpha] updated task\n"));
        assert!(updated.contains("agent_doc_format: template"));
        assert!(updated.contains("- [#one] backlog item one\n"));

        let inserted = apply_document_cell_mutation(
            &updated,
            &DocumentCellMutation::Insert {
                component: "queue".into(),
                occurrence: 0,
                identity: "queue:0:id:delta".into(),
                value: "- do [#delta] inserted task\n".into(),
                index: 1,
            },
        )
        .unwrap();
        let queue = project_document(&inserted)
            .into_iter()
            .find(|occ| occ.component == "queue")
            .unwrap();
        let ids = queue
            .items
            .iter()
            .map(|(key, _)| node_key_identity(key).to_string())
            .collect::<Vec<_>>();
        assert_eq!(
            ids,
            vec![
                "queue:0:id:alpha",
                "queue:0:id:delta",
                "queue:0:id:beta",
                "queue:0:id:gamma"
            ]
        );

        let moved = apply_document_cell_mutation(
            &inserted,
            &DocumentCellMutation::Move {
                component: "queue".into(),
                occurrence: 0,
                identity: "queue:0:id:gamma".into(),
                to: 0,
            },
        )
        .unwrap();
        assert!(
            moved.find("[#gamma]").unwrap() < moved.find("[#alpha]").unwrap(),
            "move should only reorder keyed queue cells"
        );

        let removed = apply_document_cell_mutation(
            &moved,
            &DocumentCellMutation::Remove {
                component: "queue".into(),
                occurrence: 0,
                identity: "queue:0:id:delta".into(),
            },
        )
        .unwrap();
        assert!(!removed.contains("[#delta]"));
        assert!(removed.contains("<!-- agent:backlog -->\n"));
        assert!(removed.contains("- [#two] backlog item two\n"));
    }

    /// sdk-dev.md: an annotation update that supplies only the visible row
    /// glued the following rows' markers onto the prompt
    /// (`📥`, a run of `⚠️`, then `☑️` and the preset/effect cell).
    #[test]
    fn prompt_item_annotation_update_preserves_neighbor_boundaries() {
        let doc = concat!(
            "<!-- agent:queue -->\n",
            "  - ⚠️🚧 [#subagent:lyraglue#1] The Release Please version should match the haiven-sdk-unreal-lyra version. [#q-bfd03d83022f]\n",
            "  - 📥 verify the release branch [#q-inbox]\n",
            "  - ⚠️ investigate the warning [#q-warning]\n",
            "  - ☑️ #address then #adversarial-pr ⟦effect:2⟧ [#q-1b7647b9a119]\n",
            "<!-- /agent:queue -->\n",
        );
        let updated = apply_document_cell_mutation(
            doc,
            &DocumentCellMutation::Set {
                component: "queue".into(),
                occurrence: 0,
                identity: "queue:0:id:q-bfd03d83022f".into(),
                // Annotation-only callers may provide the updated row without
                // the source cell's trailing line boundary.
                value: "  - ⚠️🚧 [#subagent:lyraglue#2] The Release Please version should match the haiven-sdk-unreal-lyra version. [#q-bfd03d83022f]".into(),
            },
        )
        .unwrap();

        assert!(
            updated.contains("[#q-bfd03d83022f]\n  - 📥"),
            "the inbox row was concatenated onto the annotated row:\n{updated}"
        );
        assert!(
            !updated.contains("[#q-bfd03d83022f]📥")
                && !updated.contains("[#q-bfd03d83022f]  - 📥"),
            "queue markers were glued onto the prompt item:\n{updated}"
        );
        assert!(
            updated.contains("[#q-inbox]\n  - ⚠️") && updated.contains("[#q-warning]\n  - ☑️"),
            "neighboring lifecycle-marker rows lost their boundaries:\n{updated}"
        );
        assert!(
            updated.contains("☑️ #address then #adversarial-pr ⟦effect:2⟧ [#q-1b7647b9a119]\n"),
            "the preset and effect cell were glued onto the annotated row:\n{updated}"
        );
    }

    #[test]
    fn reorder_yields_moves_not_replace() {
        // Move gamma to the top: a pure reorder.
        let reordered = DOC.replace(
            "- do [#alpha] first task\n- do [#beta] second task\n- do [#gamma] third task\n",
            "- do [#gamma] third task\n- do [#alpha] first task\n- do [#beta] second task\n",
        );
        let diffs = diff_document(DOC, &reordered);
        let q = queue_diff(&diffs);
        assert!(
            q.ops.iter().all(|op| matches!(op, DiffOp::Move { .. })),
            "pure reorder must be moves only, not remove+insert: {:?}",
            q.ops
        );
        assert!(!q.ops.is_empty(), "reorder must produce at least one move");
        assert!(q.ops.iter().all(|op| matches!(op, DiffOp::Move { .. })),);
    }

    #[test]
    fn insert_one_item_yields_single_insert() {
        let added = DOC.replace(
            "- do [#gamma] third task\n",
            "- do [#gamma] third task\n- do [#delta] fourth task\n",
        );
        let diffs = diff_document(DOC, &added);
        let q = queue_diff(&diffs);
        let inserts: Vec<_> = q
            .ops
            .iter()
            .filter(|op| matches!(op, DiffOp::Insert { .. }))
            .collect();
        assert_eq!(inserts.len(), 1, "exactly one insert: {:?}", q.ops);
        assert!(matches!(
            inserts[0],
            DiffOp::Insert { key, .. } if key == "queue:0:id:delta"
        ));
        // No spurious removes/updates on the siblings.
        assert!(
            !q.ops
                .iter()
                .any(|op| matches!(op, DiffOp::Remove { .. } | DiffOp::Update { .. })),
            "insert must not touch siblings: {:?}",
            q.ops
        );
    }

    #[test]
    fn remove_one_item_yields_single_remove() {
        let removed = DOC.replace("- do [#beta] second task\n", "");
        let diffs = diff_document(DOC, &removed);
        let q = queue_diff(&diffs);
        let removes: Vec<_> = q
            .ops
            .iter()
            .filter(|op| matches!(op, DiffOp::Remove { .. }))
            .collect();
        assert_eq!(removes.len(), 1, "exactly one remove: {:?}", q.ops);
        assert!(matches!(
            removes[0],
            DiffOp::Remove { key } if key == "queue:0:id:beta"
        ));
    }

    #[test]
    fn operator_queue_delete_wins_over_agent_update() {
        let ours = DOC.replace(
            "- do [#beta] second task\n",
            "- ~~do [#beta] second task~~\n",
        );
        let theirs = DOC.replace("- do [#beta] second task\n", "");

        let outcome = merge_3way(DOC, &ours, &theirs);

        assert!(!outcome.fell_back, "cell merge should handle queue delete");
        assert!(
            outcome.conflicts.is_empty(),
            "authoritative operator delete is not a conflict: {:?}",
            outcome.conflicts
        );
        assert!(
            !outcome.merged_text.contains("[#beta]"),
            "operator-deleted queue item must not be resurrected:\n{}",
            outcome.merged_text
        );
        assert!(outcome.merged_text.contains("[#alpha]"));
        assert!(outcome.merged_text.contains("[#gamma]"));
    }

    /// `#keepqueueitems`: agent-doc must not delete a queue row the operator
    /// still has when the queue is marked `keep` or `loop`. Striking a
    /// completed row stays allowed. Only the operator may delete the row.
    #[test]
    fn keep_queue_agent_omission_does_not_delete_operator_rows() {
        let struck = "\
- ### ~~https://github.com/example/repo/pull/845 [#q-62ea184e8c7d]~~
  - %% feat(auth): let the mobile app finish SSO sign-in %%
- ### ~~#review https://github.com/example/repo/pull/845~~
";
        let live = "- still running [#q-live]\n";
        let run = |attrs: &str, body: &str| {
            format!(
                "## haiven-api-prs <!-- agent:run id=\"haiven-api-prs\" {attrs} -->\n{body}<!-- /agent:run -->\n"
            )
        };
        let history = [
            "~~https://github.com/example/repo/pull/845 [#q-62ea184e8c7d]~~",
            "%% feat(auth): let the mobile app finish SSO sign-in %%",
            "~~#review https://github.com/example/repo/pull/845~~",
        ];

        let base = run("subagents keep", struck);
        let ours = run("subagents keep", "");
        let theirs = run("subagents presets=\"#push\" keep", struck);
        let mut emptied = history.to_vec();
        emptied.push("presets=\"#push\"");
        assert_queue_rows("emptied keep queue", &base, &ours, &theirs, &emptied, &[]);

        let base = run("subagents keep", &format!("{struck}{live}"));
        let ours = run("subagents keep", live);
        let theirs = run(
            "subagents presets=\"#push\" keep",
            &format!("{struck}{live}"),
        );
        let mut partial = history.to_vec();
        partial.push("[#q-live]");
        partial.push("presets=\"#push\"");
        assert_queue_rows("partial omission", &base, &ours, &theirs, &partial, &[]);

        let kept_only = "\
- ### ~~https://github.com/example/repo/pull/845 [#q-62ea184e8c7d]~~
  - %% feat(auth): let the mobile app finish SSO sign-in %%
";
        let base = run("subagents keep", struck);
        let ours = base.clone();
        let theirs = run("subagents keep", kept_only);
        assert_queue_rows(
            "operator delete",
            &base,
            &ours,
            &theirs,
            &[
                "~~https://github.com/example/repo/pull/845 [#q-62ea184e8c7d]~~",
                "%% feat(auth): let the mobile app finish SSO sign-in %%",
            ],
            &["~~#review https://github.com/example/repo/pull/845~~"],
        );

        let base = run("subagents", struck);
        let ours = run("subagents", "");
        let theirs = base.clone();
        assert_queue_rows(
            "no keep",
            &base,
            &ours,
            &theirs,
            &[],
            &["[#q-62ea184e8c7d]", "#review"],
        );

        let base = run("subagents keeps", struck);
        let ours = run("subagents keeps", "");
        let theirs = base.clone();
        assert_queue_rows(
            "keeps typo",
            &base,
            &ours,
            &theirs,
            &[],
            &["[#q-62ea184e8c7d]"],
        );

        let base = run("keep=true", struck);
        let ours = run("keep=true", "");
        let theirs = base.clone();
        assert_queue_rows(
            "keep=true",
            &base,
            &ours,
            &theirs,
            &[
                "~~https://github.com/example/repo/pull/845 [#q-62ea184e8c7d]~~",
                "%% feat(auth): let the mobile app finish SSO sign-in %%",
            ],
            &[],
        );

        let loop_doc = |body: &str| {
            format!("<!-- agent:loop id=\"nightly\" -->\n{body}<!-- /agent:loop -->\n")
        };
        let base = loop_doc(struck);
        let ours = loop_doc("");
        let theirs = base.clone();
        assert_queue_rows(
            "agent:loop",
            &base,
            &ours,
            &theirs,
            &[
                "[#q-62ea184e8c7d]",
                "~~#review https://github.com/example/repo/pull/845~~",
            ],
            &[],
        );

        let base = "<!-- agent:queue keep -->\n- ~~do [#foo]~~\n<!-- /agent:queue -->\n";
        let ours = "<!-- agent:queue keep -->\n<!-- /agent:queue -->\n";
        let theirs =
            "<!-- agent:queue keep -->\n- 📥 [#subagent:x#1] do [#foo]\n<!-- /agent:queue -->\n";
        assert_queue_rows(
            "stale unstrike",
            base,
            ours,
            theirs,
            &["~~do [#foo]~~"],
            &["📥"],
        );
    }

    fn assert_queue_rows(
        label: &str,
        base: &str,
        ours: &str,
        theirs: &str,
        present: &[&str],
        absent: &[&str],
    ) {
        let cell = merge_3way(base, ours, theirs);
        assert!(
            !cell.fell_back,
            "{label} cell fell back:\n{}",
            cell.merged_text
        );
        expect_rows(label, "cell", &cell.merged_text, present, absent);

        let semantic = crate::document_cell_merge::document_cell_merge(base, ours, theirs);
        expect_rows(label, "semantic", &semantic.merged_doc, present, absent);

        let base_state = crate::crdt::CrdtDoc::from_text(base).encode_state();
        let legacy = crate::crdt::merge_by_component(Some(&base_state), ours, theirs)
            .unwrap_or_else(|err| panic!("{label} legacy merge failed: {err}"));
        expect_rows(label, "legacy", &legacy, present, absent);
    }

    fn expect_rows(label: &str, engine: &str, merged: &str, present: &[&str], absent: &[&str]) {
        for needle in present {
            assert!(
                merged.contains(needle),
                "{label} {engine} missing {needle}:\n{merged}"
            );
        }
        for needle in absent {
            assert!(
                !merged.contains(needle),
                "{label} {engine} still has {needle}:\n{merged}"
            );
        }
    }

    #[test]
    fn single_item_edit_yields_one_update_isolated() {
        // Edit only beta's text; its `#id` key is stable across the edit.
        let edited = DOC.replace(
            "- do [#beta] second task\n",
            "- do [#beta] second task EDITED\n",
        );
        let diffs = diff_document(DOC, &edited);
        let q = queue_diff(&diffs);
        assert_eq!(
            q.ops.len(),
            1,
            "exactly one op for a single-item edit: {:?}",
            q.ops
        );
        match &q.ops[0] {
            DiffOp::Update { key, value } => {
                assert_eq!(key, "queue:0:id:beta");
                assert!(value.contains("EDITED"));
            }
            other => panic!("expected a single Update, got {other:?}"),
        }
        // Per-cell isolation: alpha and gamma produced no ops at all.
        assert!(
            !q.ops.iter().any(|op| {
                let k = match op {
                    DiffOp::Update { key, .. }
                    | DiffOp::Move { key, .. }
                    | DiffOp::Remove { key } => key.as_str(),
                    DiffOp::Insert { key, .. } => key.as_str(),
                };
                k.contains("alpha") || k.contains("gamma")
            }),
            "sibling items must be untouched: {:?}",
            q.ops
        );
    }

    #[test]
    fn cross_component_isolation() {
        // Edit only a queue item; backlog must produce no ops (no cross-splice).
        let edited = DOC.replace(
            "- do [#alpha] first task\n",
            "- do [#alpha] first task CHANGED\n",
        );
        let diffs = diff_document(DOC, &edited);
        assert!(
            diffs.iter().all(|d| d.component != "backlog"),
            "an edit in queue must produce no ops for backlog: {diffs:?}"
        );
        // And the queue diff is exactly one Update.
        let q = queue_diff(&diffs);
        assert_eq!(q.ops.len(), 1);
        assert!(matches!(&q.ops[0], DiffOp::Update { key, .. } if key == "queue:0:id:alpha"));
    }

    #[test]
    fn reactive_tree_single_edit_spares_sibling_cell() {
        let ctx = Context::new();
        let mut tree = DocumentCellTree::from_document(&ctx, DOC);

        // A reader of the STABLE sibling alpha's value.
        let alpha_view = {
            let tree_ids = tree.item_value(&ctx, "queue", 0, "queue:0:id:alpha");
            assert!(tree_ids.is_some());
            ctx.computed({
                let map = tree
                    .occurrences
                    .get(&("queue".to_string(), 0))
                    .unwrap()
                    .clone();
                move |ctx| {
                    map.get(ctx, &"queue:0:id:alpha".to_string())
                        .unwrap_or_default()
                }
            })
        };
        let _ = ctx.get(&alpha_view);
        assert!(ctx.is_set(&alpha_view));

        // Edit only beta and apply its diff.
        let edited = DOC.replace(
            "- do [#beta] second task\n",
            "- do [#beta] second task EDITED\n",
        );
        let diffs = diff_document(DOC, &edited);
        for d in &diffs {
            tree.apply(&ctx, d);
        }

        // beta's cell updated…
        assert!(
            tree.item_value(&ctx, "queue", 0, "queue:0:id:beta")
                .unwrap()
                .contains("EDITED")
        );
        // …and alpha's value reader stayed cached (per-cell isolation).
        assert!(
            ctx.is_set(&alpha_view),
            "sibling value cell must not be invalidated by a per-item edit"
        );
    }

    #[test]
    fn reactive_tree_reorder_keeps_membership_cached() {
        let ctx = Context::new();
        let mut tree = DocumentCellTree::from_document(&ctx, DOC);
        let occ_node = tree.root().child(&"queue:0".to_string()).unwrap();
        let len_view = {
            let node = occ_node.clone();
            ctx.computed(move |ctx| node.len(ctx))
        };
        assert_eq!(ctx.get(&len_view), 3);

        let reordered = DOC.replace(
            "- do [#alpha] first task\n- do [#beta] second task\n- do [#gamma] third task\n",
            "- do [#gamma] third task\n- do [#alpha] first task\n- do [#beta] second task\n",
        );
        let diffs = diff_document(DOC, &reordered);
        for d in &diffs {
            tree.apply(&ctx, d);
        }
        // Order changed…
        assert_eq!(
            tree.item_ids(&ctx, "queue", 0),
            vec![
                "queue:0:id:gamma".to_string(),
                "queue:0:id:alpha".to_string(),
                "queue:0:id:beta".to_string(),
            ]
        );
        // …but membership count reader stayed cached (pure reorder).
        assert!(
            ctx.is_set(&len_view),
            "a pure reorder must not invalidate the membership-count reader"
        );
        assert_eq!(ctx.get(&len_view), 3);
    }

    type TreeSnapshot = Vec<(String, usize, Vec<(String, String)>)>;

    fn tree_snapshot(ctx: &Context, tree: &DocumentCellTree) -> TreeSnapshot {
        let mut occurrences: Vec<(String, usize)> = tree.occurrences.keys().cloned().collect();
        occurrences.sort();
        occurrences
            .into_iter()
            .map(|(component, occurrence)| {
                let map = tree
                    .occurrences
                    .get(&(component.clone(), occurrence))
                    .expect("occurrence map present");
                let map_items: Vec<(String, String)> = map
                    .keys(ctx)
                    .into_iter()
                    .map(|id| {
                        let value = map.get(ctx, &id).expect("mapped value present");
                        (id, value)
                    })
                    .collect();
                let occ_id = format!("{component}:{occurrence}");
                let occ_node = tree.root().child(&occ_id).expect("occurrence node present");
                assert_eq!(
                    occ_node.child_ids(ctx),
                    map_items
                        .iter()
                        .map(|(id, _)| id.clone())
                        .collect::<Vec<_>>(),
                    "SourceTree child order must match SourceMap order for {occ_id}"
                );
                for (id, value) in &map_items {
                    assert_eq!(
                        occ_node.child(id).expect("child present").get(ctx),
                        *value,
                        "SourceTree child value must match SourceMap value for {id}"
                    );
                }
                (component, occurrence, map_items)
            })
            .collect()
    }

    fn assert_incremental_matches_rebuild(ctx: &Context, tree: &DocumentCellTree, doc: &str) {
        let rebuilt = DocumentCellTree::from_document(ctx, doc);
        assert_eq!(tree_snapshot(ctx, tree), tree_snapshot(ctx, &rebuilt));
    }

    fn eager_unresolved_prompt_count(doc: &str) -> usize {
        project_document(doc)
            .into_iter()
            .flat_map(|occ| occ.items.into_iter().map(|(_, value)| value))
            .map(|value| unresolved_prompt_count(&value))
            .sum()
    }

    #[test]
    fn update_to_matches_rebuild_across_revisions() {
        let ctx = Context::new();
        let mut tree = DocumentCellTree::from_document(&ctx, DOC);
        let mut old = DOC.to_string();

        let rev1 = old.replace(
            "- do [#beta] second task\n",
            "- do [#beta] second task EDITED\n",
        );
        let rev2 = rev1.replace(
            "- do [#alpha] first task\n- do [#beta] second task EDITED\n- do [#gamma] third task\n",
            "- do [#gamma] third task\n- do [#alpha] first task\n- do [#beta] second task EDITED\n",
        );
        let rev3 = format!(
            "{rev2}<!-- agent:review -->\n- do [#review] inspect\n<!-- /agent:review -->\n"
        );
        let rev4 = rev3.replace(
            "<!-- agent:backlog -->\n- [#one] backlog item one\n- [#two] backlog item two\n<!-- /agent:backlog -->\n",
            "",
        );
        let rev5 = rev4
            .replace(
                "- do [#alpha] first task\n",
                "- do [#alpha] first task CHANGED\n",
            )
            .replace(
                "- do [#review] inspect\n",
                "- do [#review] inspect EDITED\n",
            );

        for new_doc in [rev1, rev2, rev3, rev4, rev5] {
            tree.update_to(&ctx, &old, &new_doc);
            assert_incremental_matches_rebuild(&ctx, &tree, &new_doc);
            old = new_doc;
        }
    }

    #[test]
    fn sem_tree_unresolved_prompt_counts_are_subtree_scoped() {
        use std::cell::Cell as StdCell;
        use std::rc::Rc;

        let ctx = Context::new();
        let mut tree = DocumentCellTree::from_document(&ctx, DOC);
        let counts = tree.unresolved_prompt_counts(&ctx);
        assert_eq!(counts.value(&ctx), eager_unresolved_prompt_count(DOC));
        assert_eq!(counts.node_value(&ctx, &"queue:0".to_string()), Some(3));
        assert_eq!(counts.node_value(&ctx, &"backlog:0".to_string()), Some(2));

        let queue_alpha_calls = Rc::new(StdCell::new(0usize));
        let backlog_one_calls = Rc::new(StdCell::new(0usize));
        let probe = SemTree::build(&ctx, tree.root(), {
            let queue_alpha_calls = Rc::clone(&queue_alpha_calls);
            let backlog_one_calls = Rc::clone(&backlog_one_calls);
            move |value: &String, kids: &[usize]| {
                if value.contains("#alpha") {
                    queue_alpha_calls.set(queue_alpha_calls.get() + 1);
                }
                if value.contains("#one") {
                    backlog_one_calls.set(backlog_one_calls.get() + 1);
                }
                unresolved_prompt_count(value) + kids.iter().sum::<usize>()
            }
        });

        assert_eq!(probe.value(&ctx), 5);
        let queue_alpha_baseline = queue_alpha_calls.get();
        let backlog_one_baseline = backlog_one_calls.get();
        assert_eq!(probe.value(&ctx), 5);
        assert_eq!(
            queue_alpha_calls.get(),
            queue_alpha_baseline,
            "memoized re-read must not recompute queue leaf"
        );
        assert_eq!(
            backlog_one_calls.get(),
            backlog_one_baseline,
            "memoized re-read must not recompute backlog leaf"
        );

        let backlog_slot = probe.node(&"backlog:0".to_string()).unwrap();
        let edited = DOC.replace(
            "- do [#alpha] first task\n",
            "- ~~do [#alpha] first task~~\n",
        );
        tree.update_to(&ctx, DOC, &edited);
        assert!(
            ctx.is_set(&backlog_slot),
            "editing queue must not invalidate the backlog semantic subtree"
        );
        assert_eq!(probe.node_value(&ctx, &"queue:0".to_string()), Some(2));
        assert_eq!(probe.node_value(&ctx, &"backlog:0".to_string()), Some(2));
        assert_eq!(queue_alpha_calls.get(), queue_alpha_baseline + 1);
        assert_eq!(
            backlog_one_calls.get(),
            backlog_one_baseline,
            "backlog semantic leaf must stay cached after a queue edit"
        );

        let updated_counts = tree.unresolved_prompt_counts(&ctx);
        assert_eq!(
            updated_counts.value(&ctx),
            eager_unresolved_prompt_count(&edited)
        );
    }

    #[test]
    fn thread_safe_tree_updates_live_semantics_and_reports_structural_growth() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<ThreadSafeDocumentCellTree>();

        let ctx = ThreadSafeContext::new();
        let mut tree = ThreadSafeDocumentCellTree::from_document(&ctx, DOC);
        let counts = tree.unresolved_prompt_counts(&ctx);
        assert_eq!(counts.value(&ctx), eager_unresolved_prompt_count(DOC));
        assert_eq!(counts.node_value(&ctx, &"queue:0".to_string()), Some(3));
        assert_eq!(counts.node_value(&ctx, &"backlog:0".to_string()), Some(2));

        let backlog_slot = counts.node(&"backlog:0".to_string()).unwrap();
        let edited = DOC.replace(
            "- do [#alpha] first task\n",
            "- ~~do [#alpha] first task~~\n",
        );
        assert!(
            !tree.update_to(&ctx, DOC, &edited),
            "a value-only edit must preserve the semantic slot topology"
        );
        assert_eq!(counts.node_value(&ctx, &"queue:0".to_string()), Some(2));
        assert!(
            ctx.is_set(&backlog_slot),
            "queue editing must leave the backlog semantic subtree cached"
        );

        let grown = format!(
            "{edited}<!-- agent:review -->\n- do [#review] inspect\n<!-- /agent:review -->\n"
        );
        assert!(
            tree.update_to(&ctx, &edited, &grown),
            "a new occurrence must request semantic slot rebuilding"
        );
        let rebuilt_counts = tree.unresolved_prompt_counts(&ctx);
        assert_eq!(
            rebuilt_counts.value(&ctx),
            eager_unresolved_prompt_count(&grown)
        );
        assert_eq!(
            rebuilt_counts.node_value(&ctx, &"review:0".to_string()),
            Some(1)
        );
    }

    // ----- 3-way per-cell merge (`merge_3way`) -----------------------------

    /// Serialize the env-var-mutating tests: `AGENT_DOC_CELL_MERGE` is
    /// process-global, so parallel tests that set/remove it would race. Reuses the
    /// crate-wide lock so `crdt` flag tests serialize against these too.
    use super::CELL_MERGE_ENV_LOCK as ENV_LOCK;

    const BASE3: &str = "\
---
agent_doc_format: template
---
<!-- agent:queue -->
- do [#alpha] first task
- do [#beta] second task
- do [#gamma] third task
<!-- /agent:queue -->
<!-- agent:exchange -->
### Re: earlier
prior response.
<!-- /agent:exchange -->
";

    #[test]
    fn concurrent_edits_to_different_items_both_land_no_conflict() {
        // ours edits alpha, theirs edits gamma — different items, same component.
        let ours = BASE3.replace(
            "- do [#alpha] first task\n",
            "- do [#alpha] first task OURS\n",
        );
        let theirs = BASE3.replace(
            "- do [#gamma] third task\n",
            "- do [#gamma] third task THEIRS\n",
        );
        let out = merge_3way(BASE3, &ours, &theirs);
        assert!(!out.fell_back, "should not fall back");
        assert!(out.conflicts.is_empty(), "no conflict: {:?}", out.conflicts);
        assert!(out.merged_text.contains("first task OURS"));
        assert!(out.merged_text.contains("third task THEIRS"));
        // beta untouched, no splice.
        assert!(out.merged_text.contains("- do [#beta] second task\n"));
    }

    #[test]
    fn concurrent_edits_to_different_components_both_land() {
        // ours edits the queue, theirs edits the exchange — zero cross-component.
        let ours = BASE3.replace(
            "- do [#beta] second task\n",
            "- do [#beta] second task OURS\n",
        );
        let theirs = BASE3.replace("prior response.", "prior response. THEIRS");
        let out = merge_3way(BASE3, &ours, &theirs);
        assert!(!out.fell_back);
        assert!(out.conflicts.is_empty());
        assert!(out.merged_text.contains("second task OURS"));
        assert!(out.merged_text.contains("prior response. THEIRS"));
    }

    #[test]
    fn exchange_response_does_not_splice_into_queue() {
        // The classic corruption repro: one side appends a `### Re:` response,
        // the other edits a queue item. The response must NOT land inside queue.
        let with_response = BASE3.replace(
            "### Re: earlier\nprior response.\n",
            "### Re: earlier\nprior response.\n### Re: new prompt\nbrand new agent response.\n",
        );
        let edited_queue = BASE3.replace(
            "- do [#beta] second task\n",
            "- do [#beta] second task EDITED\n",
        );
        let out = merge_3way(BASE3, &with_response, &edited_queue);
        assert!(!out.fell_back, "should per-cell merge");
        // Locate the queue component body and assert the response is not in it.
        let q_open = out.merged_text.find("<!-- agent:queue -->").unwrap();
        let q_close = out.merged_text.find("<!-- /agent:queue -->").unwrap();
        let queue_body = &out.merged_text[q_open..q_close];
        assert!(
            !queue_body.contains("### Re:"),
            "exchange response spliced into queue body: {queue_body}"
        );
        // Both edits landed in their own components.
        assert!(out.merged_text.contains("brand new agent response."));
        assert!(out.merged_text.contains("second task EDITED"));
    }

    #[test]
    fn same_item_edited_both_sides_surfaces_conflict() {
        // Both sides edit beta to DIFFERENT text → a real conflict, not a blend.
        // queue is operator-owned (#provauth1/#provauth4), so the conflict
        // resolves THEIRS-wins (the operator's edit is authoritative) cleanly,
        // with the losing (ours) side not blended in-band.
        let _guard = ENV_LOCK.lock();
        let ours = BASE3.replace(
            "- do [#beta] second task\n",
            "- do [#beta] second task OURS-VERSION\n",
        );
        let theirs = BASE3.replace(
            "- do [#beta] second task\n",
            "- do [#beta] second task THEIRS-VERSION\n",
        );
        let out = merge_3way(BASE3, &ours, &theirs);
        assert!(!out.fell_back);
        assert_eq!(out.conflicts.len(), 1, "one conflict: {:?}", out.conflicts);
        let c = &out.conflicts[0];
        assert_eq!(c.component, "queue");
        assert_eq!(c.identity, "queue:0:id:beta");
        assert!(c.ours.contains("OURS-VERSION"));
        assert!(c.theirs.contains("THEIRS-VERSION"));
        // queue is operator-owned ⇒ theirs-wins; the chosen value is NOT a blend.
        assert!(c.chosen.contains("THEIRS-VERSION"));
        assert!(out.merged_text.contains("THEIRS-VERSION"));
        assert!(
            !out.merged_text.contains("OURS-VERSION"),
            "no fabricated blend: the losing ours value must not also appear"
        );
    }

    #[test]
    fn reorder_one_side_edit_other_side_compose() {
        // ours reorders (gamma to top), theirs edits alpha's text.
        let ours = BASE3.replace(
            "- do [#alpha] first task\n- do [#beta] second task\n- do [#gamma] third task\n",
            "- do [#gamma] third task\n- do [#alpha] first task\n- do [#beta] second task\n",
        );
        let theirs = BASE3.replace(
            "- do [#alpha] first task\n",
            "- do [#alpha] first task ALPHA-EDIT\n",
        );
        let out = merge_3way(BASE3, &ours, &theirs);
        assert!(!out.fell_back);
        assert!(out.conflicts.is_empty(), "reorder+edit compose cleanly");
        // The edit landed…
        assert!(out.merged_text.contains("first task ALPHA-EDIT"));
        // …and the order spine is theirs (live side) for a list component:
        // theirs kept base order alpha,beta,gamma, so the merged queue follows it.
        let q_open = out.merged_text.find("<!-- agent:queue -->").unwrap();
        let q_close = out.merged_text.find("<!-- /agent:queue -->").unwrap();
        let body = &out.merged_text[q_open..q_close];
        let pa = body.find("ALPHA-EDIT").unwrap();
        let pg = body.find("[#gamma]").unwrap();
        assert!(
            pa < pg,
            "theirs (live) order is the spine: alpha before gamma"
        );
    }

    #[test]
    fn structural_divergence_falls_back() {
        // theirs drops the exchange component entirely → unequal component set.
        let theirs = "\
---
agent_doc_format: template
---
<!-- agent:queue -->
- do [#alpha] first task
- do [#beta] second task
- do [#gamma] third task
<!-- /agent:queue -->
";
        let ours = BASE3.replace("- do [#alpha] first task\n", "- do [#alpha] first task X\n");
        let out = merge_3way(BASE3, &ours, theirs);
        assert!(out.fell_back, "structural divergence must fall back");
        assert!(out.merged_text.is_empty());

        let _guard = ENV_LOCK.lock();
        // And with the flag ON, the legacy crdt::merge path still returns a valid
        // doc for that input (the seam falls through transparently).
        // SAFETY: single-threaded test, restored immediately.
        unsafe {
            std::env::set_var(CELL_MERGE_ENV, "1");
        }
        let base_state = crate::crdt::CrdtDoc::from_text(BASE3).encode_state();
        let legacy = crate::crdt::merge_by_component(Some(&base_state), &ours, theirs).unwrap();
        unsafe {
            std::env::remove_var(CELL_MERGE_ENV);
        }
        assert!(legacy.contains("<!-- agent:queue -->"));
        assert!(legacy.contains("first task X"));
    }

    /// `#qcellmerge1` finalize-path isolation: when ours projects the `exchange`
    /// into keyed `### Re:` children (the agent placed a response) but theirs is
    /// still a single whole-body item carrying a live prompt + the stale boundary
    /// (no `### Re:` yet), the keyed compose would weave theirs' body in verbatim
    /// alongside ours' items — duplicating the prompt and keeping the stale
    /// `<!-- agent:boundary:base1234 -->` marker that ours replaced. The
    /// splittability-mismatch guard must run the legacy whole-component leaf merge
    /// locally, without falling unrelated operator-owned cells back to a flat CRDT.
    /// `#dupwrite2` (reported by `#pipeprompt`): the operator rewrites a
    /// nested row that has children while the agent left it alone, or only
    /// re-marked another row. One copy of the row, under its parent, with its
    /// child; the agent's marker lands.
    #[test]
    fn dupwrite2_operator_rewrite_of_a_nested_parent_keeps_one_copy() {
        let doc = |first: &str, row: &str| {
            format!(
                "<!-- agent:exchange patch=append -->\nQ.\n<!-- /agent:exchange -->\n\n## Run <!-- agent:run id=\"main\" go -->\n- ### {first}\n  - {row}\n    - draft a summary\n<!-- /agent:run -->\n"
            )
        };
        let base = doc("do [#poolrow-8ac1]", "group them by");
        let typed = doc("do [#poolrow-8ac1]", "group them by component");
        // The agent left the component at base.
        let merged = merge_3way(&base, &base, &typed);
        assert!(!merged.fell_back);
        assert_eq!(merged.merged_text, typed);
        // ... and symmetrically.
        assert_eq!(merge_3way(&base, &typed, &base).merged_text, typed);
        // The agent re-marked the other row.
        let claimed = doc(
            "🚧 [#subagent:poolrow#1] do [#poolrow-8ac1]",
            "group them by",
        );
        let merged = merge_3way(&base, &claimed, &typed);
        assert!(!merged.fell_back);
        assert_eq!(
            merged.merged_text,
            doc(
                "🚧 [#subagent:poolrow#1] do [#poolrow-8ac1]",
                "group them by component"
            )
        );
        // An operator who DELETED the parent (no replacement) while the agent
        // still has its child keeps the parent as the child's anchor.
        let deleted = "<!-- agent:exchange patch=append -->\nQ.\n<!-- /agent:exchange -->\n\n## Run <!-- agent:run id=\"main\" go -->\n- ### do [#poolrow-8ac1]\n    - draft a summary\n<!-- /agent:run -->\n";
        let merged = merge_3way(&base, &claimed, deleted);
        assert!(
            merged.fell_back || merged.merged_text.contains("  - group them by\n"),
            "{}",
            merged.merged_text
        );
    }

    #[test]
    fn keyed_exchange_vs_body_only_with_content_uses_isolated_leaf_merge() {
        let base = "<!-- agent:exchange -->\n\
❯ Please reply\n\
<!-- agent:boundary:base1234 -->\n\
<!-- /agent:exchange -->\n";
        // OURS: the agent's boundary-aware append replaced the boundary with a
        // `### Re:` response + a fresh boundary (keyed children).
        let ours = "<!-- agent:exchange -->\n\
❯ Please reply\n\
### Re: answer\n\nDone.\n\n\
<!-- agent:boundary:fresh5678 -->\n\
<!-- /agent:exchange -->\n";
        // THEIRS: the operator typed another line before the old boundary; still
        // no `### Re:`, so it projects to one whole-body item with real content.
        let theirs = "<!-- agent:exchange -->\n\
❯ Please reply\n\
while I was typing the next queue item\n\
<!-- agent:boundary:base1234 -->\n\
<!-- /agent:exchange -->\n";

        let out = merge_3way(base, ours, theirs);
        assert!(
            !out.fell_back,
            "keyed-vs-body-only exchange must stay isolated to its legacy leaf merge"
        );
        assert!(out.merged_text.contains("### Re: answer"));
        assert!(
            out.merged_text
                .contains("while I was typing the next queue item")
        );
        assert_eq!(out.merged_text.matches("agent:boundary:").count(), 1);
        assert!(out.merged_text.contains("agent:boundary:fresh5678"));
    }

    #[test]
    fn retained_retry_reconciles_duplicate_tagged_queue_item_to_operator_count() {
        let base = concat!(
            "<!-- agent:exchange -->\n",
            "❯ Please reply\n",
            "<!-- agent:boundary:base1234 -->\n",
            "<!-- /agent:exchange -->\n",
            "<!-- agent:queue -->\n",
            "- do [#autoinstalldeferstale] once\n",
            "<!-- /agent:queue -->\n",
        );
        let ours = concat!(
            "<!-- agent:exchange -->\n",
            "❯ Please reply\n",
            "### Re: answer\n\nDone.\n\n",
            "<!-- agent:boundary:fresh5678 -->\n",
            "<!-- /agent:exchange -->\n",
            "<!-- agent:queue -->\n",
            "- do [#autoinstalldeferstale] once\n",
            "- do [#autoinstalldeferstale] once\n",
            "- do [#autoinstalldeferstale] once\n",
            "<!-- /agent:queue -->\n",
        );
        let theirs = concat!(
            "<!-- agent:exchange -->\n",
            "❯ Please reply\n",
            "while I was typing the next queue item\n",
            "<!-- agent:boundary:base1234 -->\n",
            "<!-- /agent:exchange -->\n",
            "<!-- agent:queue -->\n",
            "- do [#autoinstalldeferstale] once\n",
            "<!-- /agent:queue -->\n",
        );

        let first = merge_3way(base, ours, theirs);
        assert!(!first.fell_back, "retry merge must remain component-local");
        assert_eq!(
            first
                .merged_text
                .matches("- do [#autoinstalldeferstale] once")
                .count(),
            1,
            "operator-cleaned durable queue item must appear exactly once"
        );

        let retry = merge_3way(base, &first.merged_text, theirs);
        assert!(
            !retry.fell_back,
            "repeated retry must remain component-local"
        );
        assert_eq!(
            retry
                .merged_text
                .matches("- do [#autoinstalldeferstale] once")
                .count(),
            1,
            "replaying the retained merge must not multiply the queue item"
        );
        assert_eq!(retry.merged_text.matches("agent:boundary:").count(), 1);
    }

    #[test]
    fn operator_intentional_duplicate_tagged_queue_items_are_preserved() {
        let base = "<!-- agent:queue -->\n- do [#same] twice\n<!-- /agent:queue -->\n";
        let ours = base;
        let theirs = concat!(
            "<!-- agent:queue -->\n",
            "- do [#same] twice\n",
            "- do [#same] twice\n",
            "<!-- /agent:queue -->\n",
        );

        let out = merge_3way(base, ours, theirs);
        assert!(!out.fell_back);
        assert_eq!(out.merged_text.matches("- do [#same] twice").count(), 2);
    }

    #[test]
    fn ahead_insert_of_same_key_row_does_not_steal_a_strike() {
        let base = concat!(
            "<!-- agent:queue -->\n",
            "- do [#same] first\n",
            "- do [#same] second\n",
            "<!-- /agent:queue -->\n",
        );
        let ours = concat!(
            "<!-- agent:queue -->\n",
            "- ~~do [#same] first~~\n",
            "- do [#same] second\n",
            "<!-- /agent:queue -->\n",
        );
        let theirs = concat!(
            "<!-- agent:queue -->\n",
            "- do [#same] inserted\n",
            "- do [#same] first\n",
            "- do [#same] second\n",
            "<!-- /agent:queue -->\n",
        );
        let out = merge_3way(base, ours, theirs);
        assert!(
            !out.fell_back,
            "same-key ahead insert stays on the keyed path"
        );
        assert!(
            !out.merged_text.contains("~~do [#same] inserted~~"),
            "the strike stays on the original row:\n{}",
            out.merged_text
        );
        assert!(out.merged_text.contains("- ~~do [#same] first~~"));
        assert!(out.merged_text.contains("- do [#same] second"));
        assert!(!out.merged_text.contains("~~do [#same] second~~"));
        let inserted = out.merged_text.find("- do [#same] inserted").unwrap();
        let first = out.merged_text.find("do [#same] first").unwrap();
        let second = out.merged_text.find("- do [#same] second").unwrap();
        assert!(inserted < first && first < second, "{}", out.merged_text);
    }

    #[test]
    fn end_insert_of_same_key_row_does_not_steal_a_strike() {
        let base = concat!(
            "<!-- agent:queue -->\n",
            "- do [#same] first\n",
            "- do [#same] second\n",
            "<!-- /agent:queue -->\n",
        );
        let ours = concat!(
            "<!-- agent:queue -->\n",
            "- ~~do [#same] first~~\n",
            "- do [#same] second\n",
            "<!-- /agent:queue -->\n",
        );
        let theirs = concat!(
            "<!-- agent:queue -->\n",
            "- do [#same] first\n",
            "- do [#same] second\n",
            "- do [#same] inserted\n",
            "<!-- /agent:queue -->\n",
        );
        let out = merge_3way(base, ours, theirs);
        assert!(!out.fell_back);
        assert!(
            out.merged_text.contains("- ~~do [#same] first~~"),
            "{}",
            out.merged_text
        );
        assert!(out.merged_text.contains("- do [#same] inserted"));
        assert!(!out.merged_text.contains("~~do [#same] inserted~~"));
        let first = out.merged_text.find("do [#same] first").unwrap();
        let inserted = out.merged_text.find("- do [#same] inserted").unwrap();
        assert!(first < inserted, "{}", out.merged_text);
    }

    #[test]
    fn ahead_insert_of_same_key_row_is_one_insert() {
        let old = concat!(
            "<!-- agent:queue -->\n",
            "- do [#same] first\n",
            "- do [#same] second\n",
            "<!-- /agent:queue -->\n",
        );
        let new = concat!(
            "<!-- agent:queue -->\n",
            "- do [#same] inserted\n",
            "- do [#same] first\n",
            "- do [#same] second\n",
            "<!-- /agent:queue -->\n",
        );
        let diffs = diff_document(old, new);
        let queue = queue_diff(&diffs);
        let inserts: Vec<_> = queue
            .ops
            .iter()
            .filter(|op| matches!(op, DiffOp::Insert { .. }))
            .collect();
        assert_eq!(
            inserts.len(),
            1,
            "ahead insert is one insert: {:?}",
            queue.ops
        );
        assert!(
            !queue
                .ops
                .iter()
                .any(|op| matches!(op, DiffOp::Remove { .. } | DiffOp::Update { .. })),
            "ahead insert must not renumber the other rows: {:?}",
            queue.ops
        );
    }

    #[test]
    fn second_byte_identical_queue_yes_is_kept() {
        let base = "<!-- agent:queue -->\n- yes\n<!-- /agent:queue -->\n";
        let ours = base;
        let theirs = "<!-- agent:queue -->\n- yes\n- yes\n<!-- /agent:queue -->\n";
        let out = merge_3way(base, ours, theirs);
        assert!(!out.fell_back);
        assert_eq!(
            out.merged_text.matches("- yes").count(),
            2,
            "{}",
            out.merged_text
        );
    }

    /// Counterpart: a keyed-vs-body-only mismatch where the body-only side is
    /// EMPTY (a fresh `### Re:` against an empty exchange) is harmless — the keyed
    /// side wins cleanly, so the per-cell path must NOT fall back.
    #[test]
    fn keyed_exchange_vs_empty_body_only_does_not_fall_back() {
        let base = "<!-- agent:exchange -->\n<!-- /agent:exchange -->\n";
        let ours =
            "<!-- agent:exchange -->\n### Re: answer\nResponse body.\n<!-- /agent:exchange -->\n";
        let theirs = "<!-- agent:exchange -->\n<!-- /agent:exchange -->\n";

        let out = merge_3way(base, ours, theirs);
        assert!(
            !out.fell_back,
            "an empty body-only exchange must stay on the per-cell path"
        );
        assert!(out.merged_text.contains("Response body."));
    }

    #[test]
    fn flag_off_byte_identical_to_legacy() {
        // For representative inputs the kill-switched crdt::merge_by_component
        // output is deterministic and exercises the legacy whole-doc path. Per-cell
        // merge is default-ON, so the legacy path is reached via the explicit
        // kill-switch.
        let ours = BASE3.replace(
            "- do [#alpha] first task\n",
            "- do [#alpha] first task OURS\n",
        );
        let theirs = BASE3.replace(
            "- do [#gamma] third task\n",
            "- do [#gamma] third task THEIRS\n",
        );
        let base_state = crate::crdt::CrdtDoc::from_text(BASE3).encode_state();

        let _guard = ENV_LOCK.lock();
        // Flag explicitly OFF via the kill-switch.
        unsafe {
            std::env::set_var(CELL_MERGE_ENV, "0");
        }
        let off = crate::crdt::merge_by_component(Some(&base_state), &ours, &theirs).unwrap();

        // Re-run, still OFF — deterministic, identical.
        let off2 = crate::crdt::merge_by_component(Some(&base_state), &ours, &theirs).unwrap();
        assert_eq!(off, off2, "legacy path is deterministic with the flag off");
        assert!(!document_cell_merge_enabled(), "kill-switch must disable");
        // The legacy path produced a valid merged doc.
        assert!(off.contains("first task OURS"));
        assert!(off.contains("third task THEIRS"));
        // SAFETY: still holding the lock — restore the default (ON).
        unsafe {
            std::env::remove_var(CELL_MERGE_ENV);
        }
    }

    #[test]
    fn document_cell_merge_enabled_default_on_with_kill_switch() {
        let _guard = ENV_LOCK.lock();
        // Default-ON: absent var ⇒ enabled.
        unsafe {
            std::env::remove_var(CELL_MERGE_ENV);
        }
        assert!(document_cell_merge_enabled(), "absent ⇒ default ON");
        // Empty / truthy / any unrecognized value ⇒ still ON.
        for v in ["1", "true", "on", "yes", "TRUE", " On ", "", "maybe"] {
            unsafe {
                std::env::set_var(CELL_MERGE_ENV, v);
            }
            assert!(document_cell_merge_enabled(), "{v:?} should stay ON");
        }
        // Only an explicit falsy kill-switch turns it off.
        for v in ["0", "false", "off", "no", "FALSE", " Off "] {
            unsafe {
                std::env::set_var(CELL_MERGE_ENV, v);
            }
            assert!(!document_cell_merge_enabled(), "{v:?} should kill (OFF)");
        }
        unsafe {
            std::env::remove_var(CELL_MERGE_ENV);
        }
    }

    #[test]
    fn cell_merge_opcapture_default_on_and_master_kill_switch_gates_it() {
        let _guard = ENV_LOCK.lock();
        // Default-ON: both vars absent ⇒ opcapture enabled.
        unsafe {
            std::env::remove_var(CELL_MERGE_ENV);
            std::env::remove_var(CELL_MERGE_OPCAPTURE_ENV);
        }
        assert!(cell_merge_opcapture_enabled(), "absent ⇒ default ON");
        // Explicit opcapture kill-switch turns the sub-feature off.
        for v in ["0", "false", "off", "no"] {
            unsafe {
                std::env::set_var(CELL_MERGE_OPCAPTURE_ENV, v);
            }
            assert!(!cell_merge_opcapture_enabled(), "{v:?} should kill");
        }
        // Master kill-switch forces the sub-feature OFF regardless of its value.
        unsafe {
            std::env::set_var(CELL_MERGE_OPCAPTURE_ENV, "1");
            std::env::set_var(CELL_MERGE_ENV, "0");
        }
        assert!(
            !cell_merge_opcapture_enabled(),
            "master kill-switch must force the sub-feature OFF"
        );
        unsafe {
            std::env::remove_var(CELL_MERGE_ENV);
            std::env::remove_var(CELL_MERGE_OPCAPTURE_ENV);
        }
    }

    #[test]
    fn unsplittable_component_diffs_as_whole_body_update() {
        // A status-like component with no list items → one whole-body item.
        let doc = "\
<!-- agent:status -->
working on it
<!-- /agent:status -->
";
        let edited = doc.replace("working on it", "done now");
        let diffs = diff_document(doc, &edited);
        let s = diffs
            .iter()
            .find(|d| d.component == "status")
            .expect("status diff");
        assert_eq!(s.ops.len(), 1);
        assert!(matches!(&s.ops[0], DiffOp::Update { key, .. } if key == "status:0:body"));
    }

    // ----- anti-resurrection lifecycle join (`#queuestatemachine2`/`#qheadresidue`)

    /// Extract a component body from a merged doc.
    fn component_body<'a>(merged: &'a str, name: &str) -> &'a str {
        let open = format!("<!-- agent:{name} -->");
        let close = format!("<!-- /agent:{name} -->");
        merged
            .split(&open)
            .nth(1)
            .and_then(|s| s.split(&close).next())
            .unwrap_or("")
    }

    fn live_count(body: &str, needle: &str) -> usize {
        body.lines()
            .filter(|l| l.contains(needle) && !l.contains("~~"))
            .count()
    }

    /// Mirror of `crdt::merge_by_component_struck_id_head_not_resurrected_by_stale_unstrike`.
    /// BASE struck, OURS (agent) un-strikes, THEIRS (disk) stays struck → merged
    /// stays struck. The lifecycle join (`Live < Struck`) overrides ours-wins.
    #[test]
    fn struck_id_head_not_resurrected_by_stale_unstrike_cell_path() {
        let base = "<!-- agent:exchange -->\n<!-- /agent:exchange -->\n\n\
<!-- agent:queue -->\n- ~~do [#abcd] fix the thing~~\n<!-- /agent:queue -->\n";
        // OURS un-strikes (stale) AND appends an exchange response.
        let ours = "<!-- agent:exchange -->\n### Re: topic\nAgent response body.\n<!-- /agent:exchange -->\n\n\
<!-- agent:queue -->\n- do [#abcd] fix the thing\n<!-- /agent:queue -->\n";
        // THEIRS correctly struck.
        let theirs = "<!-- agent:exchange -->\n<!-- /agent:exchange -->\n\n\
<!-- agent:queue -->\n- ~~do [#abcd] fix the thing~~\n<!-- /agent:queue -->\n";

        let out = merge_3way(base, ours, theirs);
        assert!(!out.fell_back, "should per-cell merge");
        let body = component_body(&out.merged_text, "queue");
        assert!(
            body.contains("~~do [#abcd] fix the thing~~"),
            "struck head must stay struck:\n{body}"
        );
        assert_eq!(
            live_count(body, "do [#abcd]"),
            0,
            "stale un-strike resurrected the struck head LIVE:\n{body}"
        );
        // A strike-vs-unstrike is a lawful lifecycle join, NOT a conflict.
        assert!(
            out.conflicts.is_empty(),
            "lifecycle join must not be a conflict: {:?}",
            out.conflicts
        );
        // The agent's exchange response still landed (no cross-cell loss).
        assert!(out.merged_text.contains("Agent response body."));
    }

    /// Free-text variant: the struck head is an operator free-text line (no `#id`).
    #[test]
    fn struck_free_text_head_not_resurrected_by_stale_unstrike_cell_path() {
        let base = "<!-- agent:queue -->\n- ~~Still getting JB File Cache Conflict dialogs.~~\n<!-- /agent:queue -->\n";
        let ours = "<!-- agent:queue -->\n- Still getting JB File Cache Conflict dialogs.\n<!-- /agent:queue -->\n";
        let theirs = "<!-- agent:queue -->\n- ~~Still getting JB File Cache Conflict dialogs.~~\n<!-- /agent:queue -->\n";

        let out = merge_3way(base, ours, theirs);
        assert!(!out.fell_back);
        let body = component_body(&out.merged_text, "queue");
        assert!(
            body.contains("~~Still getting JB File Cache Conflict dialogs.~~"),
            "struck free-text head must stay struck:\n{body}"
        );
        assert_eq!(
            live_count(body, "Still getting JB File Cache Conflict dialogs."),
            0,
            "stale un-strike resurrected the struck free-text head LIVE:\n{body}"
        );
        assert!(out.conflicts.is_empty());
    }

    /// Multi-cycle no-churn proof: strike → persist struck as next base → re-merge
    /// with a stale un-strike side → stays struck across every cycle.
    #[test]
    fn struck_head_stable_across_cycles_no_churn_cell_path() {
        let mut base =
            "<!-- agent:queue -->\n- ~~do [#abcd] answered~~\n<!-- /agent:queue -->\n".to_string();
        for cycle in 0..3 {
            let ours = "<!-- agent:queue -->\n- do [#abcd] answered\n<!-- /agent:queue -->\n";
            let theirs = "<!-- agent:queue -->\n- ~~do [#abcd] answered~~\n<!-- /agent:queue -->\n";
            let out = merge_3way(&base, ours, theirs);
            assert!(!out.fell_back, "cycle {cycle}: fell back");
            let body = component_body(&out.merged_text, "queue");
            assert_eq!(
                live_count(body, "do [#abcd]"),
                0,
                "cycle {cycle}: head resurrected LIVE (churn):\n{body}"
            );
            assert!(
                body.contains("~~do [#abcd] answered~~"),
                "cycle {cycle}: struck head lost:\n{body}"
            );
            assert_eq!(
                body.matches("do [#abcd] answered").count(),
                1,
                "cycle {cycle}: head duplicated:\n{body}"
            );
            assert!(out.conflicts.is_empty(), "cycle {cycle}: spurious conflict");
            // Persist the lawful (struck) state as the next cycle's base.
            base = out.merged_text;
        }
    }

    /// Backlog component gets the same anti-resurrection treatment as queue.
    #[test]
    fn struck_backlog_head_not_resurrected_cell_path() {
        let base =
            "<!-- agent:backlog -->\n- ~~[#bk1] backlog answered~~\n<!-- /agent:backlog -->\n";
        let ours = "<!-- agent:backlog -->\n- [#bk1] backlog answered\n<!-- /agent:backlog -->\n";
        let theirs =
            "<!-- agent:backlog -->\n- ~~[#bk1] backlog answered~~\n<!-- /agent:backlog -->\n";

        let out = merge_3way(base, ours, theirs);
        assert!(!out.fell_back);
        let body = component_body(&out.merged_text, "backlog");
        assert!(
            body.contains("~~[#bk1] backlog answered~~"),
            "struck backlog head must stay struck:\n{body}"
        );
        assert_eq!(
            live_count(body, "[#bk1]"),
            0,
            "backlog head resurrected:\n{body}"
        );
        assert!(out.conflicts.is_empty());
    }

    /// Review component gets the same anti-resurrection treatment.
    #[test]
    fn struck_review_head_not_resurrected_cell_path() {
        let base = "<!-- agent:review -->\n- ~~[#rv1] review item~~\n<!-- /agent:review -->\n";
        let ours = "<!-- agent:review -->\n- [#rv1] review item\n<!-- /agent:review -->\n";
        let theirs = "<!-- agent:review -->\n- ~~[#rv1] review item~~\n<!-- /agent:review -->\n";

        let out = merge_3way(base, ours, theirs);
        assert!(!out.fell_back);
        let body = component_body(&out.merged_text, "review");
        assert!(body.contains("~~[#rv1] review item~~"));
        assert_eq!(live_count(body, "[#rv1]"), 0);
        assert!(out.conflicts.is_empty());
    }

    /// The symmetric case: OURS struck, THEIRS un-strikes (stale) → still struck.
    /// Anti-resurrection must hold regardless of which side carries the strike.
    #[test]
    fn struck_head_holds_when_theirs_is_the_stale_unstrike() {
        let base = "<!-- agent:queue -->\n- ~~do [#zz] q~~\n<!-- /agent:queue -->\n";
        let ours = "<!-- agent:queue -->\n- ~~do [#zz] q~~\n<!-- /agent:queue -->\n";
        let theirs = "<!-- agent:queue -->\n- do [#zz] q\n<!-- /agent:queue -->\n";

        let out = merge_3way(base, ours, theirs);
        assert!(!out.fell_back);
        let body = component_body(&out.merged_text, "queue");
        assert!(
            body.contains("~~do [#zz] q~~"),
            "struck side must win:\n{body}"
        );
        assert_eq!(live_count(body, "do [#zz]"), 0);
        assert!(out.conflicts.is_empty());
    }

    /// `#unstrikelost`: the same shape with operator op evidence for the item —
    /// the operator un-struck it, so the live re-arm governs the join.
    #[test]
    fn operator_rearmed_unstrike_beats_unchanged_struck_side_cell_path() {
        let base =
            "<!-- agent:queue -->\n- ~~release + publish~~\n- do [#zz] q\n<!-- /agent:queue -->\n";
        let ours = "<!-- agent:queue -->\n- ~~release + publish~~\n- ~~do [#zz] q~~\n<!-- /agent:queue -->\n";
        let theirs =
            "<!-- agent:queue -->\n- release + publish\n- do [#zz] q\n<!-- /agent:queue -->\n";
        let keys = crate::crdt::operator_rearmed_queue_item_keys(base, theirs);
        let out =
            crate::crdt::with_operator_rearmed_queue_items(keys, || merge_3way(base, ours, theirs));
        assert!(!out.fell_back);
        let body = component_body(&out.merged_text, "queue");
        assert!(body.contains("- release + publish\n"), "{body}");
        assert!(!body.contains("~~release + publish~~"), "{body}");
        assert!(
            body.contains("~~do [#zz] q~~"),
            "the agent's own strike still lands:\n{body}"
        );
        assert!(out.conflicts.is_empty());
    }

    /// Strike-vs-unstrike is NOT recorded as a conflict (explicit honesty check).
    #[test]
    fn strike_vs_unstrike_is_not_a_conflict() {
        let base = "<!-- agent:queue -->\n- ~~do [#abcd] x~~\n<!-- /agent:queue -->\n";
        let ours = "<!-- agent:queue -->\n- do [#abcd] x\n<!-- /agent:queue -->\n";
        let theirs = "<!-- agent:queue -->\n- ~~do [#abcd] x~~\n<!-- /agent:queue -->\n";
        let out = merge_3way(base, ours, theirs);
        assert!(!out.fell_back);
        assert!(
            out.conflicts.is_empty(),
            "a lawful lifecycle join must never be a conflict: {:?}",
            out.conflicts
        );
    }

    /// A genuine same-level content conflict (both Live, different text) IS
    /// recorded as exactly one `Content` conflict, ours-wins, theirs not present.
    #[test]
    fn genuine_same_level_content_conflict_is_recorded() {
        let _guard = ENV_LOCK.lock();
        let base = "<!-- agent:queue -->\n- do [#beta] orig\n<!-- /agent:queue -->\n";
        let ours = "<!-- agent:queue -->\n- do [#beta] OURS-VERSION\n<!-- /agent:queue -->\n";
        let theirs = "<!-- agent:queue -->\n- do [#beta] THEIRS-VERSION\n<!-- /agent:queue -->\n";

        let out = merge_3way(base, ours, theirs);
        assert!(!out.fell_back);
        assert_eq!(out.conflicts.len(), 1, "one conflict: {:?}", out.conflicts);
        let c = &out.conflicts[0];
        assert_eq!(c.component, "queue");
        assert_eq!(c.identity, "queue:0:id:beta");
        assert_eq!(c.kind, ConflictKind::Content);
        assert!(c.ours.contains("OURS-VERSION"));
        assert!(c.theirs.contains("THEIRS-VERSION"));
        // queue is operator-owned ⇒ theirs-wins (#provauth1/#provauth4).
        assert!(
            c.chosen.contains("THEIRS-VERSION"),
            "operator-owned theirs-wins"
        );
        assert!(out.merged_text.contains("THEIRS-VERSION"));
        assert!(
            !out.merged_text.contains("OURS-VERSION"),
            "no fabricated blend: losing ours value must not also appear:\n{}",
            out.merged_text
        );
    }

    /// Both sides struck the SAME head to DIFFERENT text (e.g. an operator note
    /// appended on one struck copy) → both at `Struck` level → a genuine content
    /// conflict, NOT silently dropped.
    #[test]
    fn both_sides_struck_different_text_is_a_content_conflict() {
        let _guard = ENV_LOCK.lock();
        let base = "<!-- agent:queue -->\n- do [#k] live\n<!-- /agent:queue -->\n";
        let ours = "<!-- agent:queue -->\n- ~~do [#k] struck OURS~~\n<!-- /agent:queue -->\n";
        let theirs = "<!-- agent:queue -->\n- ~~do [#k] struck THEIRS~~\n<!-- /agent:queue -->\n";

        let out = merge_3way(base, ours, theirs);
        assert!(!out.fell_back);
        assert_eq!(
            out.conflicts.len(),
            1,
            "both-struck-differ is a conflict: {:?}",
            out.conflicts
        );
        assert_eq!(out.conflicts[0].kind, ConflictKind::Content);
        // queue is operator-owned ⇒ theirs-wins (#provauth1/#provauth4).
        assert!(out.merged_text.contains("struck THEIRS"));
        assert!(!out.merged_text.contains("struck OURS"));
    }

    // ----- op-level TextCrdt 3-way merge (`#qcellmerge1` opcapture) ----------

    /// Unit-level proof of the disjoint-region detector + op-level merge,
    /// independent of env gating. Two edits to non-overlapping spans of one base
    /// string converge with BOTH preserved.
    #[test]
    fn op_level_merge_disjoint_edits_converge_both_present() {
        let base = "do [#beta] the original task body";
        // ours edits the FRONT ("the original" → "the EDITED original"); theirs
        // edits the BACK ("task body" → "task BODY!!"). Disjoint regions.
        let ours = "do [#beta] the EDITED original task body";
        let theirs = "do [#beta] the original task BODY!!";
        let merged = op_level_merge(base, ours, theirs).expect("disjoint edits merge");
        assert!(merged.contains("EDITED"), "ours edit present: {merged}");
        assert!(merged.contains("BODY!!"), "theirs edit present: {merged}");
    }

    /// A true SAME-region overlap returns `None` from the op-level merger, so the
    /// caller stays on the conflict + policy path (the `#qnodemerge5` remainder).
    #[test]
    fn op_level_merge_same_region_overlap_is_none() {
        let base = "do [#beta] original";
        // Both sides replace the SAME trailing word with different text.
        let ours = "do [#beta] OURS";
        let theirs = "do [#beta] THEIRS";
        assert!(
            op_level_merge(base, ours, theirs).is_none(),
            "overlapping same-region edits must NOT op-merge"
        );
    }

    /// Span-edit / overlap unit checks: prefix/suffix peel, pure insert, overlap.
    #[test]
    fn char_span_edit_and_overlap_detection() {
        let base: Vec<char> = "abcdef".chars().collect();
        // Replace the middle "cd" with "XY".
        let e = char_span_edit(&base, &"abXYef".chars().collect::<Vec<_>>()).unwrap();
        assert_eq!((e.start, e.end), (2, 4));
        assert_eq!(e.replacement, vec!['X', 'Y']);
        // Identical → no edit.
        assert!(char_span_edit(&base, &base).is_none());
        // Disjoint spans do not overlap.
        let front = char_span_edit(&base, &"aZcdef".chars().collect::<Vec<_>>()).unwrap();
        let back = char_span_edit(&base, &"abcdeZ".chars().collect::<Vec<_>>()).unwrap();
        assert!(!ranges_overlap(&front, &back), "front vs back disjoint");
        // Same-region edits overlap.
        let o = char_span_edit(&base, &"abXXef".chars().collect::<Vec<_>>()).unwrap();
        let t = char_span_edit(&base, &"abYYef".chars().collect::<Vec<_>>()).unwrap();
        assert!(ranges_overlap(&o, &t), "same middle region overlaps");
    }

    #[test]
    fn merge_3way_preserves_operator_marker_attribute_qmarkerauth() {
        // #qmarkerauth: the operator adds attributes to the agent:queue marker
        // (`<!-- agent:queue priority go -->`) on the live/disk (theirs) side. The
        // agent (ours) side still has the base marker. The cell merge MUST keep the
        // operator's marker attributes — never reframe with ours' bare marker (the
        // "adding an attribute to agent:queue deletes the attribute" bug).
        let base = "<!-- agent:queue -->\n- do [#beta] task\n<!-- /agent:queue -->\n";
        let ours = "<!-- agent:queue -->\n- do [#beta] task\n<!-- /agent:queue -->\n";
        let theirs = "<!-- agent:queue priority go -->\n- do [#beta] task\n<!-- /agent:queue -->\n";
        let out = merge_3way(base, ours, theirs);
        assert!(!out.fell_back, "should not fall back: {out:?}");
        assert!(
            out.merged_text.contains("<!-- agent:queue priority go -->"),
            "operator marker attribute lost (reverted to ours' marker): {}",
            out.merged_text
        );
    }

    #[test]
    fn merge_3way_keeps_agent_marker_when_operator_left_it_at_base_qmarkerauth() {
        // The inverse: only the AGENT (ours) changed the marker; the operator left
        // it at base. The agent change is honored (operator didn't touch it).
        let base = "<!-- agent:queue -->\n- do [#beta] task\n<!-- /agent:queue -->\n";
        let ours = "<!-- agent:queue go -->\n- do [#beta] task\n<!-- /agent:queue -->\n";
        let theirs = "<!-- agent:queue -->\n- do [#beta] task EDITED\n<!-- /agent:queue -->\n";
        let out = merge_3way(base, ours, theirs);
        assert!(!out.fell_back, "should not fall back: {out:?}");
        assert!(
            out.merged_text.contains("<!-- agent:queue go -->"),
            "agent marker change lost: {}",
            out.merged_text
        );
        assert!(
            out.merged_text.contains("EDITED"),
            "operator body edit lost: {}",
            out.merged_text
        );
    }

    #[test]
    fn merge_3way_collapses_progressive_idless_queue_revisions() {
        let base = "<!-- agent:queue -->\n- do [#anchor]\n<!-- /agent:queue -->\n";
        let ours = "<!-- agent:queue -->\n- do [#anchor]\n- initial draft\n- revised draft\n<!-- /agent:queue -->\n";
        let theirs = "<!-- agent:queue -->\n- do [#anchor]\n- final operator wording\n<!-- /agent:queue -->\n";

        let out = merge_3way(base, ours, theirs);
        assert!(!out.fell_back, "should not fall back: {out:?}");
        assert_eq!(out.merged_text.matches("final operator wording").count(), 1);
        assert!(!out.merged_text.contains("initial draft"), "{out:?}");
        assert!(!out.merged_text.contains("revised draft"), "{out:?}");
    }

    #[test]
    fn merge_3way_honors_live_subset_after_stale_free_text_revision_deletion() {
        let base = "<!-- agent:queue -->\n- do [#anchor]\n<!-- /agent:queue -->\n";
        let current = "describe sample-app setup with Python 3.14 and other dependencies.";
        let stale = "describe sample-app setup with Python 3.14.";
        let ours = format!(
            "<!-- agent:queue -->\n- do [#anchor]\n- {current}\n- {stale}\n<!-- /agent:queue -->\n"
        );
        let theirs =
            format!("<!-- agent:queue -->\n- do [#anchor]\n- {current}\n<!-- /agent:queue -->\n");

        let out = merge_3way(base, &ours, &theirs);
        assert!(!out.fell_back, "should not fall back: {out:?}");
        assert_eq!(out.merged_text.matches(current).count(), 1, "{out:?}");
        assert!(
            !out.merged_text
                .lines()
                .any(|line| line == format!("- {stale}")),
            "{out:?}"
        );
    }

    /// (a) End-to-end with the opcapture gate ON: two DISJOINT-region edits to the
    /// SAME exchange item converge with BOTH present and NO conflict.
    #[test]
    fn opcapture_on_disjoint_same_cell_edits_both_land_no_conflict() {
        let _guard = ENV_LOCK.lock();
        // A stable `#id`-keyed queue item: the identity survives a text edit on
        // EITHER side, so both edits land on the SAME item (the `(both changed)`
        // branch). ours edits the FRONT, theirs the BACK — disjoint regions.
        let base = "<!-- agent:queue -->\n- do [#beta] the original answer body here\n<!-- /agent:queue -->\n";
        let ours = "<!-- agent:queue -->\n- do [#beta] the EDITED answer body here\n<!-- /agent:queue -->\n";
        let theirs = "<!-- agent:queue -->\n- do [#beta] the original answer body THERE!\n<!-- /agent:queue -->\n";

        // SAFETY: single-threaded under ENV_LOCK; restored before unlock.
        unsafe {
            std::env::set_var(CELL_MERGE_OPCAPTURE_ENV, "1");
        }
        let out = merge_3way(base, ours, theirs);
        unsafe {
            std::env::remove_var(CELL_MERGE_OPCAPTURE_ENV);
        }

        assert!(!out.fell_back, "should not fall back: {out:?}");
        assert!(
            out.conflicts.is_empty(),
            "disjoint op-merge records NO conflict: {:?}",
            out.conflicts
        );
        assert!(
            out.merged_text.contains("EDITED"),
            "ours edit: {}",
            out.merged_text
        );
        assert!(
            out.merged_text.contains("THERE!"),
            "theirs edit: {}",
            out.merged_text
        );
    }

    /// (b) End-to-end with the gate ON but a TRUE same-region overlap: still a
    /// recorded `Content` conflict, ours-wins, theirs absent.
    #[test]
    fn opcapture_on_same_region_overlap_still_conflicts() {
        let _guard = ENV_LOCK.lock();
        let base = "<!-- agent:queue -->\n- do [#beta] original\n<!-- /agent:queue -->\n";
        let ours = "<!-- agent:queue -->\n- do [#beta] OURS-ONLY\n<!-- /agent:queue -->\n";
        let theirs = "<!-- agent:queue -->\n- do [#beta] THEIRS-ONLY\n<!-- /agent:queue -->\n";

        // SAFETY: single-threaded under ENV_LOCK; restored before unlock. The
        // conflict-marker sub-gate is explicitly killed (it is default-ON) so
        // "theirs absent in-band" is deterministic.
        unsafe {
            std::env::set_var(CELL_MERGE_OPCAPTURE_ENV, "1");
            std::env::set_var(CELL_MERGE_CONFLICT_MARKERS_ENV, "0");
        }
        let out = merge_3way(base, ours, theirs);
        unsafe {
            std::env::remove_var(CELL_MERGE_OPCAPTURE_ENV);
            std::env::remove_var(CELL_MERGE_CONFLICT_MARKERS_ENV);
        }

        assert!(!out.fell_back);
        assert_eq!(
            out.conflicts.len(),
            1,
            "overlap still conflicts even with opcapture ON: {:?}",
            out.conflicts
        );
        assert_eq!(out.conflicts[0].kind, ConflictKind::Content);
        // queue is operator-owned ⇒ theirs-wins (#provauth1/#provauth4).
        assert!(
            out.merged_text.contains("THEIRS-ONLY"),
            "operator-owned theirs-wins"
        );
        assert!(
            !out.merged_text.contains("OURS-ONLY"),
            "no blend on a real overlap: {}",
            out.merged_text
        );
    }

    /// (c) Gate explicitly OFF reproduces the legacy ours-wins behavior unchanged:
    /// even DISJOINT same-cell edits record a conflict and drop theirs.
    #[test]
    fn opcapture_off_legacy_owner_wins_unchanged() {
        let _guard = ENV_LOCK.lock();
        let base = "<!-- agent:queue -->\n- do [#beta] the original answer body here\n<!-- /agent:queue -->\n";
        let ours = "<!-- agent:queue -->\n- do [#beta] the EDITED answer body here\n<!-- /agent:queue -->\n";
        let theirs = "<!-- agent:queue -->\n- do [#beta] the original answer body THERE!\n<!-- /agent:queue -->\n";

        // SAFETY: opcapture is default-ON, so explicitly engage its kill-switch to
        // exercise the policy-only path (no op-level merge).
        unsafe {
            std::env::set_var(CELL_MERGE_OPCAPTURE_ENV, "0");
        }
        assert!(!cell_merge_opcapture_enabled(), "opcapture kill-switch off");

        let out = merge_3way(base, ours, theirs);
        assert!(!out.fell_back);
        assert_eq!(
            out.conflicts.len(),
            1,
            "OFF: disjoint same-cell edits are a conflict (no op-merge): {:?}",
            out.conflicts
        );
        // queue is operator-owned ⇒ theirs-wins (#provauth1/#provauth4); with
        // opcapture OFF the disjoint ours edit is dropped, not blended.
        assert!(
            out.merged_text.contains("THERE!"),
            "operator-owned theirs-wins"
        );
        assert!(
            !out.merged_text.contains("EDITED"),
            "OFF: losing ours disjoint edit is dropped (no op-merge): {}",
            out.merged_text
        );
        // SAFETY: still holding the lock — restore the default (ON).
        unsafe {
            std::env::remove_var(CELL_MERGE_OPCAPTURE_ENV);
        }
    }

    // ----- conflict surfacing (`#qcellconflict`) ----------------------------

    /// Run `merge_3way` with the `AGENT_DOC_CELL_MERGE_CONFLICT_MARKERS` sub-gate
    /// set to `value` for the duration, restoring it under the env lock.
    fn merge_with_markers(
        value: Option<&str>,
        base: &str,
        ours: &str,
        theirs: &str,
    ) -> CellMergeOutcome {
        let _guard = ENV_LOCK.lock();
        // SAFETY: single-threaded under ENV_LOCK; restored before unlock.
        unsafe {
            match value {
                Some(v) => std::env::set_var(CELL_MERGE_CONFLICT_MARKERS_ENV, v),
                None => std::env::remove_var(CELL_MERGE_CONFLICT_MARKERS_ENV),
            }
        }
        let out = merge_3way(base, ours, theirs);
        unsafe {
            std::env::remove_var(CELL_MERGE_CONFLICT_MARKERS_ENV);
        }
        out
    }

    /// (a) Gate ON: a true same-region same-cell overlap surfaces an
    /// operator-visible conflict containing BOTH `ours` and `theirs` verbatim, and
    /// the merged doc still round-trips (does NOT set `fell_back`).
    #[test]
    fn conflict_markers_on_surfaces_both_versions_and_round_trips() {
        let base = "<!-- agent:queue -->\n- do [#beta] original\n<!-- /agent:queue -->\n";
        let ours = "<!-- agent:queue -->\n- do [#beta] OURS-VERSION\n<!-- /agent:queue -->\n";
        let theirs = "<!-- agent:queue -->\n- do [#beta] THEIRS-VERSION\n<!-- /agent:queue -->\n";

        let out = merge_with_markers(Some("1"), base, ours, theirs);
        assert!(!out.fell_back, "marker must not break round-trip: {out:?}");
        assert_eq!(out.conflicts.len(), 1, "one conflict: {:?}", out.conflicts);

        // BOTH versions appear verbatim in the operator-visible surface.
        assert!(
            out.merged_text.contains("OURS-VERSION"),
            "ours verbatim: {}",
            out.merged_text
        );
        assert!(
            out.merged_text.contains("THEIRS-VERSION"),
            "theirs surfaced for operator resolution: {}",
            out.merged_text
        );
        // The git-style conflict rails are present.
        assert!(
            out.merged_text.contains("<<<<<<< ours"),
            "{}",
            out.merged_text
        );
        assert!(out.merged_text.contains("======="), "{}", out.merged_text);
        assert!(
            out.merged_text.contains(">>>>>>> theirs"),
            "{}",
            out.merged_text
        );
        // The active/structural list line is theirs — queue is operator-owned, so
        // theirs-wins (#provauth1/#provauth4); the marker (opt-in ON) still shows
        // both verbatim, but the active line is the operator's.
        assert!(
            out.merged_text.contains("- do [#beta] THEIRS-VERSION\n"),
            "theirs stays the active list line: {}",
            out.merged_text
        );
        // The marker is an HTML comment (framing-safe), so re-parsing yields the
        // SAME single top-level queue component.
        let parsed = element::parse(&out.merged_text).expect("merged doc parses");
        let top: Vec<&str> = parsed.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(top, vec!["queue"], "component sequence unchanged: {top:?}");
    }

    /// (b) Gate ON: disjoint-region edits (opcapture clean) and single-side edits
    /// produce NO conflict marker — only a genuine same-region overlap does.
    #[test]
    fn conflict_markers_on_no_marker_for_nonconflicting_edits() {
        // Single-side edit: ours edits beta, theirs untouched.
        let base = "<!-- agent:queue -->\n- do [#a] one\n- do [#b] two\n- do [#c] three\n<!-- /agent:queue -->\n";
        let ours = "<!-- agent:queue -->\n- do [#a] one\n- do [#b] two EDITED\n- do [#c] three\n<!-- /agent:queue -->\n";
        let out = merge_with_markers(Some("1"), base, ours, base);
        assert!(!out.fell_back);
        assert!(out.conflicts.is_empty(), "single-side edit is no conflict");
        assert!(
            !out.merged_text.contains("<<<<<<<"),
            "no conflict marker for a single-side edit: {}",
            out.merged_text
        );

        // Disjoint edits to DIFFERENT items: ours edits a, theirs edits c.
        let theirs = "<!-- agent:queue -->\n- do [#a] one\n- do [#b] two\n- do [#c] three EDITED-T\n<!-- /agent:queue -->\n";
        let ours2 = "<!-- agent:queue -->\n- do [#a] one EDITED-O\n- do [#b] two\n- do [#c] three\n<!-- /agent:queue -->\n";
        let out2 = merge_with_markers(Some("1"), base, ours2, theirs);
        assert!(!out2.fell_back);
        assert!(
            out2.conflicts.is_empty(),
            "different-item edits never conflict"
        );
        assert!(
            !out2.merged_text.contains("<<<<<<<"),
            "no marker for disjoint different-item edits: {}",
            out2.merged_text
        );
        assert!(out2.merged_text.contains("one EDITED-O"));
        assert!(out2.merged_text.contains("three EDITED-T"));

        // Disjoint same-cell edits with opcapture ON: clean op-merge, no conflict,
        // so the conflict-marker gate has nothing to surface.
        {
            let _g = ENV_LOCK.lock();
            let dbase = "<!-- agent:queue -->\n- do [#beta] the original answer body here\n<!-- /agent:queue -->\n";
            let dours = "<!-- agent:queue -->\n- do [#beta] the EDITED answer body here\n<!-- /agent:queue -->\n";
            let dtheirs = "<!-- agent:queue -->\n- do [#beta] the original answer body THERE!\n<!-- /agent:queue -->\n";
            // SAFETY: single-threaded under ENV_LOCK; both restored before unlock.
            unsafe {
                std::env::set_var(CELL_MERGE_OPCAPTURE_ENV, "1");
                std::env::set_var(CELL_MERGE_CONFLICT_MARKERS_ENV, "1");
            }
            let out3 = merge_3way(dbase, dours, dtheirs);
            unsafe {
                std::env::remove_var(CELL_MERGE_OPCAPTURE_ENV);
                std::env::remove_var(CELL_MERGE_CONFLICT_MARKERS_ENV);
            }
            assert!(!out3.fell_back);
            assert!(
                out3.conflicts.is_empty(),
                "opcapture-clean disjoint edits are no conflict: {:?}",
                out3.conflicts
            );
            assert!(
                !out3.merged_text.contains("<<<<<<<"),
                "no marker when opcapture cleanly merges: {}",
                out3.merged_text
            );
        }
    }

    /// (c) Gate ON: a strike-vs-unstrike lifecycle join is a lawful join, NOT a
    /// conflict, so it produces NO conflict marker.
    #[test]
    fn conflict_markers_on_no_marker_for_lifecycle_join() {
        let base = "<!-- agent:queue -->\n- ~~do [#abcd] x~~\n<!-- /agent:queue -->\n";
        let ours = "<!-- agent:queue -->\n- do [#abcd] x\n<!-- /agent:queue -->\n";
        let theirs = "<!-- agent:queue -->\n- ~~do [#abcd] x~~\n<!-- /agent:queue -->\n";

        let out = merge_with_markers(Some("1"), base, ours, theirs);
        assert!(!out.fell_back);
        assert!(
            out.conflicts.is_empty(),
            "lifecycle join is never a conflict: {:?}",
            out.conflicts
        );
        assert!(
            !out.merged_text.contains("<<<<<<<"),
            "no conflict marker for a lawful lifecycle join: {}",
            out.merged_text
        );
        // The struck side still wins (anti-resurrection), unchanged by this rung.
        let body = component_body(&out.merged_text, "queue");
        assert!(body.contains("~~do [#abcd] x~~"), "{body}");
    }

    /// (d) Gate explicitly OFF (kill-switch): byte-identical to the legacy
    /// behavior — ours-wins, conflict only on stderr, NO in-band marker. The
    /// default (absent) is now ON and DOES surface the marker, proving the gate
    /// flipped to default-ON-with-kill-switch.
    #[test]
    fn conflict_markers_default_off_optin_surfaces() {
        let base = "<!-- agent:queue -->\n- do [#beta] original\n<!-- /agent:queue -->\n";
        let ours = "<!-- agent:queue -->\n- do [#beta] OURS-VERSION\n<!-- /agent:queue -->\n";
        let theirs = "<!-- agent:queue -->\n- do [#beta] THEIRS-VERSION\n<!-- /agent:queue -->\n";

        // queue is operator-owned ⇒ theirs-wins. Default (absent) is OFF
        // (#provauth1/#provauth4): clean theirs-wins, NO in-band marker.
        let absent = merge_with_markers(None, base, ours, theirs);
        assert!(absent.merged_text.contains("THEIRS-VERSION"));
        assert!(
            !absent.merged_text.contains("OURS-VERSION"),
            "default OFF: losing ours not surfaced: {}",
            absent.merged_text
        );
        assert!(
            !absent.merged_text.contains("<<<<<<<"),
            "default OFF: no conflict marker: {}",
            absent.merged_text
        );
        // The conflict is still RECORDED (stderr surface) regardless of gate.
        assert_eq!(absent.conflicts.len(), 1, "conflict still recorded");

        // Explicit opt-in ("1") DOES surface both versions in-band for inspection.
        let on = merge_with_markers(Some("1"), base, ours, theirs);
        assert!(
            on.merged_text.contains("THEIRS-VERSION")
                && on.merged_text.contains("OURS-VERSION")
                && on.merged_text.contains("<<<<<<<"),
            "opt-in ON surfaces both versions in-band: {}",
            on.merged_text
        );
        // Opt-in ON must diverge from the default-OFF clean output.
        assert_ne!(
            absent.merged_text, on.merged_text,
            "opt-in must diverge from the default-OFF clean output"
        );
    }

    /// Sub-gate default-OFF + explicit opt-in + master-gate parsing
    /// (#provauth1/#provauth4 flipped the marker default to OFF).
    #[test]
    fn conflict_markers_gate_default_off_with_optin() {
        let _guard = ENV_LOCK.lock();
        // Master stays default-ON (absent) throughout the sub-gate checks.
        unsafe {
            std::env::remove_var(CELL_MERGE_ENV);
            std::env::remove_var(CELL_MERGE_CONFLICT_MARKERS_ENV);
        }
        assert!(
            !cell_merge_conflict_markers_enabled(),
            "absent ⇒ default OFF"
        );
        // Only an explicit truthy value opts the marker surfacing IN.
        for v in ["1", "true", "on", "yes", "TRUE", " On "] {
            unsafe {
                std::env::set_var(CELL_MERGE_CONFLICT_MARKERS_ENV, v);
            }
            assert!(
                cell_merge_conflict_markers_enabled(),
                "{v:?} should opt-in ON"
            );
        }
        // Falsy / empty / unrecognized ⇒ stays OFF (default).
        for v in ["0", "false", "off", "no", "FALSE", " Off ", "", "maybe"] {
            unsafe {
                std::env::set_var(CELL_MERGE_CONFLICT_MARKERS_ENV, v);
            }
            assert!(
                !cell_merge_conflict_markers_enabled(),
                "{v:?} should stay OFF"
            );
        }
        // Master kill-switch forces the sub-feature OFF regardless of its value.
        unsafe {
            std::env::set_var(CELL_MERGE_CONFLICT_MARKERS_ENV, "1");
            std::env::set_var(CELL_MERGE_ENV, "0");
        }
        assert!(
            !cell_merge_conflict_markers_enabled(),
            "master kill-switch must force the sub-feature OFF"
        );
        unsafe {
            std::env::remove_var(CELL_MERGE_ENV);
            std::env::remove_var(CELL_MERGE_CONFLICT_MARKERS_ENV);
        }
    }

    /// A conflict whose side text would itself perturb framing is NOT surfaced
    /// in-band (stays stderr-only), and the doc still round-trips.
    #[test]
    fn conflict_markers_on_skips_framing_unsafe_side_text() {
        // theirs' value carries a `-->` that would prematurely close the marker
        // comment, so the marker is declined for safety.
        let base = "<!-- agent:queue -->\n- do [#beta] original\n<!-- /agent:queue -->\n";
        let ours = "<!-- agent:queue -->\n- do [#beta] OURS-VERSION\n<!-- /agent:queue -->\n";
        let theirs =
            "<!-- agent:queue -->\n- do [#beta] THEIRS with --> inside\n<!-- /agent:queue -->\n";

        let out = merge_with_markers(Some("1"), base, ours, theirs);
        assert!(!out.fell_back, "must still round-trip: {out:?}");
        assert_eq!(out.conflicts.len(), 1, "conflict still recorded");
        assert!(
            !out.merged_text.contains("<<<<<<<"),
            "framing-unsafe side must not be surfaced in-band: {}",
            out.merged_text
        );
        // queue is operator-owned ⇒ theirs-wins; the active line is theirs (the
        // `-->` is harmless as ordinary list text, only unsafe inside a marker).
        assert!(out.merged_text.contains("THEIRS with --> inside"));
    }

    // -----------------------------------------------------------------------
    // Op-capture front-end (`#qcellmerge1` op routing): span projection,
    // op routing, op-replayed `theirs`, and composition with the engine.
    // -----------------------------------------------------------------------

    /// A simple single-component base used by the op-routing tests. Each queue
    /// item sits on its own line; the item span includes the trailing newline
    /// (the keyed-child splitter is lossless line-by-line).
    const OPDOC: &str = "\
<!-- agent:queue -->
- do [#alpha] first task
- do [#beta] second task
- do [#gamma] third task
<!-- /agent:queue -->
";

    /// `project_document_spans` tiles each component body losslessly: the item
    /// spans, concatenated in order, exactly reproduce the body text, and each
    /// span's slice equals its projected value.
    #[test]
    fn project_document_spans_tiles_body_losslessly() {
        let spans = project_document_spans(OPDOC).expect("spans project");
        assert_eq!(spans.len(), 3, "three queue items: {spans:?}");
        // Each span slices to its own value.
        for s in &spans {
            assert_eq!(&OPDOC[s.span.start..s.span.end], s.value.as_str());
        }
        // Spans are contiguous and tile the queue body with no gaps/overlap.
        for w in spans.windows(2) {
            assert_eq!(w[0].span.end, w[1].span.start, "spans must be contiguous");
        }
        // The concatenation reproduces the body between the open/close markers.
        let body_start = OPDOC.find("first task").unwrap() - "- do [#alpha] ".len();
        let body_end = OPDOC.find("<!-- /agent:queue -->").unwrap();
        let reassembled: String = spans.iter().map(|s| s.value.clone()).collect();
        assert_eq!(reassembled, &OPDOC[body_start..body_end]);
        // Identities are the durable reorder-stable keys.
        assert_eq!(spans[0].identity, "queue:0:id:alpha");
        assert_eq!(spans[2].identity, "queue:0:id:gamma");
    }

    /// An op landing wholly inside one cell routes to that cell with a
    /// cell-local offset; a delete that crosses a cell boundary forces the
    /// conservative `None` bail (caller falls back).
    #[test]
    fn route_ops_to_cells_places_by_span_and_bails_on_boundary_cross() {
        let spans = project_document_spans(OPDOC).unwrap();
        let beta = spans
            .iter()
            .find(|s| s.identity == "queue:0:id:beta")
            .unwrap();
        // Insert " THEIRS" just before beta's trailing newline (inside beta).
        let abs = OPDOC.find("second task").unwrap() + "second task".len();
        assert!(beta.span.contains_offset(abs), "offset must be in beta");
        let ops = vec![EditorOp::Insert {
            offset: abs,
            text: " THEIRS".to_string(),
        }];
        let routed = route_ops_to_cells(OPDOC, &ops).expect("routes");
        assert_eq!(routed.len(), 1, "exactly one cell touched");
        let (key, cell_ops) = routed.iter().next().unwrap();
        assert_eq!(node_key_identity(key), "queue:0:id:beta");
        // The op's offset is translated to cell-local (offset - span.start).
        match &cell_ops[0] {
            EditorOp::Insert { offset, text } => {
                assert_eq!(*offset, abs - beta.span.start, "cell-local offset");
                assert_eq!(text, " THEIRS");
            }
            other => panic!("expected insert, got {other:?}"),
        }

        // A delete spanning from inside beta into gamma crosses a boundary → bail.
        let gamma = spans
            .iter()
            .find(|s| s.identity == "queue:0:id:gamma")
            .unwrap();
        let cross_len = gamma.span.start + 1 - beta.span.start;
        let crossing = vec![EditorOp::Delete {
            offset: beta.span.start,
            len: cross_len,
        }];
        assert!(
            route_ops_to_cells(OPDOC, &crossing).is_none(),
            "boundary-crossing delete must bail to None"
        );

        // An op in structural framing (the open marker) is covered by no item
        // span → bail.
        let framing = vec![EditorOp::Insert {
            offset: 1,
            text: "x".to_string(),
        }];
        assert!(
            route_ops_to_cells(OPDOC, &framing).is_none(),
            "framing op must bail to None"
        );
    }

    #[test]
    fn admission_lineage_suppresses_only_the_intermediate_queue_revision() {
        let base = "<!-- agent:queue -->\n<!-- /agent:queue -->\n";
        let insert_at = base.find("<!-- /agent:queue -->").unwrap();
        let stale = "- Add me to channen under team.\n";
        let append_at = insert_at + stale.len() - 1;
        let typo_at = insert_at + stale.find("channen").unwrap() + "channe".len();
        let ops = vec![
            EditorOp::Insert {
                offset: insert_at,
                text: stale.to_string(),
            },
            EditorOp::Insert {
                offset: append_at,
                text: " Also verify membership.".to_string(),
            },
            EditorOp::Delete {
                offset: typo_at,
                len: 1,
            },
            EditorOp::Insert {
                offset: typo_at,
                text: "l".to_string(),
            },
        ];
        let authority = crate::crdt::replay_editor_ops(base, &ops).unwrap();
        let disk = base.replace(
            "<!-- agent:queue -->\n",
            concat!(
                "<!-- agent:queue -->\n",
                "- Add me to channen under team.\n",
                "- independent disk addition\n",
            ),
        );

        let projection =
            suppress_superseded_disk_queue_revisions(base, &disk, &authority, &authority, &ops);
        assert!(projection.authority_lineage_proven);
        assert_eq!(projection.suppressed_queue_revisions, 1);
        assert!(!projection.disk_text.contains(stale));
        assert!(
            projection
                .disk_text
                .contains("- independent disk addition\n")
        );

        let advanced_authority = authority.replace(
            "<!-- /agent:queue -->",
            "- independent disk addition\n<!-- /agent:queue -->",
        );
        let retry_projection = suppress_superseded_disk_queue_revisions(
            base,
            &disk,
            &advanced_authority,
            &authority,
            &ops,
        );
        assert!(retry_projection.authority_lineage_proven);
        assert_eq!(retry_projection.suppressed_queue_revisions, 1);
        assert!(!retry_projection.disk_text.contains(stale));
        assert!(
            retry_projection
                .disk_text
                .contains("- independent disk addition\n")
        );
    }

    /// `opcutahead` (live 2026-10-15): the operator typed `...which is not f`,
    /// a native save put that cut on disk, then the operator backspaced the `f`
    /// and kept typing. The authority's CRDT cut lags the op epoch by a few
    /// keystrokes, so the final replay is NOT the cut. The disk row is still an
    /// op-proven intermediate revision (and not a prefix of the operator's text,
    /// so the textual revision-twin projection cannot see it).
    fn op_cut_ahead_fixture() -> (String, Vec<EditorOp>, usize, String) {
        let base = "<!-- agent:queue -->\n<!-- /agent:queue -->\n".to_string();
        let close = base.find("<!-- /agent:queue -->").unwrap();
        let first = "- If a merge gets changes requested, do I amend?\n";
        let stale = "- Can the host support two review modes? One which is not f\n";
        let f_at = close + first.len() + stale.len() - 2;
        let ops = vec![
            EditorOp::Insert {
                offset: close,
                text: first.to_string(),
            },
            EditorOp::Insert {
                offset: close + first.len(),
                text: stale.to_string(),
            },
            EditorOp::Delete {
                offset: f_at,
                len: 1,
            },
            EditorOp::Insert {
                offset: f_at,
                text: "to be b".to_string(),
            },
            // The authority's CRDT cut is here; the operator kept typing.
            EditorOp::Insert {
                offset: f_at + "to be b".len(),
                text: "locked on a review".to_string(),
            },
        ];
        let disk = base.replace(
            "<!-- /agent:queue -->",
            &format!("{first}{stale}<!-- /agent:queue -->"),
        );
        (base, ops, 4, disk)
    }

    #[test]
    fn admission_lineage_suppresses_a_backspaced_revision_when_ops_run_ahead_of_the_cut() {
        let (base, ops, cut_len, disk) = op_cut_ahead_fixture();
        let cut = crate::crdt::replay_editor_ops(&base, &ops[..cut_len]).unwrap();
        assert!(cut.contains("which is not to be b\n"), "{cut}");
        let stale = "- Can the host support two review modes? One which is not f\n";
        assert!(
            !crate::revision_twin::is_revision_twin(
                stale,
                "- Can the host support two review modes? One which is not to be b"
            ),
            "precondition: the textual twin test cannot see a backspaced revision"
        );

        let projection = suppress_superseded_disk_queue_revisions(&base, &disk, &cut, &cut, &ops);
        assert!(projection.authority_lineage_proven);
        assert_eq!(projection.suppressed_queue_revisions, 1);
        assert!(
            !projection.disk_text.contains(stale),
            "{}",
            projection.disk_text
        );
        assert!(
            projection
                .disk_text
                .contains("- If a merge gets changes requested, do I amend?\n")
        );
    }

    #[test]
    fn admission_lineage_ahead_of_the_cut_keeps_independent_and_newest_rows() {
        let (base, ops, cut_len, _) = op_cut_ahead_fixture();
        let cut = crate::crdt::replay_editor_ops(&base, &ops[..cut_len]).unwrap();
        let newest = crate::crdt::replay_editor_ops(&base, &ops).unwrap();
        let newest_row =
            "- Can the host support two review modes? One which is not to be blocked on a review\n";
        assert!(newest.contains(newest_row), "{newest}");
        // Disk holds the operator's NEWEST revision (saved after the cut) plus an
        // independent row: neither is a superseded intermediate revision.
        let disk = base.replace(
            "<!-- /agent:queue -->",
            &format!(
                "- If a merge gets changes requested, do I amend?\n{newest_row}- independent disk row\n<!-- /agent:queue -->"
            ),
        );
        let projection = suppress_superseded_disk_queue_revisions(&base, &disk, &cut, &cut, &ops);
        assert!(projection.authority_lineage_proven);
        assert_eq!(projection.suppressed_queue_revisions, 0);
        assert_eq!(projection.disk_text, disk);
    }

    #[test]
    fn admission_lineage_keeps_disk_additions_without_exact_prefix_proof() {
        let base = "<!-- agent:queue -->\n<!-- /agent:queue -->\n";
        let insert_at = base.find("<!-- /agent:queue -->").unwrap();
        let ops = vec![EditorOp::Insert {
            offset: insert_at,
            text: "- operator addition\n".to_string(),
        }];
        let authority = crate::crdt::replay_editor_ops(base, &ops).unwrap();
        let disk = base.replace(
            "<!-- agent:queue -->\n",
            "<!-- agent:queue -->\n- independent disk addition\n",
        );

        let projection =
            suppress_superseded_disk_queue_revisions(base, &disk, &authority, &authority, &ops);
        assert!(projection.authority_lineage_proven);
        assert_eq!(projection.suppressed_queue_revisions, 0);
        assert_eq!(projection.disk_text, disk);
    }

    #[test]
    fn admission_lineage_keeps_disk_revision_when_ops_do_not_reconstruct_operator_cut() {
        let base = "<!-- agent:queue -->\n<!-- /agent:queue -->\n";
        let insert_at = base.find("<!-- /agent:queue -->").unwrap();
        let stale = "- draft request\n";
        let ops = vec![EditorOp::Insert {
            offset: insert_at,
            text: stale.to_string(),
        }];
        let disk = base.replace(
            "<!-- agent:queue -->\n",
            "<!-- agent:queue -->\n- draft request\n",
        );
        let unrelated_cut = base.replace(
            "<!-- agent:queue -->\n",
            "<!-- agent:queue -->\n- unrelated request\n",
        );

        let projection = suppress_superseded_disk_queue_revisions(
            base,
            &disk,
            &unrelated_cut,
            &unrelated_cut,
            &ops,
        );
        assert!(!projection.authority_lineage_proven);
        assert_eq!(projection.suppressed_queue_revisions, 0);
        assert_eq!(projection.disk_text, disk);
    }

    /// The real-op path reconstructs `theirs` from captured ops and merges via
    /// `merge_3way`: a single-sided op in one cell lands, untouched cells stay.
    #[test]
    fn merge_3way_with_ops_replays_real_ops_and_merges() {
        // theirs edits beta via a real insert; ours is unchanged from base.
        let abs = OPDOC.find("second task").unwrap() + "second task".len();
        let ops = vec![EditorOp::Insert {
            offset: abs,
            text: " THEIRS".to_string(),
        }];
        let theirs = OPDOC.replace(
            "- do [#beta] second task\n",
            "- do [#beta] second task THEIRS\n",
        );
        let out = merge_3way_with_ops(OPDOC, OPDOC, &theirs, &ops);
        assert!(!out.fell_back, "real-op path should merge, not fall back");
        assert!(out.conflicts.is_empty(), "single-sided: no conflict");
        assert!(out.merged_text.contains("second task THEIRS"));
        // Untouched cells preserved.
        assert!(out.merged_text.contains("- do [#alpha] first task\n"));
        assert!(out.merged_text.contains("- do [#gamma] third task\n"));
    }

    /// The byte-for-byte safety gate: if the routed-op replay does NOT reproduce
    /// the editor-observed `theirs` (stale / misaligned ops), the path declines
    /// (`fell_back`) instead of trusting the ops.
    #[test]
    fn merge_3way_with_ops_safety_gate_falls_back_on_stale_ops() {
        // Ops claim a " THEIRS" insert, but the supplied `theirs` text says
        // something different (DIVERGENT) — replay(base, ops) != theirs.
        let abs = OPDOC.find("second task").unwrap() + "second task".len();
        let ops = vec![EditorOp::Insert {
            offset: abs,
            text: " THEIRS".to_string(),
        }];
        let divergent_theirs = OPDOC.replace(
            "- do [#beta] second task\n",
            "- do [#beta] second task DIVERGENT\n",
        );
        let out = merge_3way_with_ops(OPDOC, OPDOC, &divergent_theirs, &ops);
        assert!(
            out.fell_back,
            "stale/misaligned ops must trip the byte-for-byte safety gate"
        );
    }

    /// A boundary-crossing op makes routing return `None`, so the op-aware path
    /// declines and the caller uses the text-diff fallback.
    #[test]
    fn merge_3way_with_ops_falls_back_on_framing_op() {
        // An op in the open-marker framing routes to no cell → fall back.
        let ops = vec![EditorOp::Insert {
            offset: 1,
            text: "x".to_string(),
        }];
        // theirs text is irrelevant here (routing bails before the safety gate).
        let out = merge_3way_with_ops(OPDOC, OPDOC, OPDOC, &ops);
        assert!(out.fell_back, "framing op must fall back");
    }

    /// COMPOSITION: the op-routed path delegates to `merge_3way`, so a same-cell
    /// concurrent edit (ours edits beta, theirs has a routed op for beta) still
    /// gets the engine's conflict-surfacing — the real-op front-end inherits the
    /// branch's engine additions.
    #[test]
    fn op_routed_same_cell_inherits_conflict_surfacing() {
        let _guard = ENV_LOCK.lock();
        // Force the conflict-marker sub-gate ON deterministically.
        unsafe {
            std::env::set_var(CELL_MERGE_CONFLICT_MARKERS_ENV, "1");
        }
        // ours edits beta one way; theirs' real op edits beta a DIFFERENT way to
        // the SAME region → a genuine same-cell conflict after delegation.
        let ours = OPDOC.replace(
            "- do [#beta] second task\n",
            "- do [#beta] second task OURS-VERSION\n",
        );
        let abs = OPDOC.find("second task").unwrap() + "second task".len();
        let ops = vec![EditorOp::Insert {
            offset: abs,
            text: " THEIRS-VERSION".to_string(),
        }];
        let theirs = OPDOC.replace(
            "- do [#beta] second task\n",
            "- do [#beta] second task THEIRS-VERSION\n",
        );
        let out = merge_3way_with_ops(OPDOC, &ours, &theirs, &ops);
        unsafe {
            std::env::remove_var(CELL_MERGE_CONFLICT_MARKERS_ENV);
        }
        assert!(!out.fell_back, "real-op path should merge: {out:?}");
        assert_eq!(
            out.conflicts.len(),
            1,
            "same-cell divergence surfaces a conflict via merge_3way: {:?}",
            out.conflicts
        );
        let c = &out.conflicts[0];
        assert_eq!(c.identity, "queue:0:id:beta");
        assert!(c.ours.contains("OURS-VERSION"));
        assert!(c.theirs.contains("THEIRS-VERSION"));
        // Conflict-surfacing (engine addition) reached the op-routed result:
        // both versions appear in-band via the surfaced marker block.
        assert!(
            out.merged_text.contains("OURS-VERSION") && out.merged_text.contains("THEIRS-VERSION"),
            "op-routed path must inherit in-band conflict-surfacing: {}",
            out.merged_text
        );
    }

    /// COMPOSITION: the op-routed path also inherits the disjoint-edit
    /// `op_level_merge` — two real ops in DIFFERENT regions of the SAME cell
    /// converge with BOTH preserved and NO conflict.
    #[test]
    fn op_routed_disjoint_same_cell_edits_inherit_op_level_merge() {
        let _guard = ENV_LOCK.lock();
        // Ensure the opcapture sub-gate is at its default-ON behavior.
        unsafe {
            std::env::remove_var(CELL_MERGE_OPCAPTURE_ENV);
        }
        // ours appends to the END of beta's text; theirs' real op inserts at the
        // START of beta's content — disjoint regions of the same cell.
        let ours = OPDOC.replace(
            "- do [#beta] second task\n",
            "- do [#beta] second task OURS_TAIL\n",
        );
        // theirs op: insert "THEIRS_HEAD " right after "[#beta] ".
        let head_abs = OPDOC.find("second task").unwrap();
        let ops = vec![EditorOp::Insert {
            offset: head_abs,
            text: "THEIRS_HEAD ".to_string(),
        }];
        let theirs = OPDOC.replace(
            "- do [#beta] second task\n",
            "- do [#beta] THEIRS_HEAD second task\n",
        );
        let out = merge_3way_with_ops(OPDOC, &ours, &theirs, &ops);
        assert!(!out.fell_back, "real-op path should merge: {out:?}");
        assert!(
            out.conflicts.is_empty(),
            "disjoint same-cell edits must converge with no conflict: {:?}",
            out.conflicts
        );
        assert!(
            out.merged_text.contains("THEIRS_HEAD") && out.merged_text.contains("OURS_TAIL"),
            "both disjoint edits must survive (op_level_merge): {}",
            out.merged_text
        );
    }

    /// When ops are ABSENT, the merge takes the existing text-diff path
    /// (`merge_3way`), proving the op front-end is purely additive — nothing is
    /// wasted in the degraded (no-capture) mode.
    #[test]
    fn ops_absent_uses_text_diff_path() {
        // ours edits alpha, theirs edits gamma — different cells, no ops.
        let ours = OPDOC.replace(
            "- do [#alpha] first task\n",
            "- do [#alpha] first task OURS\n",
        );
        let theirs = OPDOC.replace(
            "- do [#gamma] third task\n",
            "- do [#gamma] third task THEIRS\n",
        );
        // Direct text-diff engine call (the path merge_inner uses when ops==None).
        let out = merge_3way(OPDOC, &ours, &theirs);
        assert!(!out.fell_back);
        assert!(out.conflicts.is_empty());
        assert!(out.merged_text.contains("first task OURS"));
        assert!(out.merged_text.contains("third task THEIRS"));
    }
}
