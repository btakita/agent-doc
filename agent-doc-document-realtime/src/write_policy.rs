//! Deterministic write/reconnect policy for realtime document mutations.
//!
//! The caller owns IO, editor IPC, git inspection, and flow logging. This
//! module owns only pure decisions about when a visible document mutation is
//! allowed to proceed.

use agent_doc_document::commit_normalization::{
    normalize_component_content_for_absorb, redact_component_contents_for_absorb,
};
use agent_doc_document::transient_markers::{
    strip_boundary_markers, strip_legacy_queue_active_frontmatter,
};
use agent_doc_document::write_normalization::strip_boundary_for_dedup;
use agent_doc_element::element;
use agent_doc_element_exchange::{
    normalization_target_counts, normalize_exchange_prefixes_for_targets,
};
use agent_doc_flow::types::{FlowEvent, FlowName, FlowOutcome, FlowStage};
use agent_doc_prompt_lines::{
    line_looks_like_plain_response_after_prompt, text_line_looks_like_prompt_target,
};
use agent_doc_queue::queue_prompt_drift::queue_prompt_deletions_between;
use agent_doc_turn::closeout_signal::line_is_carry_forward_signal;
use agent_doc_turn::response_replay::response_materialized_in_content;
use anyhow::Result;
use lazily::{ThreadSafeContext, ThreadSafeStateMachine};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashSet};

fn content_hash(content: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(content.as_bytes());
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VisibleWriteTypingFacts {
    pub idle_reached: bool,
    pub timeout_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VisibleWriteDecision {
    Apply,
    DeferActiveTyping,
}

/// Admission for a CP-authored CRDT write while a previous canonical frontier
/// may still be in flight to editor replicas. A new write is backpressured until
/// every live editor projects the visible frontier; callers may coalesce queued intent
/// to the latest target while waiting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrdtWriteAdmission {
    ApplyLatest,
    WaitForDeliveryProjection,
}

pub const fn decide_crdt_write_admission(delivery_converged: bool) -> CrdtWriteAdmission {
    if delivery_converged {
        CrdtWriteAdmission::ApplyLatest
    } else {
        CrdtWriteAdmission::WaitForDeliveryProjection
    }
}

/// Evidence available when the bounded foreground wait for an editor delivery
/// projection observation expires. Canonical retention and editor visibility are deliberately
/// separate facts: a retained target may finish delivery asynchronously, but a
/// missing or superseded target must still fail closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CrdtWriteCompletionEvidence {
    pub exact_target_retained: bool,
    pub async_delivery_recovery_active: bool,
    pub delivery_converged: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrdtWriteCompletion {
    VisibleAndAcknowledged,
    RetainedForAsyncDelivery,
    BlockMissingRetention,
}

pub const fn decide_crdt_write_completion(
    evidence: CrdtWriteCompletionEvidence,
) -> CrdtWriteCompletion {
    if evidence.delivery_converged {
        CrdtWriteCompletion::VisibleAndAcknowledged
    } else if evidence.exact_target_retained && evidence.async_delivery_recovery_active {
        CrdtWriteCompletion::RetainedForAsyncDelivery
    } else {
        CrdtWriteCompletion::BlockMissingRetention
    }
}

/// Semantic settlement of a repair effect after authority is observed again.
///
/// The repair target is a generation-fenced proposal, not permanent authority.
/// A live editor may publish a newer operator cut after that proposal is
/// applied. Exact byte equality therefore proves the common case, while a
/// newer cut is equally settled when the semantic defect is absent from it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SemanticRepairSettlement {
    ExactTarget,
    AdvancedCanonicalAuthority,
    RepairStillPresent,
    /// The observation is structurally valid, but carries no proof that it is
    /// descended from the repair target. Treating arbitrary valid bytes as a
    /// successful repair would let a concurrent replacement erase the target.
    UnprovenAdvancedAuthority,
}

pub const fn decide_semantic_repair_settlement(
    exact_target_observed: bool,
    observed_still_requires_repair: bool,
    advanced_authority_proven: bool,
) -> SemanticRepairSettlement {
    if exact_target_observed {
        SemanticRepairSettlement::ExactTarget
    } else if observed_still_requires_repair {
        SemanticRepairSettlement::RepairStillPresent
    } else if advanced_authority_proven {
        SemanticRepairSettlement::AdvancedCanonicalAuthority
    } else {
        SemanticRepairSettlement::UnprovenAdvancedAuthority
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrdtRetryAdmission {
    StartDrain,
    RetainUntilBackoffExpires,
}

pub const fn decide_crdt_retry_admission(backoff_scheduled: bool) -> CrdtRetryAdmission {
    if backoff_scheduled {
        CrdtRetryAdmission::RetainUntilBackoffExpires
    } else {
        CrdtRetryAdmission::StartDrain
    }
}

/// Rebase one durable agent target over the currently converged editor cut.
///
/// This is the pure semantic owner shared by foreground reconnect recovery and
/// controller-generation retained delivery. It preserves operator changes,
/// reconciles superseded response targets, and refuses unsafe whole-document
/// fallbacks through the CRDT component merge.
pub fn rebase_agent_candidate_over_editor_cut(
    merge_base: &str,
    agent_target: &str,
    editor_cut: &str,
) -> Result<String> {
    rebase_agent_candidate_over_editor_cut_reconciled(merge_base, agent_target, editor_cut)
        .map(|rebase| rebase.rebased)
}

/// One rebase result together with the editor cut it was rebased onto, after
/// superseded response targets were reconciled out of that cut.
struct ReconciledRebase {
    rebased: String,
    editor_reconciled: String,
    /// The merge base the rebase used: `#dupwrite` advances a binary-owned
    /// projection the cut alone shows into it, so it is not operator text.
    merge_base: String,
}

/// `typingdupe` (1): advance a retained intent's base over every component the
/// retained chain never wrote.
///
/// A retained intent is a (base, target) pair whose difference is the agent's
/// unapplied op. Composition and refinement keep the chain's ORIGINAL base
/// while the successor target is derived over a newer cut (`current_cut`). A
/// component the agent never touched then carries the newer operator text in
/// the target and an older snapshot of it in the base: the pair claims the
/// operator's typing as agent-authored, and a later rebase over a still newer
/// operator cut keeps both versions of the line.
///
/// For each top-level component the chain left unchanged (`chain_target` body
/// equals `chain_base` body) the returned base takes `current_cut`'s body.
///
/// So does a component the chain wrote whose change `current_cut`
/// does not show yet (no line the chain added is in the cut beyond the base's
/// copies, and every line the chain removed is still there). The cut then holds
/// no agent op in that component, so everything it changed over `chain_base`
/// is the operator's. Keeping `chain_base` there made each successor claim the
/// operator's rows, typed into the very queue an ack struck, as agent text,
/// and the next composition or retained rebase kept them twice.
///
/// A component the chain wrote and the cut already shows keeps `chain_base`'s
/// body, so a chain response a reconnecting editor never received still reads
/// as agent text. The framing is `current_cut`'s, since the chain did not
/// write it.
///
/// `None` when the chain's change is not component-scoped (it changed framing
/// or the component layout), or `current_cut` holds a different component
/// layout: the caller then keeps `chain_base`.
pub fn advance_retained_base_over_untouched_components(
    chain_base: &str,
    chain_target: &str,
    current_cut: &str,
) -> Option<String> {
    use agent_doc_element::component_scope::{
        ComponentWriteScope, changed_component_scope, replace_component_bodies,
        top_level_component_bodies,
    };
    let footprint = changed_component_scope(chain_base, chain_target)?;
    let base_bodies = top_level_component_bodies(chain_base)?;
    let target_bodies = top_level_component_bodies(chain_target)?;
    let cut_bodies = top_level_component_bodies(current_cut)?;
    let body_of =
        |doc: &str,
         bodies: &[agent_doc_element::component_scope::TopLevelComponentBody],
         component: &agent_doc_element::component_scope::ScopedComponent| {
            bodies
                .iter()
                .find(|candidate| &candidate.component == component)
                .map(|candidate| doc[candidate.body.clone()].to_string())
        };
    let mut kept = Vec::new();
    for component in footprint.components() {
        let base = body_of(chain_base, &base_bodies, component)?;
        let target = body_of(chain_target, &target_bodies, component)?;
        let cut = body_of(current_cut, &cut_bodies, component)?;
        if chain_change_visible_in_cut(&base, &target, &cut) {
            kept.push(component.clone());
        }
    }
    replace_component_bodies(current_cut, chain_base, &ComponentWriteScope::new(kept))
}

/// Whether `cut` shows any of the line-level change `base` ->
/// `target` (counted with multiplicity; blank lines ignored). A line the
/// change added that the cut holds more often than the base, or a line it
/// removed that the cut holds less often, is visible.
fn chain_change_visible_in_cut(base: &str, target: &str, cut: &str) -> bool {
    fn counts(body: &str) -> std::collections::HashMap<&str, usize> {
        let mut counts = std::collections::HashMap::new();
        for line in body.lines().filter(|line| !line.trim().is_empty()) {
            *counts.entry(line).or_insert(0) += 1;
        }
        counts
    }
    if cut == base {
        return false;
    }
    let (base, target, cut) = (counts(base), counts(target), counts(cut));
    let count = |counts: &std::collections::HashMap<&str, usize>, line: &str| {
        counts.get(line).copied().unwrap_or(0)
    };
    let added_visible = target.iter().any(|(line, &copies)| {
        copies > count(&base, line) && count(&cut, line) > count(&base, line)
    });
    let removed_visible = base
        .iter()
        .any(|(line, &copies)| copies > count(&target, line) && count(&cut, line) < copies);
    added_visible || removed_visible
}

/// `typingdupe` (2): drop, from an agent target, every component whose whole
/// change over `merge_base` is an older snapshot of what the operator is still
/// typing in `editor_cut`.
///
/// Defense in depth for any retention path that pairs a newer cut of the
/// operator's text with an older base (see
/// [`advance_retained_base_over_untouched_components`] for the composition
/// path). A component qualifies only when the operator changed it too and,
/// line by line, the target's change is the operator's: every line the target
/// removed from the base the cut removed as well, and every line the target
/// added is a line the cut added, or a strict prefix of one (the operator kept
/// typing it). Queue attempt projections are ignored for that comparison: a
/// bare authored row and its later `🟡 [#owner#generation]` projection are the
/// same operator line. Such a component carries no agent op, so the rebase must
/// take the operator's body as is; a line-level 3-way merge would otherwise
/// keep both the stale prefix and the finished/projected line.
///
/// Returns the target with those components reset to `merge_base`'s bodies,
/// plus the components reset; `None` when nothing qualifies or the three texts
/// do not share one component layout.
pub fn neutralize_stale_operator_typing_snapshots(
    merge_base: &str,
    agent_target: &str,
    editor_cut: &str,
) -> Option<(
    String,
    agent_doc_element::component_scope::ComponentWriteScope,
)> {
    use agent_doc_element::component_scope::{
        ComponentWriteScope, changed_component_scope, replace_component_bodies,
        top_level_component_bodies,
    };
    fn projection_neutral_line(line: &str) -> String {
        let indent = line.len() - line.trim_start().len();
        let rest = &line[indent..];
        let Some((bullet, body)) = rest
            .strip_prefix("- ")
            .map(|body| ("- ", body))
            .or_else(|| rest.strip_prefix("* ").map(|body| ("* ", body)))
        else {
            return line.to_string();
        };
        format!(
            "{}{}{}",
            &line[..indent],
            bullet,
            agent_doc_element_queue::strip_attempt_projection_prefix(body)
        )
    }
    fn line_counts(
        body: &str,
        neutralize_attempt_projection: bool,
    ) -> std::collections::HashMap<String, usize> {
        let mut counts = std::collections::HashMap::new();
        for line in body.lines() {
            let line = if neutralize_attempt_projection {
                projection_neutral_line(line)
            } else {
                line.to_string()
            };
            *counts.entry(line).or_insert(0) += 1;
        }
        counts
    }
    /// Lines of `after` beyond their count in `before`, with multiplicity.
    fn added(before: &str, after: &str, neutralize_attempt_projection: bool) -> Vec<String> {
        let mut remaining = line_counts(before, neutralize_attempt_projection);
        let mut added = Vec::new();
        for line in after.lines() {
            let line = if neutralize_attempt_projection {
                projection_neutral_line(line)
            } else {
                line.to_string()
            };
            match remaining.get_mut(&line) {
                Some(count) if *count > 0 => *count -= 1,
                _ => added.push(line),
            }
        }
        added
    }

    let target_scope = changed_component_scope(merge_base, agent_target)?;
    if target_scope.is_empty() {
        return None;
    }
    let base_bodies = top_level_component_bodies(merge_base)?;
    let target_bodies = top_level_component_bodies(agent_target)?;
    let cut_bodies = top_level_component_bodies(editor_cut)?;
    if cut_bodies.len() != base_bodies.len()
        || cut_bodies
            .iter()
            .zip(&base_bodies)
            .any(|(cut, base)| cut.component != base.component)
    {
        return None;
    }
    let mut neutralized = Vec::new();
    for ((base, target), cut) in base_bodies.iter().zip(&target_bodies).zip(&cut_bodies) {
        if !target_scope.contains(&base.component.name, base.component.occurrence) {
            continue;
        }
        let base_body = &merge_base[base.body.clone()];
        let target_body = &agent_target[target.body.clone()];
        let cut_body = &editor_cut[cut.body.clone()];
        if cut_body == base_body {
            // The operator did not change this component: nothing in the
            // target's change can be attributed to the operator's typing.
            continue;
        }
        let neutralize_attempt_projection = base.component.name == "queue";
        let target_added = added(base_body, target_body, neutralize_attempt_projection);
        let cut_added = added(base_body, cut_body, neutralize_attempt_projection);
        let target_removed = added(target_body, base_body, neutralize_attempt_projection);
        let cut_removed = added(cut_body, base_body, neutralize_attempt_projection);
        let mut cut_removed_counts: std::collections::HashMap<&str, usize> =
            std::collections::HashMap::new();
        for line in &cut_removed {
            *cut_removed_counts.entry(line.as_str()).or_insert(0) += 1;
        }
        let removals_are_the_operators = target_removed.iter().all(|line| match cut_removed_counts
            .get_mut(line.as_str())
        {
            Some(count) if *count > 0 => {
                *count -= 1;
                true
            }
            _ => false,
        });
        let base_lines: Vec<String> = base_body
            .lines()
            .map(|line| {
                if neutralize_attempt_projection {
                    projection_neutral_line(line)
                } else {
                    line.to_string()
                }
            })
            .collect();
        let cut_lines: Vec<String> = cut_body
            .lines()
            .map(|line| {
                if neutralize_attempt_projection {
                    projection_neutral_line(line)
                } else {
                    line.to_string()
                }
            })
            .collect();
        // Row identity, not a scan of the component. Each added target line is
        // one document-model row; it is compared only to cut rows that share
        // that row's work text (exact, prefix, or the 8-character identity
        // bucket `revised_typing_cut` requires). Unchanged components never
        // reach here (`changed_component_scope`).
        let additions_are_the_operators =
            additions_are_operator_typing(&target_added, &cut_added, &cut_lines, &base_lines);
        if removals_are_the_operators && additions_are_the_operators {
            neutralized.push(base.component.clone());
        }
    }
    if neutralized.is_empty() {
        return None;
    }
    let scope = ComponentWriteScope::new(neutralized);
    let target = replace_component_bodies(agent_target, merge_base, &scope)?;
    Some((target, scope))
}

/// `#dupwrite`: the line-level result of
/// [`neutralize_stale_queue_row_copies`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaleQueueRowNeutralization {
    /// The older target without its stale copies of rows the newer side holds.
    pub target: String,
    /// The merge base with each binary-owned projection the newer side shows on
    /// a row the older target really changed taken as base text.
    pub base: String,
    /// Older-target lines reverted to base, or dropped.
    pub reverted: usize,
    /// Base rows advanced to the newer side's projection.
    pub advanced: usize,
}

/// The work text of one queue-component line: list marker, `###` heading,
/// lifecycle/intake projection and owner annotations removed, whitespace
/// collapsed. A line typed before its `- ` list marker reads the same.
fn queue_line_row(line: &str) -> String {
    let trimmed = line.trim();
    let body = queue_list_row_body(trimmed).unwrap_or(trimmed);
    queue_row_work(body, None)
}

/// Shortest row text a typing-lineage prefix match accepts. Shorter rows
/// (`do`, `go`) are too generic to prove one row was typed into the other.
const STALE_ROW_PREFIX_MIN_CHARS: usize = 8;

/// Whether `older` and `newer` are two cuts of one row the operator typed:
/// the same work text, or one a prefix of the other (typed on, or its tail
/// deleted).
fn same_typed_row(older: &str, newer: &str) -> bool {
    if older.is_empty() || newer.is_empty() {
        return false;
    }
    if older == newer {
        return true;
    }
    let (short, long) = if older.len() < newer.len() {
        (older, newer)
    } else {
        (newer, older)
    };
    short.chars().count() >= STALE_ROW_PREFIX_MIN_CHARS && long.starts_with(short)
}

/// Most text a revised keystroke cut may have abandoned (`#q-7f92b345a50c`).
const TYPING_REVISION_MAX_TAIL_CHARS: usize = 16;

/// Shortest in-order run of a keystroke cut that counts as surviving in the
/// finished row (`#q-409fe052d204`). Shorter matches are coincidental letters
/// of unrelated text and count as abandoned.
const TYPING_REVISION_MIN_KEPT_RUN: usize = 4;

/// Most separate places a revised keystroke cut may differ from the finished
/// row (`#q-409fe052d204`). The operator inserts text anywhere, but abandons
/// cut text in at most one place: one typo backspaced.
const TYPING_REVISION_MAX_HUNKS: usize = 4;

/// A row longer than this is a replacement, not a character diff of a keystroke
/// cut. Character Myers of a multi-kilobyte row is what pegged the controller
/// while a pane-layout command waited (`#tmux-effect-not-started`).
const TYPING_REVISION_MAX_BYTES: usize = 2048;

/// `#q-7f92b345a50c`, `#q-409fe052d204`: whether `older` is a keystroke cut of
/// `newer` that the operator revised before typing on: the two share a
/// prefix, and every other character of `older` survives in `newer` in long
/// in-order runs, except a short abandoned remainder (a typo the operator
/// backspaced). The operator may have inserted text anywhere, not only at the
/// end.
///
/// Measured on haiven-dev `tasks/sdk/sdk-dev.md`:
///
/// - 2026-12-06T13:15:10Z-13:15:26Z: an agent target carried the cut
///   `- … Should we unify the appss ` while the operator, having backspaced
///   the stray `s`, finished the row
///   `- … Should we unify the apps table name with the /games route?`.
/// - 2026-12-11T07:13:04Z-07:13:41Z: an agent target carried the cut
///   `  - Can we merge in <#496> and close <#496> ` while the operator
///   inserted ` into haiven-sdk#495` in the middle, typed `?` and deleted the
///   trailing space. Requiring a short abandoned *tail* missed it, and the
///   write added the cut back as a second row that dispatched as a duplicate
///   prompt.
///
/// Neither cut is a prefix of the finished row, so the prefix-only typing
/// guards kept each as a second row.
///
/// The surviving text must hold the operator's typing, not text carried over
/// from a base line: `anchor_chars` is the longest prefix `older` shares with
/// any base line, and the surviving runs must exceed it by at least
/// [`STALE_ROW_PREFIX_MIN_CHARS`] and by more than twice the abandoned text.
/// An agent suffix on a base row (`R (done)` beside the operator's
/// `R and the docs site`) or an agent's new value for a base field
/// (`- **Status:** reported` beside `- **Status:** lost`) keeps at most a few
/// coincidental characters past the base text, so it never qualifies; nor
/// does abandoned text that carries a binary marker (`[#`, `~~`), or a
/// rewrite that abandons more than [`TYPING_REVISION_MAX_TAIL_CHARS`]
/// characters, abandons text in more than one place, or differs in more than
/// [`TYPING_REVISION_MAX_HUNKS`] places.
fn revised_typing_cut(older: &str, newer: &str, anchor_chars: usize) -> bool {
    use similar::{Algorithm, DiffTag, capture_diff_slices};

    let older = older.trim_end();
    let newer = newer.trim_end();
    if older.is_empty() || older == newer || newer.starts_with(older) {
        return false;
    }
    if older.len() > TYPING_REVISION_MAX_BYTES || newer.len() > TYPING_REVISION_MAX_BYTES {
        return false;
    }
    let shared = older
        .chars()
        .zip(newer.chars())
        .take_while(|(a, b)| a == b)
        .count();
    if shared < STALE_ROW_PREFIX_MIN_CHARS {
        return false;
    }
    let old: Vec<char> = older.chars().collect();
    let new: Vec<char> = newer.chars().collect();
    // Each abandoned stretch of `older`, contiguous across the coincidental
    // short matches inside it, so a marker split by one is still seen.
    let mut kept = 0usize;
    let mut abandoned: Vec<String> = Vec::new();
    let mut hunks = 0usize;
    let mut current: Option<String> = None;
    for op in capture_diff_slices(Algorithm::Myers, &old, &new) {
        let range = op.old_range();
        let survives = op.tag() == DiffTag::Equal
            && (range.start == 0 || range.len() >= TYPING_REVISION_MIN_KEPT_RUN);
        if survives {
            kept += range.len();
            abandoned.extend(current.take());
            continue;
        }
        let stretch = current.get_or_insert_with(|| {
            hunks += 1;
            String::new()
        });
        stretch.extend(&old[range]);
    }
    abandoned.extend(current);
    let abandoned_chars: usize = abandoned.iter().map(|text| text.chars().count()).sum();
    let typed = kept.saturating_sub(anchor_chars);
    abandoned_chars <= TYPING_REVISION_MAX_TAIL_CHARS
        && abandoned.iter().filter(|text| !text.is_empty()).count() <= 1
        && hunks <= TYPING_REVISION_MAX_HUNKS
        && !abandoned
            .iter()
            .any(|text| text.contains("[#") || text.contains("~~"))
        && typed >= STALE_ROW_PREFIX_MIN_CHARS
        && typed > 2 * abandoned_chars
}

/// Characters `line` shares, as a prefix, with the non-blank line of `base`
/// it shares the most with: the text `line` carried over from a base line
/// (a value the agent replaced, a row it extended) rather than typed.
///
/// Production uses [`SortedLineIndex::longest_shared_prefix`]. This scan is
/// the test oracle for that index.
#[cfg(test)]
fn typing_anchor_chars<'a>(line: &str, base: impl IntoIterator<Item = &'a str>) -> usize {
    let line = line.trim_end();
    base.into_iter()
        .filter(|base| !base.trim().is_empty())
        .map(|base| shared_prefix_chars(line, base.trim_end()))
        .max()
        .unwrap_or(0)
}

fn shared_prefix_chars(left: &str, right: &str) -> usize {
    left.chars()
        .zip(right.chars())
        .take_while(|(a, b)| a == b)
        .count()
}

/// First `chars` characters of `text`, on a char boundary.
fn prefix_chars(text: &str, chars: usize) -> &str {
    match text.char_indices().nth(chars) {
        Some((index, _)) => &text[..index],
        None => text,
    }
}

/// Work-text lines in sort order, so a row's exact match, prefix range, and
/// longest shared prefix are lookups. A changed component addresses its rows
/// by that work text (the document model's item identity) instead of pairing
/// every line with every other line.
struct SortedLineIndex<'a> {
    lines: Vec<&'a str>,
}

impl<'a> SortedLineIndex<'a> {
    fn new(lines: impl IntoIterator<Item = &'a str>) -> Self {
        let mut lines: Vec<&str> = lines.into_iter().collect();
        lines.sort_unstable();
        lines.dedup();
        Self { lines }
    }

    fn contains(&self, line: &str) -> bool {
        self.lines.binary_search(&line).is_ok()
    }

    /// Lines that start with `prefix`, in order. Empty `prefix` matches nothing:
    /// a blank row is not an identity.
    fn prefix_range(&self, prefix: &str) -> &[&'a str] {
        if prefix.is_empty() {
            return &[];
        }
        let start = self.lines.partition_point(|line| *line < prefix);
        let end = start + self.lines[start..].partition_point(|line| line.starts_with(prefix));
        &self.lines[start..end]
    }

    /// Longest prefix `line` shares with any indexed line.
    ///
    /// In a sorted set that partner is one of the two lines adjacent to the
    /// insertion point.
    fn longest_shared_prefix(&self, line: &str) -> usize {
        if self.lines.is_empty() || line.is_empty() {
            return 0;
        }
        let index = self.lines.partition_point(|candidate| *candidate < line);
        let mut best = 0usize;
        if index < self.lines.len() {
            best = shared_prefix_chars(line, self.lines[index]);
        }
        if index > 0 {
            best = best.max(shared_prefix_chars(line, self.lines[index - 1]));
        }
        best
    }
}

/// Whether every line in `target_added` is the operator's cut of a line in
/// `cut_added`: the same line, a strict prefix of one, or a revised keystroke
/// cut (`#q-7f92b345a50c`) of one row that shares its work-text identity.
fn additions_are_operator_typing(
    target_added: &[String],
    cut_added: &[String],
    cut_lines: &[String],
    base_lines: &[String],
) -> bool {
    if target_added.is_empty() {
        return false;
    }
    let cut_added_index = SortedLineIndex::new(cut_added.iter().map(String::as_str));
    let cut_present = SortedLineIndex::new(cut_lines.iter().map(|line| line.trim_end()));
    let base_index = SortedLineIndex::new(
        base_lines
            .iter()
            .map(|line| line.trim_end())
            .filter(|line| !line.trim().is_empty()),
    );
    target_added.iter().all(|line| {
        if cut_added_index.contains(line) {
            return true;
        }
        let typed = line.trim_end();
        if typed.trim().is_empty() {
            return false;
        }
        if cut_added_index
            .prefix_range(typed)
            .iter()
            .any(|candidate| candidate.len() > typed.len())
        {
            return true;
        }
        // `revised_typing_cut` is false unless the two rows share an
        // 8-character prefix and the cut no longer holds `typed` anywhere.
        let identity = prefix_chars(typed, STALE_ROW_PREFIX_MIN_CHARS);
        if identity.chars().count() < STALE_ROW_PREFIX_MIN_CHARS || cut_present.contains(typed) {
            return false;
        }
        let anchor = base_index.longest_shared_prefix(typed);
        cut_added_index
            .prefix_range(identity)
            .iter()
            .any(|candidate| revised_typing_cut(typed, candidate, anchor))
    })
}

/// `#typingsnapshotrows`: whether the older side's id-less row `older` is a
/// keystroke cut of the row `newer` the operator typed on, at any length.
///
/// [`same_typed_row`] needs [`STALE_ROW_PREFIX_MIN_CHARS`] before a prefix
/// proves one row, because a short row compared in either direction can be
/// unrelated. Typing on is one direction: the newer side's row extends the
/// older one. Measured on tasks/agent-doc/agent-doc-bugs.md
/// 2026-12-03T07:20:34Z-07:20:41Z: successive retained targets each carried
/// one cut of the operator's `- #gh-fix https://…/issues/485`, and `#g` (2
/// characters) and `#gh-fix` (7) were each kept as a separate row beside the
/// finished one. A binary-inserted row carries a `[#…]` id, so an id-bearing
/// older row still needs the minimum. The caller also requires that the newer
/// side holds no row with `older`'s text: a short row the newer cut still
/// shows is its own row (`- do` beside `- do the release notes now`).
fn typed_on_short_row(older: &str, newer: &str) -> bool {
    !older.is_empty()
        && !older.contains("[#")
        && newer.len() > older.len()
        && newer.starts_with(older)
}

/// `#dupwrite`: drop, line by line, the older side's stale copies of queue
/// rows before a 3-way merge with a newer side.
///
/// Measured on tasks/agent-doc/agent-doc-bugs.md 2026-11-24T17:17:36Z-
/// 17:18:19Z: one retained chain (progressive editor-reconnect cuts, a
/// completion-feedback write, a mechanical closeout and a backlog strike)
/// wrote the claim marker of a row in `agent:run` while the operator typed two
/// rows below it. [`neutralize_stale_operator_typing_snapshots`] resets only a
/// whole component with no agent op, and the marker was one, so each merge
/// kept every snapshot of the operator's rows (one before its `- ` list
/// marker, some with a `📥` intake projection) beside the newer one, and the
/// claim row once per marker (`☑️`, `⚠️`, struck twice).
///
/// In each queue component (`queue`, `run`, `loop`) both sides changed, every
/// line the older target added over `merge_base` is reverted when it is not
/// the agent's op:
///
/// - **A stale row copy**: it differs from a line the newer side added at the
///   same depth under the same parent, but its work text
///   ([`queue_line_row`]) is the same, or one is a prefix of the other (at
///   least [`STALE_ROW_PREFIX_MIN_CHARS`]; the operator typed on, or deleted
///   the tail). An id-less older row the newer one extends is a stale copy at
///   any length when the newer side no longer shows it
///   ([`typed_on_short_row`]). The newer side holds the row's latest text. A
///   byte-identical line at the same place stays: the merge aligns it.
/// - **A superseded projection**: its work text is a base row's, it replaced
///   that row, and the newer side changed or removed the row too. A lifecycle
///   or intake marker is binary-owned and repainted from the ledger; the newer
///   side's change of the row wins.
///
/// A reverted line becomes the base row it replaced (one whose work text it
/// extends), or is dropped when it replaced none.
///
/// Symmetrically, a base row the older target really changed (struck,
/// retitled, deleted) while the newer side only re-projected its marker is
/// advanced to the newer side's projection in the returned base, so the merge
/// takes the older target's change instead of keeping both rows.
///
/// `None` when nothing changes or the texts do not share one component layout.
pub fn neutralize_stale_queue_row_copies(
    merge_base: &str,
    older_target: &str,
    newer: &str,
) -> Option<StaleQueueRowNeutralization> {
    use agent_doc_element::component_scope::top_level_component_bodies;
    use std::collections::{HashMap, HashSet};

    /// One body line with its queue identity: the work text, its list depth
    /// and its parent row's work text (rows with the same text under two
    /// different parents are two rows).
    struct QueueLine<'a> {
        text: &'a str,
        row: String,
        indent: usize,
        parent: Option<String>,
    }
    fn queue_lines(body: &str) -> Vec<QueueLine<'_>> {
        let mut lines: Vec<QueueLine<'_>> = Vec::new();
        for text in body.split_inclusive('\n') {
            let indent = text.len() - text.trim_start_matches(' ').len();
            let parent = lines
                .iter()
                .rev()
                .find(|line| line.indent < indent && !line.row.is_empty())
                .map(|line| line.row.clone());
            lines.push(QueueLine {
                text,
                row: queue_line_row(text),
                indent,
                parent,
            });
        }
        lines
    }
    /// The same row at the same place: same depth, the same (or a typed-on)
    /// parent, and `rows` relating the two work texts.
    fn same_place(a: &QueueLine<'_>, b: &QueueLine<'_>) -> bool {
        a.indent == b.indent
            && match (&a.parent, &b.parent) {
                (None, None) => true,
                (Some(a), Some(b)) => same_typed_row(a, b),
                _ => false,
            }
    }
    fn added(before: &[QueueLine<'_>], after: &[QueueLine<'_>]) -> Vec<bool> {
        let mut remaining: HashMap<&str, usize> = HashMap::new();
        for line in before {
            *remaining.entry(line.text.trim_end()).or_insert(0) += 1;
        }
        after
            .iter()
            .map(|line| match remaining.get_mut(line.text.trim_end()) {
                Some(count) if *count > 0 => {
                    *count -= 1;
                    false
                }
                _ => !line.text.trim().is_empty(),
            })
            .collect()
    }

    let base_bodies = top_level_component_bodies(merge_base)?;
    let target_bodies = top_level_component_bodies(older_target)?;
    let newer_bodies = top_level_component_bodies(newer)?;
    if base_bodies.len() != target_bodies.len()
        || base_bodies.len() != newer_bodies.len()
        || base_bodies
            .iter()
            .zip(&target_bodies)
            .zip(&newer_bodies)
            .any(|((base, target), newer)| {
                base.component != target.component || base.component != newer.component
            })
    {
        return None;
    }

    let mut target_edits = Vec::new();
    let mut base_edits = Vec::new();
    let (mut reverted, mut advanced) = (0, 0);
    for ((base, target), newer_body) in base_bodies.iter().zip(&target_bodies).zip(&newer_bodies) {
        if !matches!(base.component.name.as_str(), "queue" | "run" | "loop") {
            continue;
        }
        let base_text = &merge_base[base.body.clone()];
        let target_text = &older_target[target.body.clone()];
        let newer_text = &newer[newer_body.body.clone()];
        if base_text == target_text || base_text == newer_text {
            continue;
        }
        let base_lines = queue_lines(base_text);
        let target_lines = queue_lines(target_text);
        let newer_lines = queue_lines(newer_text);
        let target_added = added(&base_lines, &target_lines);
        let newer_added = added(&base_lines, &newer_lines);
        let target_removed = added(&target_lines, &base_lines);
        let newer_removed = added(&newer_lines, &base_lines);
        // Base rows the older target replaced, still available to restore.
        let mut restorable: Vec<usize> = (0..base_lines.len())
            .filter(|&index| target_removed[index])
            .collect();
        // Added cut rows, addressed by indent plus the work-text identity the
        // document model already uses. A target row is compared to that
        // bucket, not to every line of the component.
        let newer_has_row: HashSet<&str> =
            newer_lines.iter().map(|line| line.row.as_str()).collect();
        let base_row_index = SortedLineIndex::new(
            base_lines
                .iter()
                .map(|line| line.row.as_str())
                .filter(|row| !row.is_empty()),
        );
        let mut added_by_prefix: HashMap<(usize, String), Vec<usize>> = HashMap::new();
        let mut added_by_indent: HashMap<usize, Vec<usize>> = HashMap::new();
        for (index, newer_line) in newer_lines.iter().enumerate() {
            if !newer_added[index] || newer_line.row.is_empty() {
                continue;
            }
            added_by_indent
                .entry(newer_line.indent)
                .or_default()
                .push(index);
            if newer_line.row.chars().count() >= STALE_ROW_PREFIX_MIN_CHARS {
                let prefix = prefix_chars(&newer_line.row, STALE_ROW_PREFIX_MIN_CHARS).to_string();
                added_by_prefix
                    .entry((newer_line.indent, prefix))
                    .or_default()
                    .push(index);
            }
        }
        for indices in added_by_indent.values_mut() {
            indices.sort_by(|&left, &right| newer_lines[left].row.cmp(&newer_lines[right].row));
        }

        let mut new_target = String::with_capacity(target_text.len());
        let mut changed = false;
        for (line, is_added) in target_lines.iter().zip(&target_added) {
            let newer_cut_matches = |newer_index: usize| {
                let newer_line = &newer_lines[newer_index];
                // A byte-identical line at the same place is one insertion the
                // merge aligns; only a differing cut of the row is a second copy.
                newer_line.text.trim_end() != line.text.trim_end()
                    && same_place(line, newer_line)
                    && (same_typed_row(&line.row, &newer_line.row)
                        || ((typed_on_short_row(&line.row, &newer_line.row)
                            // `#q-7f92b345a50c`: a cut whose typo the operator
                            // backspaced before typing on.
                            || revised_typing_cut(
                                &line.row,
                                &newer_line.row,
                                base_row_index.longest_shared_prefix(&line.row),
                            ))
                            && !newer_has_row.contains(line.row.as_str())))
            };
            let identity_match = if line.row.chars().count() >= STALE_ROW_PREFIX_MIN_CHARS {
                let prefix = prefix_chars(&line.row, STALE_ROW_PREFIX_MIN_CHARS);
                added_by_prefix
                    .get(&(line.indent, prefix.to_string()))
                    .is_some_and(|bucket| bucket.iter().copied().any(newer_cut_matches))
            } else {
                added_by_indent.get(&line.indent).is_some_and(|indices| {
                    let start = indices.partition_point(|&index| {
                        newer_lines[index].row.as_str() < line.row.as_str()
                    });
                    let end = start
                        + indices[start..].partition_point(|&index| {
                            newer_lines[index].row.starts_with(&line.row)
                        });
                    indices[start..end].iter().copied().any(newer_cut_matches)
                })
            };
            let stale = *is_added
                && !line.row.is_empty()
                && (identity_match
                    || restorable.iter().any(|&index| {
                        newer_removed[index]
                            && base_lines[index].row == line.row
                            && same_place(line, &base_lines[index])
                    }));
            if !stale {
                new_target.push_str(line.text);
                continue;
            }
            changed = true;
            reverted += 1;
            // The base row this line replaced: its work text is the line's,
            // or a prefix of it. Restoring it leaves that row's fate to the
            // newer side.
            if let Some(position) = restorable.iter().position(|&index| {
                let base_line = &base_lines[index];
                !base_line.row.is_empty()
                    && same_place(line, base_line)
                    && (base_line.row == line.row || line.row.starts_with(base_line.row.as_str()))
            }) {
                let index = restorable.remove(position);
                new_target.push_str(base_lines[index].text);
            }
        }
        if changed {
            target_edits.push((target.body.clone(), new_target.clone()));
        }

        // The newer side's projection-only change of a row the older target
        // really changed is base text, not an edit to merge beside it.
        let effective_target = queue_lines(&new_target);
        let still_removed = added(&effective_target, &base_lines);
        let mut effective_by_row: HashMap<&str, Vec<usize>> = HashMap::new();
        for (index, line) in effective_target.iter().enumerate() {
            effective_by_row
                .entry(line.row.as_str())
                .or_default()
                .push(index);
        }
        let mut newer_added_by_row: HashMap<&str, Vec<usize>> = HashMap::new();
        for (index, line) in newer_lines.iter().enumerate() {
            if newer_added[index] {
                newer_added_by_row
                    .entry(line.row.as_str())
                    .or_default()
                    .push(index);
            }
        }
        let mut new_base = String::with_capacity(base_text.len());
        let mut base_changed = false;
        let mut used_newer = vec![false; newer_lines.len()];
        for (index, base_line) in base_lines.iter().enumerate() {
            let target_holds_row =
                effective_by_row
                    .get(base_line.row.as_str())
                    .is_some_and(|indices| {
                        indices
                            .iter()
                            .any(|&line_index| same_place(&effective_target[line_index], base_line))
                    });
            let candidate = (still_removed[index]
                && newer_removed[index]
                && !base_line.row.is_empty()
                && !target_holds_row)
                .then(|| {
                    newer_added_by_row
                        .get(base_line.row.as_str())
                        .and_then(|indices| {
                            indices.iter().copied().find(|&newer_index| {
                                !used_newer[newer_index]
                                    && same_place(&newer_lines[newer_index], base_line)
                            })
                        })
                })
                .flatten();
            match candidate {
                Some(newer_index) => {
                    used_newer[newer_index] = true;
                    new_base.push_str(newer_lines[newer_index].text);
                    base_changed = true;
                    advanced += 1;
                }
                None => new_base.push_str(base_line.text),
            }
        }
        if base_changed {
            base_edits.push((base.body.clone(), new_base));
        }
    }
    if target_edits.is_empty() && base_edits.is_empty() {
        return None;
    }
    fn splice(text: &str, mut edits: Vec<(std::ops::Range<usize>, String)>) -> String {
        edits.sort_by_key(|(range, _)| std::cmp::Reverse(range.start));
        let mut out = text.to_string();
        for (range, replacement) in edits {
            out.replace_range(range, &replacement);
        }
        out
    }
    Some(StaleQueueRowNeutralization {
        target: splice(older_target, target_edits),
        base: splice(merge_base, base_edits),
        reverted,
        advanced,
    })
}

/// `#rebaseresponseafterboundary`: place the newest target's singleton
/// `agent:boundary` at exchange end when a rebase left a protocol marker
/// mid-exchange or repeated one. The drift shortcut appends a missing reply
/// after an exchange body that already ends in the marker, and a CRDT fallback
/// can weave that reply after the stale cell that carries it. Fenced examples
/// are prose. A document that already ends on one standalone marker is returned
/// unchanged, and a merge that dropped every marker is left without a newly
/// minted id.
fn canonicalize_rebase_exchange_boundary(rebased: &str, agent_target: &str) -> String {
    if !exchange_boundary_needs_terminal_repair(rebased) {
        return rebased.to_string();
    }
    let canonical =
        agent_doc_template::canonicalize_boundary_after_document_merge(rebased, agent_target);
    if !exchange_boundary_needs_terminal_repair(&canonical) {
        return canonical;
    }
    let Some(id) = last_standalone_exchange_boundary_id(rebased) else {
        return rebased.to_string();
    };
    let moved =
        agent_doc_template::reposition_boundary_to_end_preserve_head_with_id(rebased, Some(&id));
    if exchange_boundary_needs_terminal_repair(&moved) {
        rebased.to_string()
    } else {
        moved
    }
}

fn exchange_boundary_needs_terminal_repair(doc: &str) -> bool {
    let Some((close_start, spans)) = standalone_exchange_boundaries(doc) else {
        return false;
    };
    match spans.as_slice() {
        [] => false,
        [(_, line_end, _)] => !doc[*line_end..close_start].trim().is_empty(),
        _ => true,
    }
}

fn last_standalone_exchange_boundary_id(doc: &str) -> Option<String> {
    standalone_exchange_boundaries(doc)?
        .1
        .into_iter()
        .next_back()
        .map(|(_, _, id)| id)
}

/// One standalone protocol boundary: `(line_start, line_end, id)`.
/// `line_end` is the byte just after that marker line.
type StandaloneBoundarySpan = (usize, usize, String);
/// Exchange close offset, then the standalone boundaries outside fenced code.
type StandaloneExchangeBoundaries = (usize, Vec<StandaloneBoundarySpan>);

/// Standalone protocol boundaries in the exchange, outside fenced code.
/// `line_end` is the byte just after that marker line.
fn standalone_exchange_boundaries(doc: &str) -> Option<StandaloneExchangeBoundaries> {
    let components = element::parse(doc).ok()?;
    let exchange = components
        .iter()
        .find(|component| component.name == "exchange")?;
    let code_ranges = element::find_code_ranges(doc);
    let mut spans = Vec::new();
    let mut offset = 0usize;
    for line in doc[exchange.open_end..exchange.close_start].split_inclusive('\n') {
        let line_start = exchange.open_end + offset;
        offset += line.len();
        let line_end = exchange.open_end + offset;
        let trimmed = line.trim_end_matches(['\n', '\r']).trim();
        let Some(id) = standalone_boundary_id(trimmed) else {
            continue;
        };
        let in_code = code_ranges
            .iter()
            .any(|&(start, end)| line_start >= start && line_start < end);
        if in_code {
            continue;
        }
        spans.push((line_start, line_end, id));
    }
    Some((exchange.close_start, spans))
}

fn standalone_boundary_id(trimmed: &str) -> Option<String> {
    let id = trimmed
        .strip_prefix("<!-- agent:boundary:")?
        .strip_suffix(" -->")?;
    if id.is_empty() || trimmed != format!("<!-- agent:boundary:{id} -->") {
        return None;
    }
    Some(id.to_string())
}

/// One corrupted close in a retained base (`<!-- /agent:22un -->` against
/// `agent:run`) aborts [`reconcile_superseded_response_targets`] before the
/// CRDT merge runs. When the agent target and the editor cut both already
/// parse and both already use the opener's own close, rewrite that single
/// base line so the three-text CRDT has a parseable ancestor. Any other
/// parse failure is left untouched.
fn heal_base_close_both_sides_already_corrected(
    merge_base: &str,
    agent_target: &str,
    editor_cut: &str,
) -> Option<String> {
    let err = element::parse(merge_base).err()?;
    let element::ComponentParseError::Mismatched {
        open_name,
        close_name,
        close_line,
        ..
    } = err.downcast_ref::<element::ComponentParseError>()?
    else {
        return None;
    };
    let close_line = *close_line;
    if element::parse(agent_target).is_err() || element::parse(editor_cut).is_err() {
        return None;
    }
    let bad = format!("<!-- /agent:{close_name} -->");
    let good = format!("<!-- /agent:{open_name} -->");
    if agent_target.contains(&bad)
        || editor_cut.contains(&bad)
        || !agent_target.contains(&good)
        || !editor_cut.contains(&good)
    {
        return None;
    }
    let mut healed = String::with_capacity(merge_base.len() + good.len());
    let mut replaced = false;
    for (index, line) in merge_base.split_inclusive('\n').enumerate() {
        if index + 1 != close_line {
            healed.push_str(line);
            continue;
        }
        let newline = line.ends_with('\n');
        let body = line.trim_end_matches(['\n', '\r']);
        let leading = body.len() - body.trim_start().len();
        if body.trim() != bad {
            return None;
        }
        healed.push_str(&body[..leading]);
        healed.push_str(&good);
        if newline {
            healed.push('\n');
        }
        replaced = true;
    }
    if !replaced || element::parse(&healed).is_err() {
        return None;
    }
    Some(healed)
}

fn rebase_agent_candidate_over_editor_cut_reconciled(
    merge_base: &str,
    agent_target: &str,
    editor_cut: &str,
) -> Result<ReconciledRebase> {
    let restored = agent_doc_queue::response_tree_slot::restore_retained_response_owners(
        agent_target,
        editor_cut,
        merge_base,
    );
    let agent_target = restored.as_deref().unwrap_or(agent_target);
    let healed_base =
        heal_base_close_both_sides_already_corrected(merge_base, agent_target, editor_cut);
    let merge_base = healed_base.as_deref().unwrap_or(merge_base);
    // `typingdupe` (2): a component whose only change is an older snapshot of
    // the operator's still-advancing text is not the agent's op; the operator's
    // cut owns it.
    let neutralized =
        neutralize_stale_operator_typing_snapshots(merge_base, agent_target, editor_cut);
    let agent_target = neutralized
        .as_ref()
        .map_or(agent_target, |(target, _)| target.as_str());
    // `#queueretargetchild`: an agent candidate may carry a stale queue row
    // whose exact attempt / prompt id still names a baseline row, but whose
    // work text was replaced. That is a retarget, not a new row. Feeding it to
    // the CRDT as delete+add can delete the editor's authoritative parent and
    // leave an operator-authored child attached to the next surviving row.
    // Cancel only the retarget by restoring the baseline row in the agent
    // candidate. Genuine additions and lifecycle-only projections remain.
    let queue_retarget_neutralized = neutralize_agent_queue_retargets(merge_base, agent_target);
    let agent_target = queue_retarget_neutralized
        .as_deref()
        .unwrap_or(agent_target);
    // `#dupwrite`: a queue line the agent target carries that is an older copy
    // of a row the editor cut holds (the operator typed on), or a marker the
    // cut's change of that row supersedes, is not the agent's op; and a marker
    // the cut alone re-projected on a row the agent really changed is base.
    let stale_rows = neutralize_stale_queue_row_copies(merge_base, agent_target, editor_cut);
    let (merge_base, agent_target) = stale_rows
        .as_ref()
        .map_or((merge_base, agent_target), |stale| {
            (stale.base.as_str(), stale.target.as_str())
        });
    // `#composefault`: the agent target and the editor cut each changed one
    // queue row (an id admission with follow-ups, a strike with its response
    // tree, an operator reply typed under the row): one row, and each
    // inserted block under its own parent.
    let concurrent = crate::concurrent_row_ops::reconcile_concurrent_queue_row_ops(
        merge_base,
        agent_target,
        editor_cut,
    );
    let (merge_base, agent_target) = concurrent
        .as_ref()
        .map_or((merge_base, agent_target), |ops| {
            (ops.base.as_str(), ops.older.as_str())
        });
    let editor_reconciled = agent_doc_merge::response_cell::reconcile_superseded_response_targets(
        editor_cut,
        merge_base,
        agent_target,
    )?
    .unwrap_or_else(|| editor_cut.to_string());
    let target_introduces_response = !buffer_presents_reference_response(agent_target, merge_base);
    if target_introduces_response {
        // `#statuspatchdrop`: both shortcuts below place only the RESPONSE
        // onto the editor cut. Every other component the agent changed over
        // `merge_base` (a `patch:status`, a todo or backlog patch) must roll
        // forward onto that cut too, or the agent's op is silently discarded.
        if buffer_presents_reference_response(agent_target, &editor_reconciled) {
            let rebased = carry_agent_component_ops_onto_response_rebase(
                merge_base,
                agent_target,
                &editor_reconciled,
                editor_reconciled.clone(),
            );
            warn_dropped_agent_component_ops(
                merge_base,
                agent_target,
                &editor_reconciled,
                &rebased,
            );
            return Ok(reconciled_rebase(
                rebased,
                editor_reconciled,
                agent_target,
                merge_base,
            ));
        }
        if let Some(recovered) = live_prompt_drift_recovery_target(
            agent_target,
            &editor_reconciled,
            normalize_visible_recovery_compare,
        ) {
            let rebased = carry_agent_component_ops_onto_response_rebase(
                merge_base,
                agent_target,
                &editor_reconciled,
                recovered,
            );
            warn_dropped_agent_component_ops(
                merge_base,
                agent_target,
                &editor_reconciled,
                &rebased,
            );
            return Ok(reconciled_rebase(
                rebased,
                editor_reconciled,
                agent_target,
                merge_base,
            ));
        }
    }

    // `#retainedprojectionclobber`: the frontmatter-aware merge, never the bare
    // component merge. `merge_by_component` resolves a frontmatter block both
    // sides changed as "ours wins", and here ours is the AGENT target: on
    // 2026-10-27 a retained captured write that only dropped `queue: go`
    // replaced the operator's `agent: claude` -> `agent: grok` edit wholesale
    // (tasks/software/lazily.md). The field-wise merge keeps the operator's
    // keys and the agent's managed keys, as every other editor-merge path does.
    let base_state = agent_doc_merge::crdt::CrdtDoc::from_text(merge_base).encode_state();
    let (rebased, _) =
        agent_doc_merge::merge_contents_crdt(Some(&base_state), agent_target, &editor_reconciled)?;
    warn_dropped_agent_component_ops(merge_base, agent_target, &editor_reconciled, &rebased);
    Ok(reconciled_rebase(
        rebased,
        editor_reconciled,
        agent_target,
        merge_base,
    ))
}

fn neutralize_agent_queue_retargets(merge_base: &str, agent_target: &str) -> Option<String> {
    let baseline_components = element::parse(merge_base).ok()?;
    let target_components = element::parse(agent_target).ok()?;
    let baseline_queue = baseline_components
        .iter()
        .find(|component| component.name == "queue")?;
    let target_queue = target_components
        .iter()
        .find(|component| component.name == "queue")?;
    let baseline_content = baseline_queue.content(merge_base);
    let target_content = target_queue.content(agent_target);

    let mut baseline_rows = BTreeMap::<String, Option<(&str, String)>>::new();
    for line in baseline_content.lines() {
        let Some((identity, work)) = explicit_queue_row_identity_and_work(line) else {
            continue;
        };
        baseline_rows
            .entry(identity)
            .and_modify(|row| *row = None)
            .or_insert_with(|| Some((line, work)));
    }

    let mut changed = false;
    let mut lines = Vec::new();
    for line in target_content.lines() {
        let replacement =
            explicit_queue_row_identity_and_work(line).and_then(|(identity, work)| {
                let (baseline_line, baseline_work) = baseline_rows.get(&identity)?.as_ref()?;
                // `#composefault`: admitting the row's generated `[#q-…]`
                // (report-complete before its follow-ups) is not a retarget.
                let without_generated_id = |work: &str| {
                    agent_doc_element_queue::strip_generated_queue_prompt_id_annotation(work)
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ")
                };
                (without_generated_id(&work) != without_generated_id(baseline_work))
                    .then_some(*baseline_line)
            });
        if let Some(baseline_line) = replacement {
            lines.push(baseline_line);
            changed = true;
        } else {
            lines.push(line);
        }
    }
    if !changed {
        return None;
    }

    let mut neutralized_queue = lines.join("\n");
    if target_content.ends_with('\n') {
        neutralized_queue.push('\n');
    }
    Some(target_queue.replace_content(agent_target, &neutralized_queue))
}

fn explicit_queue_row_identity_and_work(line: &str) -> Option<(String, String)> {
    let body = queue_list_row_body(line)?;
    let identity = explicit_queue_row_identity(body)?;
    Some((identity.clone(), queue_row_work(body, Some(&identity))))
}

fn queue_row_work(body: &str, identity: Option<&str>) -> String {
    let mut work = body.trim();
    while let Some(rest) = work.strip_prefix("### ") {
        work = rest.trim_start();
    }
    work = agent_doc_element_queue::strip_attempt_projection_prefix(work);
    // `#pipeprompt`: a statement row's stage glyph is binary bookkeeping.
    work = agent_doc_element_queue::pipe::strip_stage_glyph(work);
    let annotation = identity.map(|identity| format!("[#{identity}]"));
    let without_identity = annotation.as_deref().map_or_else(
        || work.to_string(),
        |annotation| work.replacen(annotation, "", 1),
    );
    let mut work = without_identity.trim();
    for publication in ["⟦published+local⟧", "⟦published⟧", "⟦local⟧"] {
        if let Some(rest) = work.strip_suffix(publication) {
            work = rest.trim_end();
            break;
        }
    }
    work.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn queue_list_row_body(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    if let Some(rest) = trimmed.strip_prefix("- ") {
        return Some(rest);
    }
    let marker = agent_doc_element_queue::ordered_list_marker_len(trimmed)?;
    Some(&trimmed[marker + 1..])
}

fn explicit_queue_row_identity(body: &str) -> Option<String> {
    let mut remaining = body;
    while let Some(start) = remaining.find("[#") {
        let after_start = &remaining[start + 2..];
        let end = after_start.find(']')?;
        let identity = &after_start[..end];
        let attempt_id = identity
            .rsplit_once('#')
            .is_some_and(|(owner, generation)| {
                owner.contains(':')
                    && !owner.chars().any(char::is_whitespace)
                    && !generation.is_empty()
                    && generation
                        .chars()
                        .all(|character| character.is_ascii_digit())
            });
        if attempt_id {
            return Some(identity.to_string());
        }
        remaining = &after_start[end + 1..];
    }
    None
}

fn queue_tree_row_identity(body: &str) -> Option<String> {
    if let Some(identity) = explicit_queue_row_identity(body) {
        return Some(format!("explicit:{identity}"));
    }
    let work = queue_row_work(body, None);
    match agent_doc_element_queue::queue_head_identity(&work) {
        agent_doc_element_queue::QueueItemIdentity::Id(id) => Some(format!("work:{id}")),
        agent_doc_element_queue::QueueItemIdentity::FreeText(_) => None,
    }
}

fn queue_list_row(line: &str) -> Option<(usize, &str)> {
    let trimmed = line.trim_start_matches(' ');
    let indent = line.len() - trimmed.len();
    queue_list_row_body(line).map(|body| (indent, body))
}

fn restore_editor_queue_id_child_parentage(editor_cut: &str, rebased: &str) -> Option<String> {
    let editor_components = element::parse(editor_cut).ok()?;
    let rebased_components = element::parse(rebased).ok()?;
    let editor_queue = editor_components
        .iter()
        .find(|component| component.name == "queue")?;
    let rebased_queue = rebased_components
        .iter()
        .find(|component| component.name == "queue")?;
    let editor_lines: Vec<_> = editor_queue.content(editor_cut).lines().collect();
    let mut desired = Vec::new();
    for (child_index, line) in editor_lines.iter().enumerate() {
        let Some((child_indent, child_body)) = queue_list_row(line) else {
            continue;
        };
        if child_indent == 0 {
            continue;
        }
        let Some(child_identity) = queue_tree_row_identity(child_body) else {
            continue;
        };
        let parent_identity = editor_lines[..child_index]
            .iter()
            .rev()
            .filter_map(|line| queue_list_row(line))
            .find(|(indent, _)| *indent < child_indent)
            .and_then(|(_, body)| queue_tree_row_identity(body));
        if let Some(parent_identity) = parent_identity {
            desired.push((child_identity, parent_identity));
        }
    }
    if desired.is_empty() {
        return None;
    }

    let rebased_content = rebased_queue.content(rebased);
    let mut lines: Vec<String> = rebased_content.lines().map(str::to_string).collect();
    let mut changed = false;
    for (child_identity, desired_parent_identity) in desired {
        let Some(child_index) = unique_queue_row_index(&lines, &child_identity) else {
            continue;
        };
        let Some((child_indent, _)) = queue_list_row(&lines[child_index]) else {
            continue;
        };
        let current_parent = lines[..child_index]
            .iter()
            .rev()
            .filter_map(|line| queue_list_row(line))
            .find(|(indent, _)| *indent < child_indent)
            .and_then(|(_, body)| queue_tree_row_identity(body));
        if current_parent.as_deref() == Some(desired_parent_identity.as_str()) {
            continue;
        }

        let subtree_end = lines[child_index + 1..]
            .iter()
            .position(|line| queue_list_row(line).is_some_and(|(indent, _)| indent <= child_indent))
            .map_or(lines.len(), |offset| child_index + 1 + offset);
        let subtree: Vec<_> = lines.drain(child_index..subtree_end).collect();
        let Some(parent_index) = unique_queue_row_index(&lines, &desired_parent_identity) else {
            lines.splice(child_index..child_index, subtree);
            continue;
        };
        let Some((parent_indent, _)) = queue_list_row(&lines[parent_index]) else {
            lines.splice(child_index..child_index, subtree);
            continue;
        };
        let insert_at = lines[parent_index + 1..]
            .iter()
            .position(|line| {
                queue_list_row(line).is_some_and(|(indent, _)| indent <= parent_indent)
            })
            .map_or(lines.len(), |offset| parent_index + 1 + offset);
        lines.splice(insert_at..insert_at, subtree);
        changed = true;
    }
    if !changed {
        return None;
    }

    let mut repaired_queue = lines.join("\n");
    if rebased_content.ends_with('\n') {
        repaired_queue.push('\n');
    }
    Some(rebased_queue.replace_content(rebased, &repaired_queue))
}

fn unique_queue_row_index(lines: &[String], identity: &str) -> Option<usize> {
    let mut matches = lines.iter().enumerate().filter_map(|(index, line)| {
        let (_, body) = queue_list_row(line)?;
        (queue_tree_row_identity(body).as_deref() == Some(identity)).then_some(index)
    });
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}

fn reconciled_rebase(
    rebased: String,
    editor_reconciled: String,
    agent_target: &str,
    merge_base: &str,
) -> ReconciledRebase {
    let rebased =
        restore_editor_queue_id_child_parentage(&editor_reconciled, &rebased).unwrap_or(rebased);
    ReconciledRebase {
        rebased: canonicalize_rebase_exchange_boundary(&rebased, agent_target),
        editor_reconciled,
        merge_base: merge_base.to_string(),
    }
}

/// `#statuspatchdrop`: roll every non-response component op the agent made over
/// `merge_base` forward onto `rebased`, a response-only rebase of the agent
/// target onto `editor_cut`.
///
/// The response shortcuts in [`rebase_agent_candidate_over_editor_cut`] take
/// the editor cut as the whole document and add just the missing `### Re:`
/// block. On 2026-10-28 (tasks/agent-doc/agent-doc-bugs.md, 13:01Z) the agent's
/// `patch:status` won the first-stage cell merge, then this rebase rebuilt the
/// target from the editor cut plus the response and the status patch vanished
/// with no warning; the Stop hook's status checkpoint was then answered from
/// memory as "already current".
///
/// Per top-level component (matched by name and occurrence across all three
/// texts) the agent changed, and that `rebased` still holds verbatim from the
/// editor cut:
/// - the operator left it at `merge_base` → the agent's body lands; no operator
///   byte can be lost, since the operator never touched it;
/// - the operator changed it too → the component takes the per-cell merge's
///   result, so the established authorship policy decides (operator-owned
///   components keep the operator's edit, disjoint edits converge, and an
///   agent-owned `status`/`log` keeps the agent's op with a logged conflict).
///
/// The response component is the shortcut's own and is never touched. A
/// component the agent created over `merge_base` (a first `agent:recap`, a
/// `patch:todo` that had to create `agent:todo`) is inserted at its canonical
/// slot when the editor cut does not already hold it. Any other layout change
/// is left uncarried, and [`warn_dropped_agent_component_ops`] reports a
/// created component that still did not land (`#recapcreaterebasecarry`).
/// A row the agent added or rewrote inside a component that otherwise survived
/// is reported the same way (`#rebasedroppedrowswarning`): the whole-component
/// check stays silent when any other byte of the body landed.
pub fn carry_agent_component_ops_onto_response_rebase(
    merge_base: &str,
    agent_target: &str,
    editor_cut: &str,
    rebased: String,
) -> String {
    use agent_doc_element::component_scope::{ComponentWriteScope, top_level_component_bodies};
    let (Some(base), Some(agent), Some(editor), Some(current)) = (
        top_level_component_bodies(merge_base),
        top_level_component_bodies(agent_target),
        top_level_component_bodies(editor_cut),
        top_level_component_bodies(&rebased),
    ) else {
        return rebased;
    };
    // The base's components, in order, as a subsequence of each side. An
    // inserted component (the agent created one the base lacks) does not by
    // itself refuse the shared components' body carry.
    let align = |bodies: &[agent_doc_element::component_scope::TopLevelComponentBody]| -> Option<Vec<usize>> {
        let mut cursor = 0usize;
        let mut indexes = Vec::with_capacity(base.len());
        for item in &base {
            let found = bodies[cursor..]
                .iter()
                .position(|candidate| candidate.component == item.component)?;
            indexes.push(cursor + found);
            cursor += found + 1;
        }
        Some(indexes)
    };
    let mut rebased = rebased;
    if let (Some(agent_at), Some(editor_at), Some(current_at)) =
        (align(&agent), align(&editor), align(&current))
    {
        let mut take_agent = Vec::new();
        let mut take_merged = Vec::new();
        for (index, base_body) in base.iter().enumerate() {
            if base_body.component.name == AGENT_RESPONSE_COMPONENT {
                continue;
            }
            let agent_body = &agent[agent_at[index]];
            let editor_body = &editor[editor_at[index]];
            let current_body = &current[current_at[index]];
            let base_text = &merge_base[base_body.body.clone()];
            let agent_text = &agent_target[agent_body.body.clone()];
            let editor_text = &editor_cut[editor_body.body.clone()];
            let current_text = &rebased[current_body.body.clone()];
            if agent_text == base_text || agent_text == editor_text || current_text != editor_text {
                continue;
            }
            if editor_text == base_text {
                take_agent.push(base_body.component.clone());
            } else {
                take_merged.push(base_body.component.clone());
            }
        }
        if !take_agent.is_empty()
            && let Some(carried) = splice_component_bodies_by_identity(
                &rebased,
                agent_target,
                &ComponentWriteScope::new(take_agent),
            )
        {
            rebased = carried;
        }
        if !take_merged.is_empty() {
            // A created component makes the whole-document cell merge fall
            // back on structural divergence. Strip just those sections so the
            // shared components still go through the authorship policy, then
            // insert the created component afterwards.
            let agent_for_merge = excise_sections(
                agent_target,
                &created_sections_absent_from(&agent, &base, &editor),
            );
            let plan = agent_doc_merge::merge(agent_doc_merge::MergeRequest::cell(
                merge_base,
                &agent_for_merge,
                editor_cut,
            ));
            if !plan.fell_back
                && let Some(carried) = splice_component_bodies_by_identity(
                    &rebased,
                    &plan.merged_doc,
                    &ComponentWriteScope::new(take_merged),
                )
            {
                rebased = carried;
            }
        }
    }
    insert_agent_created_components(&agent, agent_target, &base, &editor, rebased)
}

/// One agent component op a rebase onto the editor cut did not carry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DroppedAgentComponentOp {
    /// Component marker name (`status`, `todo`, ...).
    pub component: String,
    /// Zero-based occurrence among components sharing the name.
    pub occurrence: usize,
    /// True when the operator changed the component too, so the editor's
    /// version was kept on purpose; false when nothing justified the drop.
    pub operator_changed: bool,
}

/// `#statuspatchdrop`: the non-response component ops the agent made over
/// `merge_base` that `rebased` does not carry: the component holds the editor
/// cut's body verbatim, not the agent's.
///
/// Pure. A component the agent created (present in `agent_target`, absent from
/// `merge_base`) is reported even when the texts no longer share one component
/// layout, so a first recap or `patch:todo` cannot vanish silently
/// (`#recapcreaterebasecarry`). Empty when nothing was dropped, or when a
/// layout change other than that creation is not attributable per component.
pub fn dropped_agent_component_ops(
    merge_base: &str,
    agent_target: &str,
    editor_cut: &str,
    rebased: &str,
) -> Vec<DroppedAgentComponentOp> {
    use agent_doc_element::component_scope::top_level_component_bodies;
    let (Some(base), Some(agent), Some(editor), Some(current)) = (
        top_level_component_bodies(merge_base),
        top_level_component_bodies(agent_target),
        top_level_component_bodies(editor_cut),
        top_level_component_bodies(rebased),
    ) else {
        return Vec::new();
    };
    let mut dropped = Vec::new();
    for base_body in &base {
        if base_body.component.name == AGENT_RESPONSE_COMPONENT {
            continue;
        }
        let Some(agent_body) = agent
            .iter()
            .find(|body| body.component == base_body.component)
        else {
            continue;
        };
        let Some(editor_body) = editor
            .iter()
            .find(|body| body.component == base_body.component)
        else {
            continue;
        };
        let Some(current_body) = current
            .iter()
            .find(|body| body.component == base_body.component)
        else {
            continue;
        };
        let base_text = &merge_base[base_body.body.clone()];
        let agent_text = &agent_target[agent_body.body.clone()];
        let editor_text = &editor_cut[editor_body.body.clone()];
        let current_text = &rebased[current_body.body.clone()];
        if agent_text != base_text && agent_text != editor_text && current_text == editor_text {
            dropped.push(DroppedAgentComponentOp {
                component: base_body.component.name.clone(),
                occurrence: base_body.component.occurrence,
                operator_changed: editor_text != base_text,
            });
        }
    }
    for agent_body in &agent {
        if agent_body.component.name == AGENT_RESPONSE_COMPONENT
            || base
                .iter()
                .any(|body| body.component == agent_body.component)
        {
            continue;
        }
        let agent_text = &agent_target[agent_body.body.clone()];
        let current_body = current
            .iter()
            .find(|body| body.component == agent_body.component);
        let landed = current_body.is_some_and(|body| &rebased[body.body.clone()] == agent_text);
        if landed {
            continue;
        }
        let editor_body = editor
            .iter()
            .find(|body| body.component == agent_body.component);
        // The editor's version was kept only when the rebased body is that
        // version. A component nobody else has, left out entirely, is unjustified.
        let operator_changed = editor_body.is_some_and(|body| {
            let editor_text = &editor_cut[body.body.clone()];
            current_body.is_some_and(|current| &rebased[current.body.clone()] == editor_text)
                && editor_text != agent_text
        });
        dropped.push(DroppedAgentComponentOp {
            component: agent_body.component.name.clone(),
            occurrence: agent_body.component.occurrence,
            operator_changed,
        });
    }
    dropped
}

/// One agent list row a rebase onto the editor cut did not carry, inside a
/// component that may otherwise have survived.
///
/// `#rebasedroppedrowswarning`: [`DroppedAgentComponentOp`] compares whole
/// component bodies. On 2026-11-05 a queue rebase kept `**Summary:**` and
/// lost `**Response**`, `**Timestamp:**`, `**State:**`, `**Guidance:**`, and
/// `**Closed by:**` (`#responsewrapperlossrootcause`). The body was no longer
/// the editor cut's, so the component warning stayed empty and the wrapper
/// loss was silent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DroppedAgentRow {
    /// Component marker name (`queue`, `todo`, ...).
    pub component: String,
    /// Zero-based occurrence among components sharing the name.
    pub occurrence: usize,
    /// Merge identity of the row ([`agent_doc_merge::crdt::KeyedComponentRow::key`]).
    pub key: String,
    /// First line of the row, trimmed, so the warning names it.
    pub row: String,
    /// True when the operator changed this same row and the rebase kept their
    /// text; false when nothing justified losing the agent's row.
    pub operator_changed: bool,
}

/// Agent list rows (added or rewritten over `merge_base`) that `rebased` does
/// not carry, inside keyed components (`queue`, `backlog`, `review`, `done`,
/// `todo`).
///
/// A row the agent left byte-identical to the base is the operator's to delete
/// and is not reported. A row is carried when its exact source text is still
/// in the rebased component, even if dropping a parent row changed the merge
/// key of what remains (the 2026-11-05 rebase kept `**Summary:**` and lost the
/// wrapper rows around it). A row whose rebased text is neither the agent's
/// nor the editor's was leaf-merged, not dropped. Empty when every agent row
/// landed, or when the component is not a keyed list (a status patch is still
/// only the whole-component warning).
pub fn dropped_agent_rows(
    merge_base: &str,
    agent_target: &str,
    editor_cut: &str,
    rebased: &str,
) -> Vec<DroppedAgentRow> {
    use agent_doc_element::component_scope::top_level_component_bodies;
    let (Some(base), Some(agent), Some(editor), Some(current)) = (
        top_level_component_bodies(merge_base),
        top_level_component_bodies(agent_target),
        top_level_component_bodies(editor_cut),
        top_level_component_bodies(rebased),
    ) else {
        return Vec::new();
    };
    let mut dropped = Vec::new();
    for agent_body in &agent {
        let Some(base_body) = base
            .iter()
            .find(|body| body.component == agent_body.component)
        else {
            // A component the agent created has no base rows. Its whole body is
            // still [`dropped_agent_component_ops`]'s report when it did not
            // land; rows here cover a body that only partly landed.
            let rebased_rows = current
                .iter()
                .find(|body| body.component == agent_body.component)
                .map(|body| component_rows(rebased, body))
                .unwrap_or_default();
            let editor_rows = editor
                .iter()
                .find(|body| body.component == agent_body.component)
                .map(|body| component_rows(editor_cut, body))
                .unwrap_or_default();
            let agent_rows = component_rows(agent_target, agent_body);
            report_dropped_rows(
                &agent_body.component.name,
                agent_body.component.occurrence,
                &[],
                &agent_rows,
                &editor_rows,
                &rebased_rows,
                &mut dropped,
            );
            continue;
        };
        let Some(editor_body) = editor
            .iter()
            .find(|body| body.component == base_body.component)
        else {
            continue;
        };
        let Some(current_body) = current
            .iter()
            .find(|body| body.component == base_body.component)
        else {
            continue;
        };
        let base_rows = component_rows(merge_base, base_body);
        let agent_rows = component_rows(agent_target, agent_body);
        let editor_rows = component_rows(editor_cut, editor_body);
        let rebased_rows = component_rows(rebased, current_body);
        report_dropped_rows(
            &base_body.component.name,
            base_body.component.occurrence,
            &base_rows,
            &agent_rows,
            &editor_rows,
            &rebased_rows,
            &mut dropped,
        );
    }
    dropped
}

fn component_rows(
    doc: &str,
    body: &agent_doc_element::component_scope::TopLevelComponentBody,
) -> Vec<agent_doc_merge::crdt::KeyedComponentRow> {
    agent_doc_merge::crdt::keyed_component_rows(&body.component.name, &doc[body.body.clone()])
        .unwrap_or_default()
}

fn report_dropped_rows(
    component: &str,
    occurrence: usize,
    base: &[agent_doc_merge::crdt::KeyedComponentRow],
    agent: &[agent_doc_merge::crdt::KeyedComponentRow],
    editor: &[agent_doc_merge::crdt::KeyedComponentRow],
    rebased: &[agent_doc_merge::crdt::KeyedComponentRow],
    dropped: &mut Vec<DroppedAgentRow>,
) {
    let mut base_remaining = text_counts(base);
    let mut rebased_remaining = text_counts(rebased);
    for row in agent {
        if let Some(count) = base_remaining.get_mut(row.text.as_str())
            && *count > 0
        {
            *count -= 1;
            continue;
        }
        if let Some(count) = rebased_remaining.get_mut(row.text.as_str())
            && *count > 0
        {
            *count -= 1;
            continue;
        }
        // A leaf merge rewrites the row into text that is neither side's.
        // That row landed in some form. An editor-identical result, or a
        // missing row, dropped the agent's copy.
        if rebased_has_third_text(row, editor, rebased) {
            continue;
        }
        dropped.push(DroppedAgentRow {
            component: component.to_string(),
            occurrence,
            key: row.key.clone(),
            row: row_warning_label(&row.text),
            operator_changed: operator_kept_their_row(&row.key, base, editor, rebased),
        });
    }
}

/// `rebased` holds this row's key as some text that is neither the agent's
/// copy nor the editor's. That is a leaf merge, not a dropped row.
fn rebased_has_third_text(
    row: &agent_doc_merge::crdt::KeyedComponentRow,
    editor: &[agent_doc_merge::crdt::KeyedComponentRow],
    rebased: &[agent_doc_merge::crdt::KeyedComponentRow],
) -> bool {
    rebased.iter().any(|candidate| {
        candidate.key == row.key
            && candidate.text != row.text
            && !editor
                .iter()
                .any(|editor_row| editor_row.key == row.key && editor_row.text == candidate.text)
    })
}

fn operator_kept_their_row(
    key: &str,
    base: &[agent_doc_merge::crdt::KeyedComponentRow],
    editor: &[agent_doc_merge::crdt::KeyedComponentRow],
    rebased: &[agent_doc_merge::crdt::KeyedComponentRow],
) -> bool {
    let base_texts = key_text_counts(base, key);
    let editor_texts = key_text_counts(editor, key);
    editor_texts != base_texts && key_text_counts(rebased, key) == editor_texts
}

fn text_counts(
    rows: &[agent_doc_merge::crdt::KeyedComponentRow],
) -> std::collections::HashMap<&str, usize> {
    let mut counts = std::collections::HashMap::new();
    for row in rows {
        *counts.entry(row.text.as_str()).or_insert(0) += 1;
    }
    counts
}

fn key_text_counts<'a>(
    rows: &'a [agent_doc_merge::crdt::KeyedComponentRow],
    key: &str,
) -> std::collections::HashMap<&'a str, usize> {
    let mut counts = std::collections::HashMap::new();
    for row in rows {
        if row.key == key {
            *counts.entry(row.text.as_str()).or_insert(0) += 1;
        }
    }
    counts
}

fn row_warning_label(text: &str) -> String {
    let line = text.lines().next().unwrap_or("").trim();
    const MAX_CHARS: usize = 200;
    if line.chars().count() <= MAX_CHARS {
        return line.to_string();
    }
    let end = line
        .char_indices()
        .nth(MAX_CHARS)
        .map_or(line.len(), |(index, _)| index);
    format!("{}…", &line[..end])
}

/// `#statuspatchdrop` (b): say so on stderr when a rebase discards an agent
/// component op, so `respond`/`finalize` output never reports success for a
/// patch that did not land. The operator-changed case is the authorship policy
/// keeping the operator's concurrent edit; the other case is a defect.
///
/// `#rebasedroppedrowswarning`: a component the rebase only partly carried
/// does not trip the whole-component warning. Each agent row it dropped is
/// reported on its own. A component already reported as wholly dropped is not
/// repeated row by row.
fn warn_dropped_agent_component_ops(
    merge_base: &str,
    agent_target: &str,
    editor_cut: &str,
    rebased: &str,
) {
    let dropped_components =
        dropped_agent_component_ops(merge_base, agent_target, editor_cut, rebased);
    for dropped in &dropped_components {
        let reason = if dropped.operator_changed {
            "the operator edited the same component concurrently and their edit was kept"
        } else {
            "the rebase onto the editor cut discarded it"
        };
        eprintln!(
            "[write] warning: agent_component_patch_dropped component={} occurrence={} operator_changed={}: the agent's patch:{} did not land ({reason}); re-read the document and re-apply it (for agent:status use `agent-doc status set`)",
            dropped.component, dropped.occurrence, dropped.operator_changed, dropped.component,
        );
    }
    for dropped in dropped_agent_rows(merge_base, agent_target, editor_cut, rebased) {
        if dropped_components.iter().any(|component| {
            component.component == dropped.component && component.occurrence == dropped.occurrence
        }) {
            continue;
        }
        let reason = if dropped.operator_changed {
            "the operator edited the same row concurrently and their edit was kept"
        } else {
            "the rebase onto the editor cut discarded it"
        };
        eprintln!(
            "[write] warning: agent_row_dropped component={} occurrence={} operator_changed={} key={}: the agent's row did not land ({reason}); re-read the document and re-apply it. row: {}",
            dropped.component,
            dropped.occurrence,
            dropped.operator_changed,
            dropped.key,
            dropped.row,
        );
    }
}

/// A strike's published live target and its snapshot target disagree on the
/// queue lines that strike itself added or removed (`#stricksnapshotdivergence`).
///
/// Whole-document inequality is the common case: the snapshot is a recovery
/// baseline and is often stale by operator rows the strike did not touch.
/// Those rows are not part of either strike effect, so they stay quiet. So
/// does a snapshot whose queue body already matches the published live queue
/// (an Active-index repair, or a snapshot catching up to a strike the live
/// document already holds).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StrikeSnapshotTargetDivergence {
    pub live_before_len: usize,
    pub live_published_len: usize,
    pub snapshot_before_len: usize,
    pub snapshot_target_len: usize,
    pub live_before_hash: String,
    pub live_published_hash: String,
    pub snapshot_before_hash: String,
    pub snapshot_target_hash: String,
    pub live_effect_line_delta: i64,
    pub snapshot_effect_line_delta: i64,
    pub live_effect_delta_hash: String,
    pub snapshot_effect_delta_hash: String,
}

/// `live_published` is the text the strike write accepted, after any rebase
/// onto a newer editor cut. `live_requested` is the projection before that
/// rebase. The effect is the queue-line delta of that projection plus the
/// snapshot projection; a line the rebase merely carried in from the editor
/// cut is outside the effect. Quiet when the two targets hold the same
/// multiset of those lines, even if one side already held them.
pub fn strike_snapshot_queue_divergence(
    live_before: &str,
    live_requested: &str,
    live_published: &str,
    snapshot_before: &str,
    snapshot_target: &str,
) -> Option<StrikeSnapshotTargetDivergence> {
    let live_published_lines = queue_line_counts(live_published);
    let snapshot_target_lines = queue_line_counts(snapshot_target);
    if live_published_lines == snapshot_target_lines {
        return None;
    }
    let requested_delta = signed_line_delta(
        &queue_line_counts(live_before),
        &queue_line_counts(live_requested),
    );
    let snapshot_delta =
        signed_line_delta(&queue_line_counts(snapshot_before), &snapshot_target_lines);
    let mut effect_lines = BTreeSet::new();
    effect_lines.extend(requested_delta.keys().cloned());
    effect_lines.extend(snapshot_delta.keys().cloned());
    let live_effect_counts = project_line_counts(&live_published_lines, &effect_lines);
    let snapshot_effect_counts = project_line_counts(&snapshot_target_lines, &effect_lines);
    if live_effect_counts == snapshot_effect_counts {
        return None;
    }
    let live_before_lines = queue_line_counts(live_before);
    let live_delta = signed_line_delta(&live_before_lines, &live_published_lines);
    let live_effect = project_line_delta(&live_delta, &effect_lines);
    let snapshot_effect = project_line_delta(&snapshot_delta, &effect_lines);
    Some(StrikeSnapshotTargetDivergence {
        live_before_len: live_before.len(),
        live_published_len: live_published.len(),
        snapshot_before_len: snapshot_before.len(),
        snapshot_target_len: snapshot_target.len(),
        live_before_hash: content_hash(live_before),
        live_published_hash: content_hash(live_published),
        snapshot_before_hash: content_hash(snapshot_before),
        snapshot_target_hash: content_hash(snapshot_target),
        live_effect_line_delta: line_delta_total(&live_effect),
        snapshot_effect_line_delta: line_delta_total(&snapshot_effect),
        live_effect_delta_hash: line_delta_hash(&live_effect),
        snapshot_effect_delta_hash: line_delta_hash(&snapshot_effect),
    })
}

fn queue_line_counts(doc: &str) -> BTreeMap<String, i64> {
    let mut counts = BTreeMap::new();
    let Ok(components) = agent_doc_element::element::parse(doc) else {
        return counts;
    };
    for component in components
        .iter()
        .filter(|component| component.name == "queue")
    {
        for line in component.content(doc).lines() {
            *counts.entry(line.to_string()).or_default() += 1;
        }
    }
    counts
}

fn signed_line_delta(
    before: &BTreeMap<String, i64>,
    after: &BTreeMap<String, i64>,
) -> BTreeMap<String, i64> {
    let mut delta = BTreeMap::new();
    for (line, before_count) in before {
        let change = after.get(line).copied().unwrap_or(0) - *before_count;
        if change != 0 {
            delta.insert(line.clone(), change);
        }
    }
    for (line, after_count) in after {
        if !before.contains_key(line) {
            delta.insert(line.clone(), *after_count);
        }
    }
    delta
}

fn project_line_delta(
    delta: &BTreeMap<String, i64>,
    lines: &BTreeSet<String>,
) -> BTreeMap<String, i64> {
    lines
        .iter()
        .filter_map(|line| {
            let change = delta.get(line).copied().unwrap_or(0);
            (change != 0).then(|| (line.clone(), change))
        })
        .collect()
}

fn project_line_counts(
    counts: &BTreeMap<String, i64>,
    lines: &BTreeSet<String>,
) -> BTreeMap<String, i64> {
    lines
        .iter()
        .filter_map(|line| {
            let count = counts.get(line).copied().unwrap_or(0);
            (count != 0).then(|| (line.clone(), count))
        })
        .collect()
}

fn line_delta_total(delta: &BTreeMap<String, i64>) -> i64 {
    delta.values().sum()
}

fn line_delta_hash(delta: &BTreeMap<String, i64>) -> String {
    let mut rendered = String::new();
    for (line, change) in delta {
        rendered.push_str(&change.to_string());
        rendered.push('\n');
        rendered.push_str(line);
        rendered.push('\n');
    }
    content_hash(&rendered)
}

/// `dst` with each scoped top-level body replaced by the same identity's body
/// in `src`. Unlike `replace_component_bodies`, the documents may differ by
/// components outside `scope`: a created recap must not block carrying a
/// status patch beside it.
fn splice_component_bodies_by_identity(
    dst: &str,
    src: &str,
    scope: &agent_doc_element::component_scope::ComponentWriteScope,
) -> Option<String> {
    use agent_doc_element::component_scope::top_level_component_bodies;
    if scope.is_empty() {
        return Some(dst.to_string());
    }
    let dst_bodies = top_level_component_bodies(dst)?;
    let src_bodies = top_level_component_bodies(src)?;
    if scope.components().iter().any(|scoped| {
        !dst_bodies.iter().any(|body| &body.component == scoped)
            || !src_bodies.iter().any(|body| &body.component == scoped)
    }) {
        return None;
    }
    let mut spliced = String::with_capacity(dst.len());
    let mut cursor = 0usize;
    for dst_body in &dst_bodies {
        if !scope.contains(&dst_body.component.name, dst_body.component.occurrence) {
            continue;
        }
        let src_body = src_bodies
            .iter()
            .find(|body| body.component == dst_body.component)?;
        spliced.push_str(&dst[cursor..dst_body.body.start]);
        spliced.push_str(&src[src_body.body.clone()]);
        cursor = dst_body.body.end;
    }
    spliced.push_str(&dst[cursor..]);
    Some(spliced)
}

/// Sections of components the agent created that the editor cut does not hold.
fn created_sections_absent_from(
    agent: &[agent_doc_element::component_scope::TopLevelComponentBody],
    base: &[agent_doc_element::component_scope::TopLevelComponentBody],
    editor: &[agent_doc_element::component_scope::TopLevelComponentBody],
) -> Vec<std::ops::Range<usize>> {
    agent
        .iter()
        .filter(|body| {
            body.component.name != AGENT_RESPONSE_COMPONENT
                && !base
                    .iter()
                    .any(|candidate| candidate.component == body.component)
                && !editor
                    .iter()
                    .any(|candidate| candidate.component == body.component)
        })
        .map(|body| body.section.clone())
        .collect()
}

fn excise_sections(doc: &str, ranges: &[std::ops::Range<usize>]) -> String {
    if ranges.is_empty() {
        return doc.to_string();
    }
    let mut ranges = ranges.to_vec();
    ranges.sort_by_key(|range| range.start);
    let mut out = String::with_capacity(doc.len());
    let mut cursor = 0usize;
    for range in ranges {
        if range.start < cursor || range.end > doc.len() {
            continue;
        }
        out.push_str(&doc[cursor..range.start]);
        cursor = range.end;
    }
    out.push_str(&doc[cursor..]);
    out
}

/// Insert each component the agent created and the editor cut lacks, at the
/// canonical slot. A section that does not parse back out is left uncarried
/// so [`dropped_agent_component_ops`] reports it.
fn insert_agent_created_components(
    agent: &[agent_doc_element::component_scope::TopLevelComponentBody],
    agent_target: &str,
    base: &[agent_doc_element::component_scope::TopLevelComponentBody],
    editor: &[agent_doc_element::component_scope::TopLevelComponentBody],
    mut rebased: String,
) -> String {
    use agent_doc_element::component_scope::top_level_component_bodies;
    for body in agent {
        if body.component.name == AGENT_RESPONSE_COMPONENT
            || base
                .iter()
                .any(|candidate| candidate.component == body.component)
            || editor
                .iter()
                .any(|candidate| candidate.component == body.component)
        {
            continue;
        }
        let Some(current) = top_level_component_bodies(&rebased) else {
            return rebased;
        };
        if current
            .iter()
            .any(|candidate| candidate.component == body.component)
        {
            continue;
        }
        let section = &agent_target[body.section.clone()];
        if let Some(updated) = insert_component_section(&rebased, &body.component.name, section) {
            rebased = updated;
        }
    }
    rebased
}

fn insert_component_section(dst: &str, name: &str, section: &str) -> Option<String> {
    use agent_doc_element::component_scope::top_level_component_bodies;
    let components = element::parse(dst).ok()?;
    let offset = element::canonical_managed_component_insertion_offset(dst, &components, name);
    if offset > dst.len() {
        return None;
    }
    let section = section.trim_matches('\n');
    let mut updated = String::with_capacity(dst.len() + section.len() + 2);
    updated.push_str(&dst[..offset]);
    if !updated.is_empty() && !updated.ends_with('\n') {
        updated.push('\n');
    }
    // Scaffold sections start with a blank line (`RECAP_SECTION`, `TODO_SECTION`).
    if !updated.is_empty() {
        updated.push('\n');
    }
    updated.push_str(section);
    updated.push('\n');
    let after = &dst[offset..];
    if !after.is_empty() && !after.starts_with('\n') {
        updated.push('\n');
    }
    updated.push_str(after);
    let bodies = top_level_component_bodies(&updated)?;
    bodies
        .iter()
        .any(|body| body.component.name == name)
        .then_some(updated)
}

/// Rebase a retained target only when the converged editor cut still carries a
/// stable semantic anchor from the intent's original base.
///
/// A controller restart may expose a newer operator edit, but an unrelated or
/// replacement document must never be treated as that edit and overwritten.
/// Exact generic headings are intentionally not sufficient evidence; prompt
/// headings, frontmatter fields, and ordinary retained content are.
///
/// `#retainedprojectionclobber`: the result must also carry every line the
/// operator added over the intent's base. A retained write is the agent's
/// unapplied op; it rolls FORWARD onto the operator's text and never replaces
/// it. When the merge cannot place an operator line, the rebase is refused with
/// [`OperatorTextWouldBeLost`] instead of returning a projection that would
/// delete operator text from every replica and from disk.
pub fn rebase_retained_target_over_editor_cut(
    merge_base: &str,
    agent_target: &str,
    editor_cut: &str,
) -> Result<String> {
    let has_stable_anchor = merge_base
        .lines()
        .map(str::trim)
        .filter(|line| retained_rebase_anchor_line(line))
        .any(|line| editor_cut.lines().any(|candidate| candidate.trim() == line));
    anyhow::ensure!(
        has_stable_anchor,
        "retained rebase rejected unrelated editor projection without a stable base anchor"
    );
    let rebase =
        rebase_agent_candidate_over_editor_cut_reconciled(merge_base, agent_target, editor_cut)?;
    let rebased =
        agent_doc_queue::queue_mirror_projection::strip_empty_list_placeholders_across_queues(
            &rebase.rebased,
        )?
        .unwrap_or(rebase.rebased);
    let lost = operator_lines_lost(
        &rebase.merge_base,
        agent_target,
        &rebase.editor_reconciled,
        &rebased,
    );
    if !lost.is_empty() {
        return Err(OperatorTextWouldBeLost { lines: lost }.into());
    }
    // A projection that would only repeat rows the cut
    // already holds is the fixed point. Answer the cut itself, so every caller
    // (the controller's `TargetVisible`, `retained_target_carried_by_cut`)
    // sees convergence instead of appending one more copy per derivation.
    if rebase_only_repeats_cut_lines(editor_cut, &rebased) {
        return Ok(editor_cut.to_string());
    }
    Ok(rebased)
}

/// `#composefault` root: whether `cut` already carries the retained write
/// `merge_base` -> `retained_target`.
///
/// It does when the cut holds the target's delta verbatim, or when projecting
/// the retained write over the cut ([`rebase_retained_target_over_editor_cut`],
/// the controller's own projection) is a fixed point. That is the
/// controller's `TargetVisible` reading of a retained intent, so a binary write
/// derived over such a cut was derived over the retained write's result: it is
/// that write's successor, and composing the two would replay the retained
/// write's changes a second time against an older base.
pub fn retained_target_carried_by_cut(merge_base: &str, retained_target: &str, cut: &str) -> bool {
    if retained_target == cut {
        return true;
    }
    if retained_target == merge_base {
        return false;
    }
    if agent_doc_merge::captured_splice::current_contains_delta(merge_base, retained_target, cut) {
        return true;
    }
    let Ok(rebased) = rebase_retained_target_over_editor_cut(merge_base, retained_target, cut)
    else {
        return false;
    };
    let rebased = agent_doc_merge::response_cell::deduplicate_response_cells(&rebased)
        .ok()
        .flatten()
        .unwrap_or(rebased);
    rebased == cut
        || agent_doc_merge::captured_splice::without_binary_owned_markers(&rebased)
            == agent_doc_merge::captured_splice::without_binary_owned_markers(cut)
}

/// `rebased` keeps every line of `cut` in order and adds
/// only further copies of non-blank lines `cut` already holds (blank lines may
/// ride along).
///
/// Such a rebase places no text the cut lacks, so the cut already carries
/// everything the retained write can contribute: it is the projection's fixed
/// point. Applying it would only append another copy of rows an earlier
/// projection of the same write placed. That happens when the merge cannot
/// carry part of the retained delta (an empty `%% %%` comment leaf): the
/// projection never matches the intent's exact delta, so every later
/// derivation re-adds the rows it did carry.
///
/// A rebase that adds a line the cut does not hold, removes or reorders a line,
/// adds only blank lines, or changes nothing answers `false`.
pub fn rebase_only_repeats_cut_lines(cut: &str, rebased: &str) -> bool {
    if cut == rebased {
        return false;
    }
    let cut_lines: Vec<&str> = cut.lines().collect();
    let cut_set: HashSet<&str> = cut_lines.iter().copied().collect();
    let mut pending = cut_lines.iter().peekable();
    let mut repeated_text = false;
    for line in rebased.lines() {
        if pending.peek().is_some_and(|next| **next == line) {
            pending.next();
            continue;
        }
        if line.trim().is_empty() {
            continue;
        }
        if !cut_set.contains(line) {
            return false;
        }
        repeated_text = true;
    }
    pending.peek().is_none() && repeated_text
}

/// `#retainedprojectionclobber`: a retained rebase that would have deleted
/// text the operator typed after the retained intent's base.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperatorTextWouldBeLost {
    /// The operator-added lines (trimmed) the rebased projection does not carry.
    pub lines: Vec<String>,
}

impl std::fmt::Display for OperatorTextWouldBeLost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "retained rebase refused: it would delete {} operator-authored line(s) typed after the retained base",
            self.lines.len()
        )
    }
}

impl std::error::Error for OperatorTextWouldBeLost {}

/// `#retainedprojectionclobber`: operator-added lines of `editor_cut` (over
/// `merge_base`) that `rebased` does not carry, in editor order.
///
/// A line counts as operator-added when the cut holds more copies of it than
/// the base. The agent target was derived from the base, so it never intends to
/// delete such a copy: the rebase must hold every copy the cut holds, less the
/// base copies `agent_target` itself removed.
///
/// A line the operator EDITED (it replaced base lines) may also survive merged
/// with the agent's edit of the same line, e.g. the agent checks a todo the
/// operator was amending: `- [x] [#t1] write tests and docs`. Such a line is
/// carried when some rebased line that is neither a base line nor an agent
/// target line holds every word the operator inserted. A line the operator
/// typed from nothing must survive verbatim. Blank lines and binary-owned
/// markers (boundary markers, the `(HEAD)` heading suffix) are not operator
/// text.
pub fn operator_lines_lost(
    merge_base: &str,
    agent_target: &str,
    editor_cut: &str,
    rebased: &str,
) -> Vec<String> {
    fn trimmed_lines(text: &str) -> Vec<String> {
        agent_doc_merge::captured_splice::without_binary_owned_markers(text)
            .lines()
            // A top-level empty marker is an editor placeholder. A blank
            // subitem (`  - `) is operator structure and counts
            // (`#blanksubitem`).
            .filter(|line| {
                !agent_doc_element_queue::subprompts::is_empty_list_placeholder_line(line)
            })
            .map(|line| line.trim().to_string())
            .filter(|line| !line.is_empty())
            .collect()
    }
    fn counts(lines: &[String]) -> std::collections::HashMap<&str, usize> {
        let mut counts = std::collections::HashMap::new();
        for line in lines {
            *counts.entry(line.as_str()).or_insert(0) += 1;
        }
        counts
    }
    fn words(line: &str) -> std::collections::HashMap<&str, usize> {
        let mut words = std::collections::HashMap::new();
        for word in line.split_whitespace() {
            *words.entry(word).or_insert(0) += 1;
        }
        words
    }
    let base_lines = trimmed_lines(merge_base);
    let target_lines = trimmed_lines(agent_target);
    let cut_lines = trimmed_lines(editor_cut);
    let rebased_lines = trimmed_lines(rebased);
    let (base, target, cut, rebased_counts) = (
        counts(&base_lines),
        counts(&target_lines),
        counts(&cut_lines),
        counts(&rebased_lines),
    );

    // The base words each operator-changed cut line replaced (its line-diff
    // hunk). Absent for a line inserted into an otherwise unchanged region.
    let mut replaced_words: std::collections::HashMap<usize, Vec<&str>> =
        std::collections::HashMap::new();
    for op in similar::capture_diff_slices(similar::Algorithm::Myers, &base_lines, &cut_lines) {
        if let similar::DiffOp::Replace {
            old_index,
            old_len,
            new_index,
            new_len,
        } = op
        {
            let replaced: Vec<&str> = base_lines[old_index..old_index + old_len]
                .iter()
                .flat_map(|line| line.split_whitespace())
                .collect();
            for index in new_index..new_index + new_len {
                replaced_words.insert(index, replaced.clone());
            }
        }
    }

    let mut seen = HashSet::new();
    let mut lost = Vec::new();
    for (index, line) in cut_lines.iter().enumerate() {
        let line = line.as_str();
        if !seen.insert(line) {
            continue;
        }
        let cut_count = cut.get(line).copied().unwrap_or(0);
        let base_count = base.get(line).copied().unwrap_or(0);
        if cut_count <= base_count {
            continue;
        }
        // Every copy the cut holds survives, less the base copies the agent
        // itself removed: the operator's added copies are never the agent's.
        let agent_removed = base_count.saturating_sub(target.get(line).copied().unwrap_or(0));
        if rebased_counts.get(line).copied().unwrap_or(0) >= cut_count.saturating_sub(agent_removed)
        {
            continue;
        }
        let replaced = cut_lines
            .iter()
            .enumerate()
            .filter(|(candidate, text)| text.as_str() == line && *candidate >= index)
            .find_map(|(candidate, _)| replaced_words.get(&candidate));
        let carried_merged = replaced.is_some_and(|replaced| {
            let mut inserted = words(line);
            for word in replaced {
                if let Some(count) = inserted.get_mut(word) {
                    *count = count.saturating_sub(1);
                }
            }
            inserted.retain(|_, count| *count > 0);
            // A deletion-only edit inserts no word; there is nothing of the
            // operator's to look for in a merged line.
            inserted.is_empty()
                || rebased_lines.iter().any(|candidate| {
                    let candidate = candidate.as_str();
                    !base.contains_key(candidate)
                        && (!target.contains_key(candidate) || target.contains_key(line))
                        && {
                            let available = words(candidate);
                            inserted.iter().all(|(word, needed)| {
                                available.get(word).copied().unwrap_or(0) >= *needed
                            })
                        }
                })
        });
        if !carried_merged {
            lost.push(line.to_string());
        }
    }
    lost
}

/// `#replayafterack`: lines of [content] that sit outside every component
/// (frontmatter included), trimmed. Component bodies are the only place a
/// document write may land; text outside them is headings and prose the
/// operator owns.
fn unscoped_lines(content: &str) -> Option<std::collections::HashSet<String>> {
    let components = agent_doc_element::element::parse(content).ok()?;
    let mut covered = vec![false; content.len()];
    for component in &components {
        for flag in &mut covered[component.open_start..component.close_end.min(content.len())] {
            *flag = true;
        }
    }
    let mut lines = std::collections::HashSet::new();
    let mut offset = 0;
    for line in content.split_inclusive('\n') {
        let start = offset;
        offset += line.len();
        if covered[start..offset].iter().all(|flag| !flag) {
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                lines.insert(trimmed.to_string());
            }
        }
    }
    Some(lines)
}

/// `#replayafterack`: true when a retained rebase placed text outside every
/// component that neither the editor cut nor the agent target has there. That
/// is merge residue (fpe.md, 2026-09-29: response lines and a torn boundary
/// marker after `<!-- /agent:done -->`), never a write the intent asked for.
pub fn rebase_introduces_unscoped_text(
    rebased: &str,
    editor_cut: &str,
    agent_target: &str,
) -> bool {
    let (Some(rebased), Some(cut), Some(target)) = (
        unscoped_lines(rebased),
        unscoped_lines(editor_cut),
        unscoped_lines(agent_target),
    ) else {
        return true;
    };
    rebased
        .iter()
        .any(|line| !cut.contains(line) && !target.contains(line))
}

fn retained_rebase_anchor_line(line: &str) -> bool {
    if line.len() < 8 || line.starts_with("<!-- agent:") {
        return false;
    }
    !matches!(
        line.to_ascii_lowercase().as_str(),
        "# queue"
            | "## queue"
            | "# backlog"
            | "## backlog"
            | "# exchange"
            | "## exchange"
            | "# done"
            | "## done"
    )
}

pub use agent_doc_merge::document_replay::{ExactDocumentReplay, coalesce_exact_document_replay};

/// Admission policy for editor patch transports under reliable document
/// liveness. Payload delivery requires both an open-set fact and its editor
/// registration on the same Lazily plane. An incomplete registration is
/// fail-closed; an agreed detached state lets the caller use disk authority.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditorDeliveryAdmission {
    DeliverToLiveEditor,
    RecoverThroughDocumentAuthority,
    Detached,
    RefuseIncompleteRegistration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EditorDeliveryAdmissionFacts {
    pub reliable_editor_live: bool,
    pub registration_available: bool,
}

pub const fn decide_editor_delivery_admission(
    facts: EditorDeliveryAdmissionFacts,
) -> EditorDeliveryAdmission {
    match (facts.reliable_editor_live, facts.registration_available) {
        (true, true) => EditorDeliveryAdmission::DeliverToLiveEditor,
        // The reliable open-set can lead the registration projection by one
        // edge while an editor reattaches. Do not fail before the caller can
        // retain/replay the write through CRDT + Lazily authority.
        (true, false) => EditorDeliveryAdmission::RecoverThroughDocumentAuthority,
        (false, false) => EditorDeliveryAdmission::Detached,
        (false, true) => EditorDeliveryAdmission::RefuseIncompleteRegistration,
    }
}

impl VisibleWriteDecision {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Apply => "apply",
            Self::DeferActiveTyping => "defer_active_typing",
        }
    }
}

pub fn decide_visible_write_after_typing(facts: VisibleWriteTypingFacts) -> VisibleWriteDecision {
    let _timeout_ms = facts.timeout_ms;
    if facts.idle_reached {
        VisibleWriteDecision::Apply
    } else {
        VisibleWriteDecision::DeferActiveTyping
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisibleWriteCommitCandidateFacts {
    pub commit_candidate_hash: String,
    pub applied_commit_candidate_hash: Option<String>,
    pub model_revision: Option<u64>,
    pub editor_applied_observed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VisibleWriteCommitCandidateDecision {
    Proven,
    MissingProof,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VisibleWriteCommitCandidateState {
    AwaitingProof,
    ModelRevisionObserved,
    EditorAppliedObserved,
    ModelRevisionAndAppliedObserved,
    Proven,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VisibleWriteCommitCandidateEvent {
    ModelRevisionSeen,
    EditorAppliedSeen,
    CommitCandidateHashMatched,
}

pub struct VisibleWriteCommitCandidateMachine {
    ctx: ThreadSafeContext,
    machine:
        ThreadSafeStateMachine<VisibleWriteCommitCandidateState, VisibleWriteCommitCandidateEvent>,
}

impl VisibleWriteCommitCandidateMachine {
    /// Join this machine to `scope`'s graph (`#stategraphjoin`).
    ///
    /// A visible write's commit candidacy belongs to the document: the proof can arrive after the turn that produced it has closed.
    ///
    /// The scope owns the context, so dropping the scope drops this machine's cells.
    pub fn new_in(
        scope: &agent_doc_state_scope::DocumentScope,
        initial: VisibleWriteCommitCandidateState,
    ) -> Self {
        let ctx = scope.ctx().clone();
        let machine =
            ThreadSafeStateMachine::new(&ctx, initial, transition_visible_write_commit_candidate);
        Self { ctx, machine }
    }

    /// Standalone machine in a private context — a pure-transition helper for unit
    /// tests only. A long-lived owner must use [`Self::new_in`].
    pub fn new(initial: VisibleWriteCommitCandidateState) -> Self {
        // #stategraphjoin-allow: standalone pure-transition helper kept beside `new_in` for unit tests; no long-lived owner holds it.
        let ctx = ThreadSafeContext::new();
        let machine =
            ThreadSafeStateMachine::new(&ctx, initial, transition_visible_write_commit_candidate);
        Self { ctx, machine }
    }

    pub fn send(&self, event: VisibleWriteCommitCandidateEvent) -> bool {
        self.machine.send(&self.ctx, event)
    }

    pub fn state(&self) -> VisibleWriteCommitCandidateState {
        self.machine.state(&self.ctx)
    }

    pub fn transition(
        initial: VisibleWriteCommitCandidateState,
        event: VisibleWriteCommitCandidateEvent,
    ) -> Option<VisibleWriteCommitCandidateState> {
        let machine = Self::new(initial);
        machine.send(event).then(|| machine.state())
    }
}

pub fn transition_visible_write_commit_candidate(
    current: &VisibleWriteCommitCandidateState,
    event: &VisibleWriteCommitCandidateEvent,
) -> Option<VisibleWriteCommitCandidateState> {
    use VisibleWriteCommitCandidateEvent::*;
    use VisibleWriteCommitCandidateState::*;

    match (*current, *event) {
        (AwaitingProof, ModelRevisionSeen) => Some(ModelRevisionObserved),
        (AwaitingProof, EditorAppliedSeen) => Some(EditorAppliedObserved),
        (ModelRevisionObserved, EditorAppliedSeen) => Some(ModelRevisionAndAppliedObserved),
        (EditorAppliedObserved, ModelRevisionSeen) => Some(ModelRevisionAndAppliedObserved),
        (ModelRevisionAndAppliedObserved, CommitCandidateHashMatched) => Some(Proven),
        (Proven, ModelRevisionSeen | EditorAppliedSeen | CommitCandidateHashMatched) => {
            Some(Proven)
        }
        _ => None,
    }
}

pub fn visible_write_commit_candidate_state(
    facts: &VisibleWriteCommitCandidateFacts,
) -> VisibleWriteCommitCandidateState {
    let machine =
        VisibleWriteCommitCandidateMachine::new(VisibleWriteCommitCandidateState::AwaitingProof);
    if facts.model_revision.is_some_and(|revision| revision > 0) {
        machine.send(VisibleWriteCommitCandidateEvent::ModelRevisionSeen);
    }
    if facts.editor_applied_observed {
        machine.send(VisibleWriteCommitCandidateEvent::EditorAppliedSeen);
    }
    if !facts.commit_candidate_hash.trim().is_empty()
        && facts
            .applied_commit_candidate_hash
            .as_deref()
            .is_some_and(|applied_hash| {
                applied_hash.eq_ignore_ascii_case(&facts.commit_candidate_hash)
            })
    {
        machine.send(VisibleWriteCommitCandidateEvent::CommitCandidateHashMatched);
    }
    machine.state()
}

pub fn decide_visible_write_commit_candidate(
    facts: &VisibleWriteCommitCandidateFacts,
) -> VisibleWriteCommitCandidateDecision {
    match visible_write_commit_candidate_state(facts) {
        VisibleWriteCommitCandidateState::Proven => VisibleWriteCommitCandidateDecision::Proven,
        VisibleWriteCommitCandidateState::AwaitingProof
        | VisibleWriteCommitCandidateState::ModelRevisionObserved
        | VisibleWriteCommitCandidateState::EditorAppliedObserved
        | VisibleWriteCommitCandidateState::ModelRevisionAndAppliedObserved => {
            VisibleWriteCommitCandidateDecision::MissingProof
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisibleWriteMaterializedCarryForwardFacts {
    pub commit_candidate_hash: String,
    pub proven_commit_candidate_hash: Option<String>,
    pub file_content_hash: String,
    pub proven_file_content_hash: Option<String>,
    pub live_buffer_hash: String,
    pub proven_live_buffer_hash: Option<String>,
    pub model_revision: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VisibleWriteMaterializedCarryForwardDecision {
    Proven,
    MissingProof,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VisibleWriteMaterializedCarryForwardState {
    AwaitingProof,
    ModelRevisionObserved,
    LiveBufferMatched,
    FileContentMatched,
    CandidateMatched,
    Proven,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VisibleWriteMaterializedCarryForwardEvent {
    ModelRevisionSeen,
    LiveBufferHashMatched,
    FileContentHashMatched,
    CommitCandidateHashMatched,
}

pub struct VisibleWriteMaterializedCarryForwardMachine {
    ctx: ThreadSafeContext,
    machine: ThreadSafeStateMachine<
        VisibleWriteMaterializedCarryForwardState,
        VisibleWriteMaterializedCarryForwardEvent,
    >,
}

impl VisibleWriteMaterializedCarryForwardMachine {
    /// Join this machine to `scope`'s graph (`#stategraphjoin`).
    ///
    /// Carry-forward exists precisely to survive a turn boundary, so a turn-scoped graph would drop it at exactly the moment it is needed.
    ///
    /// The scope owns the context, so dropping the scope drops this machine's cells.
    pub fn new_in(
        scope: &agent_doc_state_scope::DocumentScope,
        initial: VisibleWriteMaterializedCarryForwardState,
    ) -> Self {
        let ctx = scope.ctx().clone();
        let machine = ThreadSafeStateMachine::new(
            &ctx,
            initial,
            transition_visible_write_materialized_carry_forward,
        );
        Self { ctx, machine }
    }

    /// Standalone machine in a private context — a pure-transition helper for unit
    /// tests only. A long-lived owner must use [`Self::new_in`].
    pub fn new(initial: VisibleWriteMaterializedCarryForwardState) -> Self {
        // #stategraphjoin-allow: standalone pure-transition helper kept beside `new_in` for unit tests; no long-lived owner holds it.
        let ctx = ThreadSafeContext::new();
        let machine = ThreadSafeStateMachine::new(
            &ctx,
            initial,
            transition_visible_write_materialized_carry_forward,
        );
        Self { ctx, machine }
    }

    pub fn send(&self, event: VisibleWriteMaterializedCarryForwardEvent) -> bool {
        self.machine.send(&self.ctx, event)
    }

    pub fn state(&self) -> VisibleWriteMaterializedCarryForwardState {
        self.machine.state(&self.ctx)
    }

    pub fn transition(
        initial: VisibleWriteMaterializedCarryForwardState,
        event: VisibleWriteMaterializedCarryForwardEvent,
    ) -> Option<VisibleWriteMaterializedCarryForwardState> {
        let machine = Self::new(initial);
        machine.send(event).then(|| machine.state())
    }
}

pub fn transition_visible_write_materialized_carry_forward(
    current: &VisibleWriteMaterializedCarryForwardState,
    event: &VisibleWriteMaterializedCarryForwardEvent,
) -> Option<VisibleWriteMaterializedCarryForwardState> {
    use VisibleWriteMaterializedCarryForwardEvent::*;
    use VisibleWriteMaterializedCarryForwardState::*;

    match (*current, *event) {
        (AwaitingProof, ModelRevisionSeen) => Some(ModelRevisionObserved),
        (ModelRevisionObserved, LiveBufferHashMatched) => Some(LiveBufferMatched),
        (LiveBufferMatched, FileContentHashMatched) => Some(FileContentMatched),
        (FileContentMatched, CommitCandidateHashMatched) => Some(Proven),
        (
            Proven,
            ModelRevisionSeen
            | LiveBufferHashMatched
            | FileContentHashMatched
            | CommitCandidateHashMatched,
        ) => Some(Proven),
        _ => None,
    }
}

pub fn visible_write_materialized_carry_forward_state(
    facts: &VisibleWriteMaterializedCarryForwardFacts,
) -> VisibleWriteMaterializedCarryForwardState {
    let machine = VisibleWriteMaterializedCarryForwardMachine::new(
        VisibleWriteMaterializedCarryForwardState::AwaitingProof,
    );
    if facts.model_revision.is_some_and(|revision| revision > 0) {
        machine.send(VisibleWriteMaterializedCarryForwardEvent::ModelRevisionSeen);
    }
    if !facts.live_buffer_hash.trim().is_empty()
        && facts
            .proven_live_buffer_hash
            .as_deref()
            .is_some_and(|hash| hash.eq_ignore_ascii_case(&facts.live_buffer_hash))
    {
        machine.send(VisibleWriteMaterializedCarryForwardEvent::LiveBufferHashMatched);
    }
    if !facts.file_content_hash.trim().is_empty()
        && facts
            .proven_file_content_hash
            .as_deref()
            .is_some_and(|hash| hash.eq_ignore_ascii_case(&facts.file_content_hash))
    {
        machine.send(VisibleWriteMaterializedCarryForwardEvent::FileContentHashMatched);
    }
    if !facts.commit_candidate_hash.trim().is_empty()
        && facts
            .proven_commit_candidate_hash
            .as_deref()
            .is_some_and(|hash| hash.eq_ignore_ascii_case(&facts.commit_candidate_hash))
    {
        machine.send(VisibleWriteMaterializedCarryForwardEvent::CommitCandidateHashMatched);
    }
    machine.state()
}

pub fn decide_visible_write_materialized_carry_forward(
    facts: &VisibleWriteMaterializedCarryForwardFacts,
) -> VisibleWriteMaterializedCarryForwardDecision {
    match visible_write_materialized_carry_forward_state(facts) {
        VisibleWriteMaterializedCarryForwardState::Proven => {
            VisibleWriteMaterializedCarryForwardDecision::Proven
        }
        VisibleWriteMaterializedCarryForwardState::AwaitingProof
        | VisibleWriteMaterializedCarryForwardState::ModelRevisionObserved
        | VisibleWriteMaterializedCarryForwardState::LiveBufferMatched
        | VisibleWriteMaterializedCarryForwardState::FileContentMatched
        | VisibleWriteMaterializedCarryForwardState::CandidateMatched => {
            VisibleWriteMaterializedCarryForwardDecision::MissingProof
        }
    }
}

pub fn visible_write_guard_event(decision: VisibleWriteDecision, source: &str) -> FlowEvent {
    let outcome = match decision {
        VisibleWriteDecision::Apply => FlowOutcome::Completed,
        VisibleWriteDecision::DeferActiveTyping => FlowOutcome::Blocked,
    };
    FlowEvent::new(
        FlowName::DocumentMutation,
        FlowStage::PreWriteGuard,
        outcome,
    )
    .with_reason(format!(
        "visible_write_typing_{}:{source}",
        decision.as_str()
    ))
}

pub fn visible_write_current_changed_event(source: &str) -> FlowEvent {
    FlowEvent::new(
        FlowName::DocumentMutation,
        FlowStage::PreWriteGuard,
        FlowOutcome::Blocked,
    )
    .with_reason(format!("visible_write_current_changed:{source}"))
}

/// Outcome of reconciling the visible-write guard with the on-disk state.
///
/// The caller owns IO and live-buffer inspection. This policy value only
/// distinguishes a clean write from reconcilable disk drift that should trigger
/// a re-merge before retrying the visible write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VisibleWriteReconcile {
    /// Disk and the live editor buffer agree with the expected content; the
    /// caller may write its computed payload.
    Clean,
    /// The on-disk file drifted after the response merge was computed, but the
    /// live editor buffer did not diverge. Carries the fresh disk content so the
    /// caller can re-merge the captured response against it and retry.
    DiskDrifted { fresh_current: String },
}

/// Drive the visible-write reconcile policy.
///
/// Starting from `initial_current`/`initial_payload`, repeatedly consult
/// `guard`. On [`VisibleWriteReconcile::Clean`], the current payload is safe to
/// write and `(current, payload)` is returned. On reconcilable disk drift,
/// `recompute` re-merges against the fresh disk content and the guard is retried
/// up to `max_attempts`. If drift never settles, `fail_closed` is invoked so the
/// orchestration layer can return its normal retry/error path.
pub fn reconcile_visible_write<C: ?Sized, T>(
    context: &C,
    initial_current: String,
    initial_payload: T,
    max_attempts: usize,
    mut guard: impl FnMut(&C, &str, &T) -> Result<VisibleWriteReconcile>,
    mut recompute: impl FnMut(&str) -> Result<T>,
    fail_closed: impl FnOnce(&C, &str, &T) -> Result<()>,
) -> Result<(String, T)> {
    let mut current = initial_current;
    let mut payload = initial_payload;
    if max_attempts == 0 {
        fail_closed(context, &current, &payload)?;
        return Ok((current, payload));
    }
    // `#implementlazilyowned`: Lazily owns the reconcile epochs. A clean guard
    // is the applied receipt; reconcilable disk drift is `Superseded` and the
    // re-merged payload is re-desired over the fresh disk cut.
    let drive = agent_doc_effect_cas::drive_effect_epochs(
        "visible-write-reconcile",
        agent_doc_hash::content_hash(&current),
        u32::try_from(max_attempts).unwrap_or(u32::MAX),
        &mut |_| match guard(context, &current, &payload)? {
            VisibleWriteReconcile::Clean => Ok(agent_doc_effect_cas::EpochStep::Applied {
                receipt: (),
                authority: agent_doc_hash::content_hash(&current),
            }),
            VisibleWriteReconcile::DiskDrifted { fresh_current } => {
                current = fresh_current;
                payload = recompute(&current)?;
                Ok(agent_doc_effect_cas::EpochStep::Superseded {
                    observed: agent_doc_hash::content_hash(&current),
                    reason: (),
                })
            }
        },
        &mut |_, _| Ok(agent_doc_effect_cas::Pace::Continue),
    )?;
    if !matches!(drive, agent_doc_effect_cas::EpochDrive::Applied(())) {
        fail_closed(context, &current, &payload)?;
    }
    Ok((current, payload))
}

/// Decide whether a direct disk fallback must be refused after an editor IPC
/// delivery attempt already failed.
///
/// An active editor authority means the editor buffer, not the disk replica, owns
/// the current document text. Transport reachability cannot change authority:
/// a dead listener pauses delivery while Lazily retains the editor intent.
/// The durable reliable-sync liveness projection is the sole editor-authority
/// signal. Plugin-owner leases and socket status are deliberately absent from the
/// authority decision; they describe transport health, not document ownership.
pub fn editor_authority_blocks_disk_write(editor_authority_active: bool) -> bool {
    editor_authority_active
}

/// Apply `❯ ` prefix to lines in `content` that appear in `prefix_lines`.
///
/// IPC patch content is normalized before delivery so newly-appended lines
/// already carry the prompt prefix when the editor applies them.
pub fn normalize_patch_content(content: &str, prefix_lines: &[String]) -> String {
    if prefix_lines.is_empty() {
        return content.to_string();
    }
    let mut remaining = normalization_target_counts(prefix_lines);
    let mut result = String::with_capacity(content.len() + 2 * prefix_lines.len());
    for line in content.lines() {
        let bare = line
            .trim_end()
            .strip_prefix("\u{276f} ")
            .unwrap_or(line.trim_end());
        if line_looks_like_plain_response_after_prompt(bare) {
            result.push_str(line);
            result.push('\n');
            continue;
        }
        if !line.starts_with("\u{276f} ")
            && let Some(remaining_count) = remaining.get_mut(bare)
            && *remaining_count > 0
        {
            result.push_str("\u{276f} ");
            *remaining_count -= 1;
        }
        result.push_str(line);
        result.push('\n');
    }
    if !content.ends_with('\n') && result.ends_with('\n') {
        result.truncate(result.len() - 1);
    }
    result
}

fn normalize_component_content_for_delta(content: &str) -> String {
    agent_doc_diff::strip_comments(&strip_boundary_markers(content))
}

fn containment_line(line: &str) -> Option<String> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.to_string())
}

fn base_prompt_prefix_equivalents(base: &str) -> HashSet<String> {
    base.lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                return None;
            }
            Some(
                trimmed
                    .strip_prefix('❯')
                    .unwrap_or(trimmed)
                    .trim()
                    .to_string(),
            )
        })
        .collect()
}

fn inserted_delta_hunks(base: &str, ours: &str) -> Vec<Vec<String>> {
    let base_prefix_equivalents = base_prompt_prefix_equivalents(base);
    let base_lines = base
        .lines()
        .filter_map(containment_line)
        .collect::<HashSet<_>>();
    let diff = similar::TextDiff::from_lines(base, ours);
    let mut hunks = Vec::<Vec<String>>::new();
    let mut current = Vec::<String>::new();

    for change in diff.iter_all_changes() {
        match change.tag() {
            similar::ChangeTag::Insert => {
                let line = change.to_string();
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if base_lines.contains(trimmed) {
                    continue;
                }
                if let Some(unprefixed) = trimmed.strip_prefix('❯') {
                    let unprefixed = unprefixed.trim();
                    if base_prefix_equivalents.contains(unprefixed) {
                        continue;
                    }
                }
                current.push(trimmed.to_string());
            }
            similar::ChangeTag::Delete | similar::ChangeTag::Equal => {
                if !current.is_empty() {
                    hunks.push(std::mem::take(&mut current));
                }
            }
        }
    }
    if !current.is_empty() {
        hunks.push(current);
    }

    hunks
        .into_iter()
        .filter(|hunk| response_delta_hunk_is_actionable(hunk))
        .collect()
}

fn response_delta_hunk_is_actionable(hunk: &[String]) -> bool {
    hunk.iter().any(|line| {
        line.starts_with("### Re:")
            || line.starts_with("## Assistant")
            || line.starts_with("## User")
    }) || hunk.len() >= 2
}

fn contains_contiguous_hunk(haystack: &[String], needle: &[String]) -> bool {
    if needle.is_empty() || needle.len() > haystack.len() {
        return false;
    }
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

/// Detect whether the current document already contains the response delta.
///
/// On delivery-receipt timeout, CP delivery may have succeeded while
/// confirmation did not arrive in time. If the editor applied the patches, the
/// exchange component in `content_current` already contains the response delta
/// from `base -> content_ours`; applying it again would duplicate the response.
///
/// Detection computes normalized insertion hunks from `base -> content_ours` in
/// `agent:exchange`, ignores boundary/comment churn and prompt-prefix-only
/// normalization lines, and requires each actionable response hunk to appear
/// contiguously in `content_current`.
pub fn response_already_in_current(base: &str, content_ours: &str, content_current: &str) -> bool {
    let base_comps = element::parse(base).unwrap_or_default();
    let ours_comps = element::parse(content_ours).unwrap_or_default();
    let current_comps = element::parse(content_current).unwrap_or_default();

    let base_exc = base_comps
        .iter()
        .find(|component| component.name == "exchange");
    let ours_exc = ours_comps
        .iter()
        .find(|component| component.name == "exchange");
    let current_exc = current_comps
        .iter()
        .find(|component| component.name == "exchange");

    let (Some(base_e), Some(ours_e), Some(current_e)) = (base_exc, ours_exc, current_exc) else {
        return false;
    };

    let base_content = normalize_component_content_for_delta(base_e.content(base));
    let ours_content = normalize_component_content_for_delta(ours_e.content(content_ours));
    let current_content = normalize_component_content_for_delta(current_e.content(content_current));

    if ours_content.trim() == base_content.trim() {
        return false;
    }

    let response_hunks = inserted_delta_hunks(&base_content, &ours_content);
    if response_hunks.is_empty() {
        return false;
    }

    let current_lines = current_content
        .lines()
        .filter_map(containment_line)
        .collect::<Vec<_>>();
    response_hunks
        .iter()
        .all(|hunk| contains_contiguous_hunk(&current_lines, hunk))
}

/// The `### Re:` response heading lines present in the agent's `candidate`
/// exchange component but absent from `base`.
pub fn new_agent_response_headings(base: &str, candidate: &str) -> Vec<String> {
    let base_ex = exchange_component_text(base);
    let candidate_ex = exchange_component_text(candidate);
    let base_headings: HashSet<&str> = base_ex
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with("### Re:"))
        .collect();
    candidate_ex
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with("### Re:"))
        .filter(|line| !base_headings.contains(line))
        .map(str::to_string)
        .collect()
}

/// Return true when visible-write content already contains `target`'s latest exchange
/// response block.
fn visible_write_contains_latest_response(visible_write_content: &str, target: &str) -> bool {
    let Some(response) = latest_exchange_response_block(target) else {
        return true;
    };
    response_materialized_in_content(&response, visible_write_content)
}

/// Operator-edit-tolerant convergence predicate for the `live_prompt_drift`
/// closeout path (`#adoc-live-prompt-drift-operator-edit`).
///
/// Returns true when `target` — the reconciled snapshot about to be adopted —
/// already presents every `### Re:` response heading the agent authored this
/// cycle (`base` → `candidate`) with a non-empty body. That means the response
/// converged into the operator-visible document even though the operator may
/// have edited the body before the write landed, so the editor already shows
/// the response and NO redelivery/repair is required — closeout must not wedge.
///
/// This is the reconcile-aware counterpart to
/// [`visible_write_contains_latest_response`], which requires the agent's *exact*
/// response bytes and therefore misreads any operator body-edit as
/// "response missing", forcing a needless editor redelivery that cannot prove
/// against a lagging disk (the observed live_prompt_drift wedge). When the cycle
/// authored no new `### Re:` heading, it falls back to the exact materialization
/// check so non-heading turns keep their prior proof semantics unchanged.
pub fn response_converged_in_visible_target(base: &str, candidate: &str, target: &str) -> bool {
    let headings = new_agent_response_headings(base, candidate);
    if headings.is_empty() {
        return visible_write_contains_latest_response(candidate, target);
    }
    let target_exchange = exchange_component_text(target);
    headings
        .iter()
        .all(|heading| response_heading_has_body(&target_exchange, heading))
}

/// One decision step of the bounded reconcile-before-accept loop (Phase 2,
/// `#adoc-live-prompt-drift-operator-edit`). The realtime model owns the decision;
/// the caller owns the IO (reading the operator live buffer and settling between
/// rounds).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OperatorReconcileStep {
    /// The operator buffer is stable (unchanged since the previous read) and still
    /// presents the response — adopt this content as the reconciled snapshot.
    Accept(String),
    /// The operator is still editing (buffer changed since the previous read) —
    /// keep looping until it settles or the caller's bound is hit.
    Continue,
    /// The stable canonical buffer is still exactly the pre-write cut, so it
    /// has not ingested the acknowledged editor patch yet. This is lag, not
    /// evidence that a newer operator buffer dropped the response.
    CanonicalPending,
    /// The settled buffer no longer carries the response — fail closed; the
    /// existing point-in-time proof stays authoritative rather than committing a
    /// buffer that dropped the agent's turn.
    FailClosed,
}

/// Decide one reconcile step. Given the proven response `reference` and two
/// consecutive operator live-buffer reads (`prev`, `curr`): an unchanged buffer
/// (`curr == prev`) that still presents the response is accepted; an unchanged
/// buffer still equal to the pre-write cut is pending canonical catch-up; an
/// unchanged newer buffer that dropped the response fails closed; a changed
/// buffer means the operator is still editing, so continue the loop.
pub fn operator_reconcile_step(
    reference: &str,
    pre_write: Option<&str>,
    prev: Option<&str>,
    curr: &str,
) -> OperatorReconcileStep {
    if prev != Some(curr) {
        return OperatorReconcileStep::Continue;
    }
    if buffer_presents_reference_response(reference, curr) {
        OperatorReconcileStep::Accept(curr.to_string())
    } else if pre_write == Some(curr) && curr != reference {
        OperatorReconcileStep::CanonicalPending
    } else {
        OperatorReconcileStep::FailClosed
    }
}

/// True when `buffer` still presents the latest `### Re:` response block found in
/// `reference` — matched by heading with a non-empty body — even if the operator
/// edited the body. `reference` is the proven visible-write content (which carries
/// the response); `buffer` is a *newer* operator live buffer that has moved ahead
/// of it. Used to reconcile a stale lazily-visible disk write FORWARD to the
/// operator's newer buffer instead of wedging on a `stale_source_buffer` mismatch
/// (`#adoc-live-prompt-drift-operator-edit`). When `reference` carries no response
/// block there is nothing to preserve, so it returns true.
pub fn buffer_presents_reference_response(reference: &str, buffer: &str) -> bool {
    let Some(response) = latest_exchange_response_block(reference) else {
        return true;
    };
    match first_response_heading(&response) {
        Some(heading) => response_heading_has_body(&exchange_component_text(buffer), &heading),
        None => visible_write_contains_latest_response(reference, buffer),
    }
}

/// Strong settlement proof for a repair target: unlike
/// [`buffer_presents_reference_response`], a reference without a response does
/// not prove lineage. Replay repair may accept a newer editor cut only when the
/// repaired response is demonstrably still present in that cut.
pub fn buffer_proves_reference_response(reference: &str, buffer: &str) -> bool {
    latest_exchange_response_block(reference).is_some()
        && buffer_presents_reference_response(reference, buffer)
}

/// True when `exchange` contains `heading` on its own trimmed line followed by
/// at least one non-empty content line before the next `### Re:` heading,
/// `<!-- agent:boundary:` marker, or the end of the component — i.e. the
/// response body was kept (possibly operator-edited), not emptied. An emptied or
/// missing body returns false so the fail-closed repair path still runs for that
/// degenerate case.
fn response_heading_has_body(exchange: &str, heading: &str) -> bool {
    let mut lines = exchange.lines();
    while let Some(line) = lines.next() {
        if line.trim() != heading {
            continue;
        }
        for body in lines.by_ref() {
            let trimmed = body.trim();
            if trimmed.starts_with("### Re:") || trimmed.starts_with("<!-- agent:boundary:") {
                return false;
            }
            if !trimmed.is_empty() {
                return true;
            }
        }
        return false;
    }
    false
}

fn latest_exchange_response_block(content: &str) -> Option<String> {
    let exchange = exchange_content(content);
    let lines = exchange
        .split_inclusive('\n')
        .scan(0usize, |offset, text| {
            let start = *offset;
            *offset += text.len();
            Some((start, text))
        })
        .collect::<Vec<_>>();
    let start = lines
        .iter()
        .rposition(|(_, line)| line.trim_start().starts_with("### Re:"))?;
    let end = lines
        .iter()
        .enumerate()
        .skip(start + 1)
        .find_map(|(idx, (_, line))| {
            (line.trim_start().starts_with("### Re:")
                || line.trim_start().starts_with("<!-- agent:boundary:"))
            .then_some(idx)
        })
        .unwrap_or(lines.len());
    let block_start = lines[start].0;
    let block_end = lines
        .get(end)
        .map(|(offset, _)| *offset)
        .unwrap_or(exchange.len());
    Some(exchange[block_start..block_end].to_string())
}

fn exchange_content(content: &str) -> &str {
    element::parse(content)
        .ok()
        .and_then(|components| {
            components
                .into_iter()
                .find(|component| component.name == "exchange")
        })
        .map(|component| component.content(content))
        .unwrap_or(content)
}

pub fn first_response_heading(response: &str) -> Option<String> {
    response
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("### Re:"))
        .map(str::to_string)
}

/// True when a rejected editor state can be repaired by applying only exchange
/// prompt-prefix normalization to the targeted lines.
pub fn normalization_repair_candidate_matches(
    expected_bad_state: &str,
    repaired_content: &str,
    normalize_prefix_lines: &[String],
) -> bool {
    if normalize_prefix_lines.is_empty() {
        return false;
    }
    let normalized =
        normalize_exchange_prefixes_for_targets(expected_bad_state, normalize_prefix_lines);
    strip_boundary_for_dedup(&normalized) == strip_boundary_for_dedup(repaired_content)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FullContentSourceProof {
    pub expected_content_hash: String,
    pub expected_content_len: usize,
}

impl FullContentSourceProof {
    pub fn from_content(content: &str) -> Self {
        Self {
            expected_content_hash: content_hash(content),
            expected_content_len: content.len(),
        }
    }

    pub fn matches_current(&self, current_content: &str) -> bool {
        current_content.len() == self.expected_content_len
            && content_hash(current_content) == self.expected_content_hash
    }
}

pub fn full_content_source_proof(before_content: Option<&str>) -> Option<FullContentSourceProof> {
    before_content.map(FullContentSourceProof::from_content)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnapshotPersistMode {
    FinalContent,
    ContentOurs,
}

pub fn snapshot_persist_mode(
    baseline: Option<&str>,
    content_ours: &str,
    final_content: &str,
) -> SnapshotPersistMode {
    if baseline.is_none() {
        return SnapshotPersistMode::FinalContent;
    }

    let ours_norm = strip_boundary_markers(content_ours);
    let final_norm = strip_boundary_markers(final_content);
    if ours_norm == final_norm {
        return SnapshotPersistMode::FinalContent;
    }

    if crate::baseline_comparison::detect_bypassed_response_write_between(&ours_norm, &final_norm)
        .is_some()
    {
        return SnapshotPersistMode::FinalContent;
    }

    let ours_prompt_norm = agent_doc_diff::strip_comments(&ours_norm);
    let final_prompt_norm = agent_doc_diff::strip_comments(&final_norm);
    let Some(diff_text) =
        agent_doc_diff::unified_diff_from_contents(&ours_prompt_norm, &final_prompt_norm)
    else {
        return SnapshotPersistMode::FinalContent;
    };
    let has_prompt_bearing_user_drift = agent_doc_diff::classify_prompt_bearing_changes(&diff_text)
        .iter()
        .any(|change| {
            matches!(
                change.kind,
                agent_doc_diff::PromptBearingChangeKind::PromptTarget
                    | agent_doc_diff::PromptBearingChangeKind::ContentEdit
            )
        });

    if has_prompt_bearing_user_drift {
        SnapshotPersistMode::ContentOurs
    } else {
        SnapshotPersistMode::FinalContent
    }
}

pub fn snapshot_persist_mode_with_current(
    baseline: Option<&str>,
    base: &str,
    content_current: &str,
    content_ours: &str,
    final_content: &str,
) -> SnapshotPersistMode {
    if baseline.is_some()
        && post_exchange_ordinary_comment_carry_forward_drift(content_ours, content_current)
    {
        return SnapshotPersistMode::ContentOurs;
    }

    if baseline.is_some()
        && strip_boundary_markers(base) != strip_boundary_markers(content_current)
        && (has_prompt_bearing_user_drift(base, content_current)
            || non_exchange_drift_carries_directive(base, content_current))
    {
        return SnapshotPersistMode::ContentOurs;
    }

    snapshot_persist_mode(baseline, content_ours, final_content)
}

pub fn snapshot_content_to_persist<'a>(
    mode: SnapshotPersistMode,
    content_ours: &'a str,
    final_content: &'a str,
) -> &'a str {
    match mode {
        SnapshotPersistMode::FinalContent => final_content,
        SnapshotPersistMode::ContentOurs => content_ours,
    }
}

fn non_exchange_drift_carries_directive(base: &str, current: &str) -> bool {
    let base_norm = strip_boundary_markers(base);
    let current_norm = strip_boundary_markers(current);
    if base_norm == current_norm {
        return false;
    }
    if !outside_component_content_changed(&base_norm, &current_norm, "exchange") {
        return false;
    }
    added_nonblank_lines(&base_norm, &current_norm)
        .iter()
        .any(|line| line_is_carry_forward_signal(line))
}

fn outside_component_content_changed(left: &str, right: &str, component_name: &str) -> bool {
    let left_component = match agent_doc_element::element::parse(left) {
        Ok(components) => components.into_iter().find(|c| c.name == component_name),
        Err(_) => return left != right,
    };
    let right_component = match agent_doc_element::element::parse(right) {
        Ok(components) => components.into_iter().find(|c| c.name == component_name),
        Err(_) => return left != right,
    };

    let Some(left_component) = left_component else {
        return left != right;
    };
    let Some(right_component) = right_component else {
        return true;
    };

    left[..left_component.open_end] != right[..right_component.open_end]
        || left[left_component.close_start..] != right[right_component.close_start..]
}

fn has_prompt_bearing_user_drift(base: &str, current: &str) -> bool {
    !prompt_bearing_user_changes_between(base, current).is_empty()
}

pub fn prompt_bearing_user_changes_between(
    base: &str,
    current: &str,
) -> Vec<agent_doc_diff::PromptBearingChange> {
    let base_norm = strip_boundary_markers(base);
    let current_norm = strip_boundary_markers(current);
    let base_prompt_norm = agent_doc_diff::strip_comments(&base_norm);
    let current_prompt_norm = agent_doc_diff::strip_comments(&current_norm);
    let Some(diff_text) =
        agent_doc_diff::unified_diff_from_contents(&base_prompt_norm, &current_prompt_norm)
    else {
        return Vec::new();
    };
    let mut changes: Vec<_> = agent_doc_diff::classify_prompt_bearing_changes(&diff_text)
        .into_iter()
        .filter(|change| {
            matches!(
                change.kind,
                agent_doc_diff::PromptBearingChangeKind::PromptTarget
                    | agent_doc_diff::PromptBearingChangeKind::ContentEdit
            )
        })
        .collect();
    if diff_text.lines().any(|line| {
        let Some(added) = line.strip_prefix('+') else {
            return false;
        };
        if line.starts_with("+++") {
            return false;
        }
        let trimmed = added.trim();
        trimmed.starts_with('❯') || text_line_looks_like_prompt_target(trimmed)
    }) {
        for line in diff_text.lines() {
            let Some(added) = line.strip_prefix('+') else {
                continue;
            };
            if line.starts_with("+++") {
                continue;
            }
            let trimmed = added.trim();
            if trimmed.starts_with('❯') || text_line_looks_like_prompt_target(trimmed) {
                let text = trimmed
                    .strip_prefix('❯')
                    .unwrap_or(trimmed)
                    .trim()
                    .to_string();
                if !changes.iter().any(|change| {
                    change.kind == agent_doc_diff::PromptBearingChangeKind::PromptTarget
                        && change.text.trim() == text
                }) {
                    changes.push(agent_doc_diff::PromptBearingChange {
                        kind: agent_doc_diff::PromptBearingChangeKind::PromptTarget,
                        text,
                    });
                }
            }
        }
    }
    changes
}

fn prompt_bearing_change_owned_by_content_ours(
    change: &agent_doc_diff::PromptBearingChange,
    owned_changes: &[agent_doc_diff::PromptBearingChange],
) -> bool {
    let text = normalized_prompt_line(&change.text);
    owned_changes
        .iter()
        .any(|owned| owned.kind == change.kind && normalized_prompt_line(&owned.text) == text)
}

pub fn ipc_snapshot_would_absorb_live_prompt_drift_after_preflight(
    baseline: &str,
    snapshot_candidate: &str,
    content_ours: &str,
) -> bool {
    let baseline_norm = strip_legacy_queue_active_frontmatter(&strip_boundary_markers(baseline));
    let candidate_norm =
        strip_legacy_queue_active_frontmatter(&strip_boundary_markers(snapshot_candidate));
    let ours_norm = strip_legacy_queue_active_frontmatter(&strip_boundary_markers(content_ours));
    if outside_component_content_changed(&baseline_norm, &candidate_norm, "exchange")
        && outside_component_content_changed(&ours_norm, &candidate_norm, "exchange")
    {
        return true;
    }
    if candidate_has_unowned_prompt_target_line(&candidate_norm, &ours_norm) {
        return true;
    }
    if content_ours_drops_operator_text(&baseline_norm, &candidate_norm, &ours_norm) {
        return true;
    }

    let candidate_changes = prompt_bearing_user_changes_between(&baseline_norm, &candidate_norm);
    if candidate_changes.is_empty() {
        return false;
    }
    let owned_changes = prompt_bearing_user_changes_between(&baseline_norm, &ours_norm);
    candidate_changes
        .iter()
        .any(|change| !prompt_bearing_change_owned_by_content_ours(change, &owned_changes))
}

fn candidate_has_unowned_prompt_target_line(candidate: &str, content_ours: &str) -> bool {
    let owned = prompt_target_line_set(content_ours);
    prompt_target_line_set(candidate)
        .into_iter()
        .any(|line| !owned.contains(&line))
}

fn prompt_target_line_set(doc: &str) -> HashSet<String> {
    exchange_component_or_document_text(doc)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .filter(|line| line.starts_with('❯') || text_line_looks_like_prompt_target(line))
        .map(normalized_prompt_line)
        .collect()
}

fn exchange_component_or_document_text(doc: &str) -> String {
    let exchange = exchange_component_text(doc);
    if exchange.is_empty() {
        doc.to_string()
    } else {
        exchange
    }
}

fn added_nonblank_lines(baseline: &str, candidate: &str) -> Vec<String> {
    let base: HashSet<&str> = baseline
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    candidate
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !base.contains(line))
        .map(|line| line.to_string())
        .collect()
}

pub fn response_target_disjoint_from_user_edit(
    baseline: &str,
    content_ours: &str,
    candidate: &str,
    merge_contents: impl FnOnce(&str, &str, &str) -> Option<String>,
) -> bool {
    if strip_boundary_markers(candidate) == strip_boundary_markers(content_ours) {
        return false;
    }
    let user_added = added_nonblank_lines(baseline, candidate);
    if user_added.is_empty() {
        return false;
    }
    if !queue_prompt_deletions_between(baseline, candidate).is_empty() {
        return false;
    }

    let baseline_ex = exchange_component_text(baseline);
    let candidate_ex = exchange_component_text(candidate);
    let ours_ex = exchange_component_text(content_ours);
    let response_ex_added: HashSet<String> = added_nonblank_lines(&baseline_ex, &ours_ex)
        .into_iter()
        .collect();
    let user_ex_added = added_nonblank_lines(&baseline_ex, &candidate_ex)
        .into_iter()
        .any(|line| !response_ex_added.contains(&line));
    if user_ex_added {
        return false;
    }

    let response_added_set: HashSet<String> = added_nonblank_lines(baseline, content_ours)
        .into_iter()
        .collect();
    let user_carries_directive = user_added
        .iter()
        .filter(|line| !response_added_set.contains(*line))
        .any(|line| line_is_carry_forward_signal(line));
    if user_carries_directive {
        return false;
    }

    let Some(merged) = merge_contents(baseline, content_ours, candidate) else {
        return false;
    };
    // `#editorauth4`: only marks the merge ADDED are a conflict; the inputs may
    // quote the notation (session documents about conflicts do).
    if agent_doc_merge::conflict_render::introduces_conflicts(
        &merged,
        &[baseline, content_ours, candidate],
    ) {
        return false;
    }
    let merged_lines: HashSet<&str> = merged
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    let response_added = added_nonblank_lines(baseline, content_ours);
    response_added
        .iter()
        .all(|line| merged_lines.contains(line.as_str()))
        && user_added
            .iter()
            .all(|line| merged_lines.contains(line.as_str()))
}

pub fn exchange_component_text(doc: &str) -> String {
    let Ok(components) = agent_doc_element::element::parse(doc) else {
        return String::new();
    };
    components
        .iter()
        .find(|component| component.name == "exchange")
        .map(|component| component.content(doc).to_string())
        .unwrap_or_default()
}

pub fn dropped_prompt_lines_after_content_ours(
    baseline: &str,
    candidate: &str,
    content_ours: &str,
) -> Vec<String> {
    let baseline_ex = exchange_component_text(baseline);
    let candidate_ex = exchange_component_text(candidate);
    let content_ours_ex = exchange_component_text(content_ours);

    let candidate_changes = prompt_bearing_user_changes_between(&baseline_ex, &candidate_ex);
    if candidate_changes.is_empty() {
        return Vec::new();
    }
    let owned_changes = prompt_bearing_user_changes_between(&baseline_ex, &content_ours_ex);
    candidate_changes
        .into_iter()
        .filter(|change| change.kind == agent_doc_diff::PromptBearingChangeKind::PromptTarget)
        .filter(|change| !prompt_bearing_change_owned_by_content_ours(change, &owned_changes))
        .map(|change| change.text.trim().to_string())
        .filter(|text| !text.is_empty() && !text.contains('\n'))
        .collect()
}

/// True when persisting `content_ours` over `candidate` (the live/final buffer)
/// would drop operator-authored exchange text present in `candidate` but absent
/// from `content_ours` — covering both new prompts (`PromptTarget`) and edits to
/// existing operator text (`ContentEdit`).
///
/// This is the trigger for a durable cold recovery projection so concurrent operator
/// text is never silently lost when the operator-wins merge selects the agent
/// candidate (`#qftlossdelta`): broader than
/// [`dropped_prompt_lines_after_content_ours`], which only enumerates single-line
/// prompt targets for display.
pub fn content_ours_drops_operator_text(
    baseline: &str,
    candidate: &str,
    content_ours: &str,
) -> bool {
    let baseline_ex = exchange_component_text(baseline);
    let candidate_ex = exchange_component_text(candidate);
    let content_ours_ex = exchange_component_text(content_ours);

    let candidate_changes = prompt_bearing_user_changes_between(&baseline_ex, &candidate_ex);
    if candidate_changes.is_empty() {
        return false;
    }
    let owned_changes = prompt_bearing_user_changes_between(&baseline_ex, &content_ours_ex);
    candidate_changes
        .into_iter()
        .filter(|change| {
            matches!(
                change.kind,
                agent_doc_diff::PromptBearingChangeKind::PromptTarget
                    | agent_doc_diff::PromptBearingChangeKind::ContentEdit
            )
        })
        .any(|change| !prompt_bearing_change_owned_by_content_ours(&change, &owned_changes))
}

/// Build the committed-snapshot content when the merge would otherwise choose
/// `content_ours` (deeper root cause A). `final_content` is the full union already
/// written to disk (agent response + operator edits + any concurrently-typed
/// prompt). Returns that union with only the **carry-forward** prompt lines
/// stripped — the concurrently-typed operator prompts that must stay UNCOMMITTED
/// for the next cycle (`#fintol/#pcwc`). The result keeps every operator *edit*
/// (so nothing is lost, `#qftlossdelta`) while still excluding the new prompt (so
/// it carries forward). When no carry-forward prompt exists this is `final_content`
/// verbatim.
///
/// Precise line stripping (normalized prompt identity) rather than a re-merge:
/// `final_content` is already the correct union, so we only subtract the exact
/// carry-forward prompt lines instead of risking conflict markers from a fresh
/// 3-way merge of the committed authority.
pub fn committed_snapshot_union_excluding_carry_forward(
    base: &str,
    content_ours: &str,
    content_current: &str,
    final_content: &str,
) -> String {
    let carry_forward =
        dropped_prompt_lines_after_content_ours(base, content_current, content_ours);
    let snapshot = strip_prompt_lines(final_content, &carry_forward);
    if post_exchange_ordinary_comment_carry_forward_drift(content_ours, content_current) {
        restore_post_exchange_gap_from_content_ours(content_ours, &snapshot).unwrap_or(snapshot)
    } else {
        snapshot
    }
}

fn post_exchange_ordinary_comment_carry_forward_drift(
    content_ours: &str,
    content_current: &str,
) -> bool {
    let ours = agent_doc_diff::post_exchange_ordinary_html_comments(content_ours);
    let current = agent_doc_diff::post_exchange_ordinary_html_comments(content_current);
    if current.len() > ours.len() {
        return true;
    }
    current
        .iter()
        .zip(ours.iter())
        .any(|(current, ours)| current != ours && ordinary_comment_carries_prompt_work(current))
}

fn ordinary_comment_carries_prompt_work(comment: &str) -> bool {
    !agent_doc_diff::post_exchange_comment_directive_signals(comment).is_empty()
        || comment.lines().any(|line| {
            let trimmed = line.trim().trim_start_matches('❯').trim();
            !trimmed.is_empty()
                && (text_line_looks_like_prompt_target(trimmed)
                    || starts_with_prompt_preset_reference(trimmed))
        })
}

fn post_exchange_gap_range(doc: &str) -> Option<std::ops::Range<usize>> {
    let components = element::parse(doc).ok()?;
    let exchange = components
        .iter()
        .filter(|component| component.name == "exchange")
        .max_by_key(|component| component.close_end)?;
    let start = exchange.close_end;
    let end = components
        .iter()
        .filter(|component| component.open_start >= start)
        .map(|component| component.open_start)
        .min()
        .unwrap_or(doc.len());
    Some(start..end)
}

fn restore_post_exchange_gap_from_content_ours(
    content_ours: &str,
    snapshot: &str,
) -> Option<String> {
    let ours_gap = post_exchange_gap_range(content_ours)?;
    let snapshot_gap = post_exchange_gap_range(snapshot)?;
    let mut restored = String::with_capacity(snapshot.len() - snapshot_gap.len() + ours_gap.len());
    restored.push_str(&snapshot[..snapshot_gap.start]);
    restored.push_str(&content_ours[ours_gap]);
    restored.push_str(&snapshot[snapshot_gap.end..]);
    Some(restored)
}

/// Remove lines from `content` whose normalized prompt identity matches one of
/// `prompt_lines`. Preserves the trailing-newline shape of `content`.
fn strip_prompt_lines(content: &str, prompt_lines: &[String]) -> String {
    if prompt_lines.is_empty() {
        return content.to_string();
    }
    let strip: std::collections::HashSet<String> = prompt_lines
        .iter()
        .map(|line| normalized_prompt_line(line))
        .filter(|line| !line.is_empty())
        .collect();
    if strip.is_empty() {
        return content.to_string();
    }
    let mut out = content
        .lines()
        .filter(|line| !strip.contains(&normalized_prompt_line(line)))
        .collect::<Vec<_>>()
        .join("\n");
    if content.ends_with('\n') {
        out.push('\n');
    }
    out
}

fn normalized_prompt_line(line: &str) -> String {
    line.trim()
        .strip_prefix('❯')
        .unwrap_or_else(|| line.trim())
        .trim()
        .to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FullContentVisibleReplacementDecision {
    Apply,
    RejectStaleSourceBuffer,
}

impl FullContentVisibleReplacementDecision {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Apply => "apply",
            Self::RejectStaleSourceBuffer => "reject_stale_source_buffer",
        }
    }
}

pub fn decide_full_content_visible_replacement(
    current_content: &str,
    proof: Option<&FullContentSourceProof>,
) -> FullContentVisibleReplacementDecision {
    match proof {
        Some(proof) if !proof.matches_current(current_content) => {
            FullContentVisibleReplacementDecision::RejectStaleSourceBuffer
        }
        _ => FullContentVisibleReplacementDecision::Apply,
    }
}

pub fn full_content_visible_replacement_event(
    decision: FullContentVisibleReplacementDecision,
    source: &str,
) -> FlowEvent {
    let outcome = match decision {
        FullContentVisibleReplacementDecision::Apply => FlowOutcome::Completed,
        FullContentVisibleReplacementDecision::RejectStaleSourceBuffer => FlowOutcome::Blocked,
    };
    FlowEvent::new(
        FlowName::DocumentMutation,
        FlowStage::PreWriteGuard,
        outcome,
    )
    .with_reason(format!(
        "full_content_source_buffer_{}:{source}",
        decision.as_str()
    ))
}

#[cfg(test)]
mod write_flow_event_tests {
    use super::*;

    #[test]
    fn visible_write_guard_defers_when_typing_never_settles() {
        let decision = VisibleWriteDecision::DeferActiveTyping;
        let event = visible_write_guard_event(decision, "socket_ipc");

        assert_eq!(decision, VisibleWriteDecision::DeferActiveTyping);
        assert_eq!(event.flow, FlowName::DocumentMutation);
        assert_eq!(event.stage, FlowStage::PreWriteGuard);
        assert_eq!(event.outcome, FlowOutcome::Blocked);
        assert_eq!(
            event.reason.as_deref(),
            Some("visible_write_typing_defer_active_typing:socket_ipc")
        );
    }

    #[test]
    fn visible_write_guard_allows_idle_writes() {
        let decision = VisibleWriteDecision::Apply;
        let event = visible_write_guard_event(decision, "socket_ipc");

        assert_eq!(decision, VisibleWriteDecision::Apply);
        assert_eq!(event.outcome, FlowOutcome::Completed);
    }

    #[test]
    fn full_content_visible_replacement_blocks_stale_source_buffer() {
        let decision = FullContentVisibleReplacementDecision::RejectStaleSourceBuffer;
        let event = full_content_visible_replacement_event(decision, "compact_exchange");

        assert_eq!(
            decision,
            FullContentVisibleReplacementDecision::RejectStaleSourceBuffer
        );
        assert_eq!(event.flow, FlowName::DocumentMutation);
        assert_eq!(event.stage, FlowStage::PreWriteGuard);
        assert_eq!(event.outcome, FlowOutcome::Blocked);
        assert_eq!(
            event.reason.as_deref(),
            Some("full_content_source_buffer_reject_stale_source_buffer:compact_exchange")
        );
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FullContentScopeRejection {
    TemplateFrontmatter,
    AgentComponentMarkers,
}

impl FullContentScopeRejection {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TemplateFrontmatter => "template_frontmatter",
            Self::AgentComponentMarkers => "agent_component_markers",
        }
    }
}

fn frontmatter_mode_is_explicit_template(mode: &str) -> bool {
    matches!(
        mode.trim().to_ascii_lowercase().as_str(),
        "template" | "stream"
    )
}

fn content_declares_template_frontmatter(content: &str) -> bool {
    agent_doc_frontmatter::frontmatter::parse(content)
        .ok()
        .is_some_and(|(fm, _)| {
            fm.format == Some(agent_doc_frontmatter::frontmatter::AgentDocFormat::Template)
                || fm
                    .mode
                    .as_deref()
                    .is_some_and(frontmatter_mode_is_explicit_template)
        })
}

fn content_has_agent_components(content: &str) -> bool {
    agent_doc_element::element::parse(content)
        .ok()
        .is_some_and(|components| !components.is_empty())
}

pub fn full_content_scope_rejection_reason(
    contents: &[Option<&str>],
) -> Option<FullContentScopeRejection> {
    for content in contents.iter().flatten() {
        if content_declares_template_frontmatter(content) {
            return Some(FullContentScopeRejection::TemplateFrontmatter);
        }
        if content_has_agent_components(content) {
            return Some(FullContentScopeRejection::AgentComponentMarkers);
        }
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WholeBufferDelivery {
    FullContentEditorIpc,
    VisibleWriteDiskWriteThrough,
    EditorRepairRedelivery,
    CloseoutCheckpoint,
}

impl WholeBufferDelivery {
    const fn requires_source_buffer_match(self) -> bool {
        matches!(
            self,
            Self::FullContentEditorIpc
                | Self::VisibleWriteDiskWriteThrough
                | Self::EditorRepairRedelivery
                | Self::CloseoutCheckpoint
        )
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FullContentEditorIpc => "full_content_editor_ipc",
            Self::VisibleWriteDiskWriteThrough => "visible_write_disk_write_through",
            Self::EditorRepairRedelivery => "editor_repair_redelivery",
            Self::CloseoutCheckpoint => "closeout_checkpoint",
        }
    }
}

/// Provenance allowed to select a whole-document value.
///
/// File reads, snapshots, and `content_ours` are deliberately absent: they are
/// audit evidence, not live document authority. Only the current
/// reliable-sync/CRDT operator buffer can authorize a whole-buffer effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WholeBufferAuthority {
    ReliableSyncOperatorText,
    None,
}

impl WholeBufferAuthority {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ReliableSyncOperatorText => "reliable_sync_operator_text",
            Self::None => "none",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WholeBufferDeliveryAction {
    Apply,
    ObserveOnly,
    Reject,
}

impl WholeBufferDeliveryAction {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Apply => "apply",
            Self::ObserveOnly => "observe_only",
            Self::Reject => "reject",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WholeBufferAuthorityFacts {
    pub delivery: WholeBufferDelivery,
    pub authority: WholeBufferAuthority,
    pub source_buffer_matches: bool,
    pub scope_rejection: Option<FullContentScopeRejection>,
    pub enabled: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WholeBufferAuthorityDecision {
    pub action: WholeBufferDeliveryAction,
    pub reason: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WholeBufferAuthorityRule {
    delivery: WholeBufferDelivery,
    authority: WholeBufferAuthority,
    action: WholeBufferDeliveryAction,
    reason: &'static str,
}

const WHOLE_BUFFER_AUTHORITY_TABLE: &[WholeBufferAuthorityRule] = &[
    WholeBufferAuthorityRule {
        delivery: WholeBufferDelivery::FullContentEditorIpc,
        authority: WholeBufferAuthority::ReliableSyncOperatorText,
        action: WholeBufferDeliveryAction::Apply,
        reason: "operator_text_authority_source_buffer",
    },
    WholeBufferAuthorityRule {
        delivery: WholeBufferDelivery::VisibleWriteDiskWriteThrough,
        authority: WholeBufferAuthority::ReliableSyncOperatorText,
        action: WholeBufferDeliveryAction::Apply,
        reason: "operator_text_authority",
    },
    WholeBufferAuthorityRule {
        delivery: WholeBufferDelivery::EditorRepairRedelivery,
        authority: WholeBufferAuthority::ReliableSyncOperatorText,
        action: WholeBufferDeliveryAction::Apply,
        reason: "operator_text_authority_source_buffer",
    },
    WholeBufferAuthorityRule {
        delivery: WholeBufferDelivery::CloseoutCheckpoint,
        authority: WholeBufferAuthority::ReliableSyncOperatorText,
        action: WholeBufferDeliveryAction::Apply,
        reason: "reliable_sync_operator_text",
    },
];

pub fn decide_whole_buffer_delivery(
    facts: WholeBufferAuthorityFacts,
) -> WholeBufferAuthorityDecision {
    if let Some(scope_rejection) = facts.scope_rejection {
        return WholeBufferAuthorityDecision {
            action: WholeBufferDeliveryAction::Reject,
            reason: scope_rejection.as_str(),
        };
    }

    if facts.delivery.requires_source_buffer_match() && !facts.source_buffer_matches {
        return WholeBufferAuthorityDecision {
            action: WholeBufferDeliveryAction::Reject,
            reason: "stale_source_buffer",
        };
    }

    if facts.delivery == WholeBufferDelivery::FullContentEditorIpc && !facts.enabled {
        return WholeBufferAuthorityDecision {
            action: WholeBufferDeliveryAction::ObserveOnly,
            reason: "disabled_by_default",
        };
    }

    WHOLE_BUFFER_AUTHORITY_TABLE
        .iter()
        .find(|rule| rule.delivery == facts.delivery && rule.authority == facts.authority)
        .map(|rule| WholeBufferAuthorityDecision {
            action: rule.action,
            reason: rule.reason,
        })
        .unwrap_or(WholeBufferAuthorityDecision {
            action: WholeBufferDeliveryAction::Reject,
            reason: "missing_operator_text_authority",
        })
}

/// Decision for reconciling an editor buffer against disk when the plugin
/// reconnects its IPC listener.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconnectBufferDecision {
    /// Buffer already matches disk; nothing to do.
    InSync,
    /// Buffer equals a prior commit of the file and disk is clean HEAD; re-read
    /// disk into the buffer.
    RereadDisk,
    /// Buffer diverges from disk but is not a known prior commit; keep it.
    KeepBuffer,
}

impl ReconnectBufferDecision {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InSync => "in_sync",
            Self::RereadDisk => "reread_disk",
            Self::KeepBuffer => "keep_buffer",
        }
    }
}

/// Re-read disk only when the buffer is provably stale committed content.
pub fn decide_reconnect_buffer(
    buffer_matches_disk: bool,
    disk_is_committed_head: bool,
    buffer_matches_prior_commit: bool,
) -> ReconnectBufferDecision {
    if buffer_matches_disk {
        return ReconnectBufferDecision::InSync;
    }
    if disk_is_committed_head && buffer_matches_prior_commit {
        return ReconnectBufferDecision::RereadDisk;
    }
    ReconnectBufferDecision::KeepBuffer
}

/// Decision for a finalize/converge write when an editor-IPC socket may be
/// absent, controller-hosted, or backed by a live editor endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditorlessDiskFallbackDecision {
    /// A live editor endpoint is present or possible and delivery is unproven.
    FailClosed,
    /// No editor endpoint owns the document; a guarded direct disk write is
    /// allowed.
    DetachedDisk,
    /// Explicit operator force routes to controller-hosted disk write.
    ForceDiskNoEditor,
    /// A live editor endpoint is present and reachable; converge through it.
    ConvergeViaEditor,
}

impl EditorlessDiskFallbackDecision {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FailClosed => "fail_closed",
            Self::DetachedDisk => "detached_disk",
            Self::ForceDiskNoEditor => "force_disk_no_editor",
            Self::ConvergeViaEditor => "converge_via_editor",
        }
    }
}

pub fn decide_editorless_disk_fallback(
    socket_connectable: bool,
    editor_endpoint_proven: bool,
    consecutive_no_ack: usize,
    threshold: usize,
    force_disk_requested: bool,
) -> EditorlessDiskFallbackDecision {
    if force_disk_requested {
        return EditorlessDiskFallbackDecision::ForceDiskNoEditor;
    }
    if editor_endpoint_proven {
        return if consecutive_no_ack >= threshold && threshold > 0 {
            EditorlessDiskFallbackDecision::FailClosed
        } else {
            EditorlessDiskFallbackDecision::ConvergeViaEditor
        };
    }
    if !socket_connectable || (threshold > 0 && consecutive_no_ack >= threshold) {
        return EditorlessDiskFallbackDecision::DetachedDisk;
    }
    EditorlessDiskFallbackDecision::FailClosed
}

const AGENT_RESPONSE_COMPONENT: &str = "exchange";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AckMismatchRecovery {
    RevertUntrustedAckToCurrent,
    ReplayMissingAgentResponseToTarget,
}

fn blank_components_named(doc: &str, names: &[&str]) -> Option<String> {
    let comps = agent_doc_element::element::parse(doc).ok()?;
    let mut spans: Vec<(usize, usize)> = comps
        .iter()
        .filter(|c| names.contains(&c.name.as_str()))
        .map(|c| (c.open_end, c.close_start))
        .collect();
    spans.sort_by_key(|(start, _)| *start);
    let mut out = doc.to_string();
    for (start, end) in spans.into_iter().rev() {
        if start <= end
            && end <= out.len()
            && out.is_char_boundary(start)
            && out.is_char_boundary(end)
        {
            out.replace_range(start..end, "");
        }
    }
    Some(out)
}

fn missing_agent_response_block<'a>(target_body: &'a str, recovered_body: &str) -> Option<&'a str> {
    if target_body.len() <= recovered_body.len() {
        return None;
    }
    let missing = if let Some(missing) = target_body.strip_prefix(recovered_body) {
        missing
    } else if let Some(missing) = target_body.strip_suffix(recovered_body) {
        missing
    } else {
        let start = target_body.find(recovered_body)?;
        let end = start + recovered_body.len();
        let before = &target_body[..start];
        let after = &target_body[end..];
        if before.trim().is_empty() {
            after
        } else if after.trim().is_empty() {
            before
        } else {
            return None;
        }
    };
    let trimmed = missing.trim_start();
    if trimmed.starts_with("### Re:") || trimmed.contains("\n### Re:") {
        Some(missing)
    } else {
        None
    }
}

fn stale_queue_prompt_exchange_artifact(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.starts_with('>') || trimmed == "❯ >"
}

pub fn classify_socket_receipt_mismatch_recovery(
    target: &str,
    recovered: &str,
    normalize_transient_markers: impl Fn(&str) -> String,
) -> Option<AckMismatchRecovery> {
    let (Some(target_without_exchange), Some(recovered_without_exchange)) = (
        blank_components_named(target, &[AGENT_RESPONSE_COMPONENT]),
        blank_components_named(recovered, &[AGENT_RESPONSE_COMPONENT]),
    ) else {
        return None;
    };
    if normalize_transient_markers(&target_without_exchange)
        != normalize_transient_markers(&recovered_without_exchange)
    {
        return None;
    }

    let (Ok(target_comps), Ok(recovered_comps)) = (
        agent_doc_element::element::parse(target),
        agent_doc_element::element::parse(recovered),
    ) else {
        return None;
    };
    let target_exchange = target_comps
        .iter()
        .find(|c| c.name == AGENT_RESPONSE_COMPONENT);
    let recovered_exchange = recovered_comps
        .iter()
        .find(|c| c.name == AGENT_RESPONSE_COMPONENT);
    let (Some(target_exchange), Some(recovered_exchange)) = (target_exchange, recovered_exchange)
    else {
        return None;
    };
    let target_body = normalize_transient_markers(target_exchange.content(target));
    let recovered_body = normalize_transient_markers(recovered_exchange.content(recovered));
    if target_body == recovered_body {
        return None;
    }
    if recovered_body.len() < target_body.len()
        && missing_agent_response_block(&target_body, &recovered_body).is_some()
    {
        return Some(AckMismatchRecovery::ReplayMissingAgentResponseToTarget);
    }
    let target_lines: HashSet<&str> = target_body
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let recovered_lines: HashSet<&str> = recovered_body
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if !target_lines
        .iter()
        .all(|line| recovered_lines.contains(line))
    {
        return None;
    }
    let recovered_only: Vec<&str> = recovered_lines.difference(&target_lines).copied().collect();
    if !recovered_only.is_empty()
        && recovered_only
            .iter()
            .all(|line| stale_queue_prompt_exchange_artifact(line))
        && recovered_only
            .iter()
            .any(|line| line.trim().starts_with("> **Queue prompt:**"))
    {
        return Some(AckMismatchRecovery::RevertUntrustedAckToCurrent);
    }
    None
}

pub fn exchange_change_is_complete_response_block_trim(snapshot: &str, current: &str) -> bool {
    if snapshot == current {
        return false;
    }
    let blocks = exchange_response_block_ranges(snapshot);
    if blocks.is_empty() {
        return false;
    }

    let mut snapshot_pos = 0usize;
    let mut current_pos = 0usize;
    let mut removed = 0usize;
    for block in blocks {
        let prefix = &snapshot[snapshot_pos..block.start];
        if !current[current_pos..].starts_with(prefix) {
            return false;
        }
        current_pos += prefix.len();

        let block_text = &snapshot[block.clone()];
        if current[current_pos..].starts_with(block_text) {
            current_pos += block_text.len();
        } else {
            removed += 1;
        }
        snapshot_pos = block.end;
    }

    removed > 0 && current[current_pos..] == snapshot[snapshot_pos..]
}

pub fn exchange_change_is_safe_historical_reduction(snapshot: &str, current: &str) -> bool {
    exchange_change_is_complete_response_block_trim(snapshot, current)
        || exchange_change_is_compact_summary_replacement(snapshot, current)
}

pub fn exchange_change_is_compact_summary_replacement(snapshot: &str, current: &str) -> bool {
    if snapshot == current {
        return false;
    }
    let current_trimmed = current.trim_start();
    if !current_trimmed.starts_with("### Session Summary") {
        return false;
    }
    if !current.contains("*Compacted. Content archived to `")
        && !current.contains("Compacted content:")
    {
        return false;
    }

    let snapshot_headings = exchange_response_heading_lines(snapshot);
    if snapshot_headings.is_empty() {
        return false;
    }
    let current_headings = exchange_response_heading_lines(current);
    if current_headings
        .iter()
        .any(|heading| !snapshot_headings.contains(heading))
    {
        return false;
    }

    current_headings.len() < snapshot_headings.len()
}

pub fn exchange_response_heading_lines(exchange: &str) -> Vec<String> {
    exchange
        .lines()
        .filter(|line| is_exchange_response_heading(line))
        .map(|line| line.trim().to_string())
        .collect()
}

pub fn exchange_response_block_ranges(exchange: &str) -> Vec<std::ops::Range<usize>> {
    #[derive(Clone, Copy)]
    struct Line<'a> {
        start: usize,
        end: usize,
        text: &'a str,
    }

    let mut lines = Vec::new();
    let mut offset = 0usize;
    for line in exchange.split_inclusive('\n') {
        let end = offset + line.len();
        lines.push(Line {
            start: offset,
            end,
            text: line,
        });
        offset = end;
    }
    if offset < exchange.len() {
        lines.push(Line {
            start: offset,
            end: exchange.len(),
            text: &exchange[offset..],
        });
    }

    let heading_indices: Vec<_> = lines
        .iter()
        .enumerate()
        .filter_map(|(idx, line)| is_exchange_response_heading(line.text).then_some(idx))
        .collect();
    let mut ranges = Vec::new();
    for (pos, &heading_idx) in heading_indices.iter().enumerate() {
        let mut end_idx = heading_indices.get(pos + 1).copied().unwrap_or(lines.len());
        for (idx, line) in lines.iter().enumerate().take(end_idx).skip(heading_idx + 1) {
            if is_exchange_boundary(line.text) {
                end_idx = idx;
                break;
            }
        }
        ranges.push(lines[heading_idx].start..lines[end_idx - 1].end);
    }
    ranges
}

fn is_exchange_response_heading(line: &str) -> bool {
    line.trim_start().starts_with("### Re:")
}

fn is_exchange_boundary(line: &str) -> bool {
    line.trim_start().starts_with("<!-- agent:boundary:")
}

/// `#exch-intermix`: realtime resolver for the `live_prompt_drift_after_preflight`
/// closeout wedge. After the IPC drift guard carries the agent response in the
/// snapshot candidate, the visible document may still be missing that response
/// while carrying newer operator-visible edits. Recovery must rebase only the
/// missing response block onto the current document; it must not adopt the
/// snapshot as a whole-document authority.
///
/// This returns true only when the current realtime document can preserve the
/// operator-visible state and accept the missing agent response as a delta. It
/// never authorizes wholesale snapshot adoption: queue/backlog/frontmatter and
/// other disjoint operator edits stay as they are in `file_content`, while only
/// the newest missing `### Re:` block from `snapshot` may be appended to
/// `agent:exchange`. A newly typed prompt stays before that response: the live
/// buffer is the authoritative operator cut, and the response is a distinct
/// append-only cell applied after that cut.
pub fn live_prompt_drift_auto_recovery_safe(
    snapshot: &str,
    file_content: &str,
    normalize_visible_recovery_compare: impl Fn(&str) -> String + Copy,
) -> bool {
    live_prompt_drift_recovery_target(snapshot, file_content, normalize_visible_recovery_compare)
        .is_some()
}

pub fn normalize_visible_recovery_compare(content: &str) -> String {
    agent_doc_document::transient_markers::normalize_transient_agent_doc_markers(
        &strip_boundary_for_dedup(content),
    )
}

pub fn live_prompt_drift_recovery_target(
    snapshot: &str,
    file_content: &str,
    normalize_visible_recovery_compare: impl Fn(&str) -> String + Copy,
) -> Option<String> {
    let response_block = latest_missing_snapshot_response_block(
        snapshot,
        file_content,
        normalize_visible_recovery_compare,
    )?;
    let components = agent_doc_element::element::parse(file_content).ok()?;
    let exchange = components
        .iter()
        .find(|component| component.name == AGENT_RESPONSE_COMPONENT)?;
    let mut exchange_body = exchange.content(file_content).to_string();
    agent_doc_template::response_materialization::push_materialization_segment(
        &mut exchange_body,
        &response_block,
    );
    let recovered = exchange.replace_content(file_content, &exchange_body);
    // `#closeoutduplicatedcommit`: the materialization site's own backstop. A
    // target that carries more copies of a response than the document it is
    // rebased onto would re-append a response the document already holds; the
    // editor applies it and the next commit makes the duplicate history.
    if agent_doc_turn::committed_text_integrity::added_response_copy(&recovered, file_content)
        .is_some()
    {
        return None;
    }
    (normalize_visible_recovery_compare(&recovered)
        != normalize_visible_recovery_compare(file_content))
    .then_some(recovered)
}

fn latest_missing_snapshot_response_block(
    snapshot: &str,
    file_content: &str,
    normalize_visible_recovery_compare: impl Fn(&str) -> String + Copy,
) -> Option<String> {
    let (Ok(snapshot_components), Ok(file_components)) = (
        agent_doc_element::element::parse(snapshot),
        agent_doc_element::element::parse(file_content),
    ) else {
        return None;
    };
    let (Some(snapshot_exchange), Some(file_exchange)) = (
        snapshot_components
            .iter()
            .find(|component| component.name == AGENT_RESPONSE_COMPONENT),
        file_components
            .iter()
            .find(|component| component.name == AGENT_RESPONSE_COMPONENT),
    ) else {
        return None;
    };
    let snapshot_body = snapshot_exchange.content(snapshot);
    let held = HeldResponseBlocks::new(
        file_exchange.content(file_content),
        normalize_visible_recovery_compare,
    );
    for range in exchange_response_block_ranges(snapshot_body)
        .into_iter()
        .rev()
    {
        let block = &snapshot_body[range];
        let block_norm = normalize_visible_recovery_compare(block);
        if block_norm.trim().is_empty()
            || held.holds(&block_norm)
            || held.holds_every_section_after_the_opening_node(&block_norm)
        {
            continue;
        }
        return Some(block.to_string());
    }
    None
}

/// The response blocks one `agent:exchange` body already holds, for the
/// missing-response decision.
struct HeldResponseBlocks {
    body_norm: String,
    signatures: std::collections::HashSet<String>,
}

impl HeldResponseBlocks {
    fn new(body: &str, normalize_visible_recovery_compare: impl Fn(&str) -> String + Copy) -> Self {
        Self {
            body_norm: normalize_visible_recovery_compare(body),
            signatures: exchange_response_block_ranges(body)
                .into_iter()
                .map(|range| {
                    agent_doc_turn::response_replay::response_block_signature(
                        &normalize_visible_recovery_compare(&body[range]),
                    )
                })
                .collect(),
        }
    }

    /// `#closeoutduplicatedcommit` / `#dupemoduloecho`: a response the document
    /// already holds is not missing just because the binary decorated one copy.
    /// The live copy carried a done-id `> **Queue prompt:**` echo under its
    /// heading that the snapshot copy lacked, so the contiguous containment
    /// check failed and the whole response was re-appended (agent-doc-bugs.md,
    /// 2026-10-15 19:51, cycle-1792108257994).
    fn holds(&self, block_norm: &str) -> bool {
        self.body_norm.contains(block_norm.trim())
            || self
                .signatures
                .contains(&agent_doc_turn::response_replay::response_block_signature(
                    block_norm,
                ))
    }

    /// `#responseblockmovedtail`: a multi-section response that lost only its
    /// opening heading is not missing. Its sections still sit in the document, so
    /// appending the block moves the heading to the tail and duplicates every
    /// section (agent-doc-bugs.md, 2026-11-05 17:52 EST, cycle-1793918843964).
    fn holds_every_section_after_the_opening_node(&self, block_norm: &str) -> bool {
        let sections = response_block_sections_after_opening_node(block_norm);
        !sections.is_empty()
            && sections
                .iter()
                .all(|section| self.body_norm.contains(section.trim()))
    }
}

/// The `### ` sections of a response block after the node its `### Re:` heading
/// opens. A heading-looking line in a code fence only splits the comparison
/// text, and every piece must still be held contiguously.
fn response_block_sections_after_opening_node(block: &str) -> Vec<&str> {
    let mut starts = Vec::new();
    let mut offset = 0usize;
    for line in block.split_inclusive('\n') {
        if offset > 0 && line.trim_start().starts_with("### ") {
            starts.push(offset);
        }
        offset += line.len();
    }
    starts
        .iter()
        .enumerate()
        .map(|(index, start)| {
            let end = starts.get(index + 1).copied().unwrap_or(block.len());
            &block[*start..end]
        })
        .filter(|section| !section.trim().is_empty())
        .collect()
}

/// `#responseblockmovedtail`: the heading of the block commit recovery would
/// append when HEAD already holds that block. Recovery rebases this cycle's
/// uncommitted response onto the live document. A block HEAD holds is committed
/// history, so appending it moves an old response to the tail; an operator
/// deletion would come back the same way. The caller leaves the document alone.
pub fn live_prompt_drift_missing_block_committed_heading(
    snapshot: &str,
    file_content: &str,
    head_content: &str,
    normalize_visible_recovery_compare: impl Fn(&str) -> String + Copy,
) -> Option<String> {
    let block = latest_missing_snapshot_response_block(
        snapshot,
        file_content,
        normalize_visible_recovery_compare,
    )?;
    let components = agent_doc_element::element::parse(head_content).ok()?;
    let head_exchange = components
        .iter()
        .find(|component| component.name == AGENT_RESPONSE_COMPONENT)?;
    let held = HeldResponseBlocks::new(
        head_exchange.content(head_content),
        normalize_visible_recovery_compare,
    );
    held.holds(&normalize_visible_recovery_compare(&block))
        .then(|| block.lines().next().unwrap_or_default().trim().to_string())
}

/// `#exch-intermix-falsedrop`: true when a recorded dropped prompt is still
/// present in the response candidate - as an active line, a
/// struck/consumed queue item (`~~...~~`), or echoed in a `### Re:` heading - so
/// response recovery loses nothing. The drift-time dropped-prompt record
/// compares the divergent IPC candidate against `content_ours` and therefore
/// false-positives on prompts that `content_ours` consumed or preserved; this
/// containment check reconciles those against the response candidate text.
/// Returns false only when the prompt text genuinely does not appear in the
/// candidate (real user-content loss -> fail closed). Strike markers are
/// stripped from both sides so a consumed item still matches its recorded prompt
/// text.
pub fn snapshot_contains_dropped_prompt(snapshot: &str, prompt: &str) -> bool {
    let stripped = prompt.replace("~~", "");
    let needle = stripped.trim();
    if needle.is_empty() {
        return true;
    }
    snapshot.replace("~~", "").contains(needle)
}

fn is_safe_out_of_band_exchange_growth(snapshot_content: &str, file_content: &str) -> bool {
    if !file_content.starts_with(snapshot_content) {
        return false;
    }
    let suffix = file_content[snapshot_content.len()..].trim();
    if suffix.is_empty() || !suffix.starts_with("### Re:") {
        return false;
    }
    // A hand-back or completion cell can lead the suffix. Absorbing that
    // whole suffix would also commit the operator response written after it.
    // Attested feedback alone stays safe. A plain `### Re:` with nothing
    // attested stripped stays the historical out-of-band response.
    let stripped = agent_doc_document::queue_response_record::strip_attested_queue_feedback(suffix);
    let remainder = stripped.trim();
    if remainder.is_empty() {
        return true;
    }
    remainder == suffix
}

fn is_safe_exchange_user_prompt_insert(snapshot_exchange: &str, file_exchange: &str) -> bool {
    let snap_lines: Vec<&str> = snapshot_exchange.lines().collect();
    let file_lines: Vec<&str> = file_exchange.lines().collect();

    if snap_lines.len() >= file_lines.len() {
        return false;
    }

    let prefix_len = snap_lines
        .iter()
        .zip(file_lines.iter())
        .take_while(|(s, f)| s.trim() == f.trim())
        .count();

    let suffix_len = snap_lines
        .iter()
        .rev()
        .zip(file_lines.iter().rev())
        .take_while(|(s, f)| s.trim() == f.trim())
        .count();

    if suffix_len == 0 {
        return false;
    }

    let suffix_start_in_snap = snap_lines.len().saturating_sub(suffix_len);
    let suffix_has_response = snap_lines[suffix_start_in_snap..]
        .iter()
        .any(|line| line.trim().starts_with("### Re:"));

    if !suffix_has_response {
        return false;
    }

    let insert_start = prefix_len;
    let insert_end = file_lines.len().saturating_sub(suffix_len);

    if insert_start >= insert_end {
        return false;
    }

    let inserted_lines = &file_lines[insert_start..insert_end];

    for line in inserted_lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("### Re:")
            || trimmed.starts_with("#### Re:")
            || trimmed.starts_with("<!-- agent:")
            || trimmed.starts_with("<!-- /agent:")
        {
            return false;
        }
    }

    true
}

fn flush_exchange_insert_block(block: &mut String) -> bool {
    let trimmed = block.trim();
    if trimmed.is_empty() {
        block.clear();
        return true;
    }
    let ok = is_safe_historical_exchange_insert_block(trimmed);
    block.clear();
    ok
}

fn is_safe_historical_exchange_insert_block(block: &str) -> bool {
    let non_blank: Vec<&str> = block
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if non_blank.is_empty() {
        return true;
    }

    let Some(first_response_idx) = non_blank.iter().position(|line| {
        line.starts_with("### Re:") || line.starts_with("#### Re:") || line.starts_with("##### Re:")
    }) else {
        return false;
    };
    if first_response_idx == 0 {
        return true;
    }

    non_blank[..first_response_idx]
        .iter()
        .all(|line| historical_exchange_prelude_looks_like_prompt_target(line))
}

fn historical_exchange_prelude_looks_like_prompt_target(line: &str) -> bool {
    let trimmed = line.trim();
    !trimmed.is_empty()
        && !trimmed.starts_with("<!--")
        && !trimmed.starts_with("```")
        && !trimmed.starts_with("~~~")
        && !trimmed.starts_with("### Re:")
        && !trimmed.starts_with("#### Re:")
        && !trimmed.starts_with("##### Re:")
        && (trimmed.starts_with('❯')
            || trimmed.ends_with('?')
            || historical_exchange_prelude_looks_like_imperative(trimmed))
}

fn historical_exchange_prelude_looks_like_imperative(line: &str) -> bool {
    let compact = line.trim_start_matches('>').trim().to_ascii_lowercase();
    compact == "go"
        || compact == "continue"
        || compact.starts_with("do #")
        || compact.starts_with("run ")
        || compact.starts_with("rerun ")
        || compact.starts_with("build ")
        || compact.starts_with("test ")
        || compact.starts_with("commit ")
        || compact.starts_with("push ")
        || compact.starts_with("fix ")
        || compact.starts_with("complete ")
}

fn is_safe_historical_exchange_growth(snapshot_content: &str, file_content: &str) -> bool {
    let diff = similar::TextDiff::from_lines(snapshot_content, file_content);
    let mut insert_block = String::new();
    let mut saw_insert = false;

    for change in diff.iter_all_changes() {
        match change.tag() {
            similar::ChangeTag::Equal => {
                if !flush_exchange_insert_block(&mut insert_block) {
                    return false;
                }
            }
            similar::ChangeTag::Delete => return false,
            similar::ChangeTag::Insert => {
                saw_insert = true;
                insert_block.push_str(change.value());
            }
        }
    }

    saw_insert && flush_exchange_insert_block(&mut insert_block)
}

pub fn is_safe_user_follow_up_exchange_growth(head_content: &str, current_content: &str) -> bool {
    if head_content == current_content || !current_content.starts_with(head_content) {
        return false;
    }

    let suffix = current_content[head_content.len()..].trim();
    !suffix.is_empty()
        && suffix != "## Assistant"
        && !suffix.starts_with("### Re:")
        && !suffix.starts_with("#### Re:")
}

fn is_safe_out_of_band_pending_mutation(snapshot_content: &str, file_content: &str) -> bool {
    let (snap_prelude, snap_items, snap_postlude) =
        agent_doc_element_backlog::backlog::parse_items(snapshot_content);
    let (file_prelude, file_items, file_postlude) =
        agent_doc_element_backlog::backlog::parse_items(file_content);

    if snap_prelude.trim() != file_prelude.trim() || snap_postlude.trim() != file_postlude.trim() {
        return false;
    }

    let mut snap_ids = HashSet::new();
    if snap_items
        .iter()
        .filter(|item| !item.id.is_empty())
        .any(|item| !snap_ids.insert(item.id.as_str()))
    {
        return false;
    }

    let mut file_ids = HashSet::new();
    if file_items
        .iter()
        .filter(|item| !item.id.is_empty())
        .any(|item| !file_ids.insert(item.id.as_str()))
    {
        return false;
    }

    let retained_file_items = file_items
        .iter()
        .filter(|item| item.id.is_empty() || snap_ids.contains(item.id.as_str()))
        .collect::<Vec<_>>();
    if retained_file_items.len() != snap_items.len()
        || snap_items
            .iter()
            .zip(retained_file_items)
            .any(|(snapshot, current)| snapshot != current)
    {
        return false;
    }

    file_items
        .iter()
        .any(|item| !item.id.is_empty() && !snap_ids.contains(item.id.as_str()))
}

pub fn detect_reintroduced_reaped_pending_ids(
    doc: &str,
    reaped_ids: &HashSet<String>,
) -> Result<Vec<String>> {
    if reaped_ids.is_empty() {
        return Ok(Vec::new());
    }

    let components = agent_doc_element::element::parse(doc)?;
    let mut seen = HashSet::new();
    let mut reintroduced = Vec::new();
    for component in components
        .iter()
        .filter(|component| agent_doc_element::element::is_tracked_work_component(&component.name))
    {
        let (_, items, _) = agent_doc_element_backlog::backlog::parse_items(component.content(doc));
        for item in items {
            if item.state != agent_doc_element_backlog::backlog::PendingState::Done
                && !item.id.is_empty()
                && reaped_ids.contains(&item.id)
                && seen.insert(item.id.clone())
            {
                reintroduced.push(item.id);
            }
        }
    }

    reintroduced.sort();
    Ok(reintroduced)
}

fn strip_promptish_list_prefix(line: &str) -> &str {
    let mut trimmed = line.trim();

    if let Some(rest) = trimmed.strip_prefix('❯') {
        trimmed = rest.trim_start();
    }

    if let Some(rest) = trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))
        .or_else(|| trimmed.strip_prefix("+ "))
    {
        return rest.trim_start();
    }

    let digits = trimmed.chars().take_while(|c| c.is_ascii_digit()).count();
    if digits > 0 {
        let rest = &trimmed[digits..];
        if let Some(rest) = rest.strip_prefix(". ").or_else(|| rest.strip_prefix(") ")) {
            return rest.trim_start();
        }
    }

    trimmed
}

fn starts_with_prompt_preset_reference(line: &str) -> bool {
    let trimmed = strip_promptish_list_prefix(line);
    let Some(rest) = trimmed.strip_prefix('#') else {
        return false;
    };
    let token_len = rest
        .char_indices()
        .take_while(|(_, ch)| ch.is_ascii_alphanumeric() || *ch == '-' || *ch == '_')
        .map(|(idx, ch)| idx + ch.len_utf8())
        .last()
        .unwrap_or(0);
    if token_len == 0 {
        return false;
    }
    let remainder = &rest[token_len..];
    remainder.is_empty()
        || remainder
            .chars()
            .next()
            .is_some_and(|ch| ch.is_whitespace())
}

fn status_mutation_introduces_prompt_work(snapshot_content: &str, file_content: &str) -> bool {
    let diff = similar::TextDiff::from_lines(snapshot_content, file_content);
    let mut added = String::new();

    for change in diff.iter_all_changes() {
        if change.tag() == similar::ChangeTag::Insert {
            added.push_str(change.value());
        }
    }

    if added.trim().is_empty() {
        return false;
    }

    if !agent_doc_diff::extract_prompt_preset_requests_from_text(&added).is_empty() {
        return true;
    }

    added.lines().any(|line| {
        let trimmed = line.trim();
        !trimmed.is_empty()
            && (text_line_looks_like_prompt_target(trimmed)
                || starts_with_prompt_preset_reference(trimmed))
    })
}

fn is_safe_out_of_band_status_mutation(snapshot_content: &str, file_content: &str) -> bool {
    snapshot_content.trim() != file_content.trim()
        && !status_mutation_introduces_prompt_work(snapshot_content, file_content)
}

pub fn is_empty_template_scaffold_snapshot(snapshot_doc: &str) -> bool {
    let body = agent_doc_frontmatter::frontmatter::parse(snapshot_doc)
        .map(|(_, body)| body)
        .unwrap_or(snapshot_doc);
    let Ok(components) = agent_doc_element::element::parse(body) else {
        return false;
    };

    let has_status = components.iter().any(|c| c.name == "status");
    let has_exchange = components.iter().any(|c| c.name == "exchange");
    let has_pending = components
        .iter()
        .any(|c| agent_doc_element::element::is_backlog_component(&c.name));
    if !(has_status && has_exchange && has_pending) {
        return false;
    }

    components.iter().all(|component| {
        (matches!(component.name.as_str(), "status" | "exchange" | "queue")
            || agent_doc_element::element::is_backlog_component(&component.name))
            && normalize_component_content_for_absorb(component.content(body)).is_empty()
    })
}

fn classify_safe_agent_doc_mutation(
    snapshot_doc: &str,
    file_doc: &str,
    allow_historical_exchange_growth: bool,
) -> Option<&'static str> {
    if snapshot_doc == file_doc {
        return None;
    }

    let snap_body = agent_doc_frontmatter::frontmatter::parse(snapshot_doc)
        .map(|(_, body)| body)
        .unwrap_or(snapshot_doc);
    let file_body = agent_doc_frontmatter::frontmatter::parse(file_doc)
        .map(|(_, body)| body)
        .unwrap_or(file_doc);

    if redact_component_contents_for_absorb(snap_body)?
        != redact_component_contents_for_absorb(file_body)?
    {
        return None;
    }

    let snap_components = agent_doc_element::element::parse(snap_body).ok()?;
    let file_components = agent_doc_element::element::parse(file_body).ok()?;
    if snap_components.len() != file_components.len() {
        return None;
    }

    let mut saw_exchange = false;
    let mut saw_pending = false;
    let mut saw_status = false;

    for (snap_comp, file_comp) in snap_components.iter().zip(file_components.iter()) {
        if snap_comp.name != file_comp.name {
            return None;
        }
        if !agent_doc_element::element::is_backlog_component(&snap_comp.name)
            && snap_comp.patch_mode() != file_comp.patch_mode()
        {
            return None;
        }

        let snap_content = normalize_component_content_for_absorb(snap_comp.content(snap_body));
        let file_content = normalize_component_content_for_absorb(file_comp.content(file_body));
        if snap_content == file_content {
            continue;
        }

        match snap_comp.name.as_str() {
            "exchange" => {
                let safe_exchange =
                    is_safe_out_of_band_exchange_growth(&snap_content, &file_content)
                        || (allow_historical_exchange_growth
                            && is_safe_historical_exchange_growth(&snap_content, &file_content))
                        || is_safe_exchange_user_prompt_insert(&snap_content, &file_content);
                if !safe_exchange {
                    return None;
                }
                saw_exchange = true;
            }
            name if agent_doc_element::element::is_backlog_component(name) => {
                if !is_safe_out_of_band_pending_mutation(&snap_content, &file_content) {
                    return None;
                }
                saw_pending = true;
            }
            "status" => {
                if !is_safe_out_of_band_status_mutation(&snap_content, &file_content) {
                    return None;
                }
                saw_status = true;
            }
            // `#recappair`: until commit, the current section may be turn
            // status beside the previous recap. Settling that stand-in
            // restores the snapshot recap, so it must not hide the closeout's
            // status update from snapshot adoption.
            "recap" if recap_difference_settles_away(snap_body, file_body) => {}
            _ => return None,
        }
    }

    match (saw_status, saw_exchange, saw_pending) {
        (true, true, true) => Some("status+exchange+pending"),
        (true, true, false) => Some("status+exchange"),
        (true, false, true) => Some("status+pending"),
        (true, false, false) => Some("status"),
        (false, true, true) => Some("exchange+pending"),
        (false, true, false) => Some("exchange"),
        (false, false, true) => Some("pending"),
        (false, false, false) => None,
    }
}

pub fn classify_safe_out_of_band_agent_doc_mutation(
    snapshot_doc: &str,
    file_doc: &str,
) -> Option<&'static str> {
    classify_safe_agent_doc_mutation(snapshot_doc, file_doc, false)
}

/// The file's recap differs only by an in-progress status stand-in that
/// commit drops, restoring the snapshot recap.
fn recap_difference_settles_away(snapshot_doc: &str, file_doc: &str) -> bool {
    let Ok(settled_file) = agent_doc_element::recap::settle_recap_in_document(file_doc) else {
        return false;
    };
    recap_component_normalized(&settled_file) == recap_component_normalized(snapshot_doc)
}

fn recap_component_normalized(doc: &str) -> Option<String> {
    let components = element::parse(doc).ok()?;
    let recap = components
        .iter()
        .find(|component| component.name == "recap")?;
    Some(normalize_component_content_for_absorb(recap.content(doc)))
}

pub fn classify_committed_historical_agent_doc_mutation(
    snapshot_doc: &str,
    file_doc: &str,
) -> Option<&'static str> {
    classify_safe_agent_doc_mutation(snapshot_doc, file_doc, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `#retainedprojectionclobber` fixture: the shape of the 2026-10-27
    /// `tasks/software/lazily.md` loss. The response had already landed; the
    /// retained captured closeout's tracked-work half then consumed the queue
    /// (dropped `queue: go` and the answered head). The operator meanwhile
    /// switched `agent:` and queued new work.
    const CLOBBER_BASE: &str = "---\nagent_doc_session: s1\nagent: claude\nqueue: go\n---\n\n## Notes\n\nnote a\n\n<!-- agent:queue -->\n- do [#first] first request\n<!-- /agent:queue -->\n\n<!-- agent:exchange patch=append -->\n### do [#first]\n\nfirst request\n\n### Re: do [#first]\n\nretained response body\n<!-- /agent:exchange -->\n";
    const CLOBBER_TARGET: &str = "---\nagent_doc_session: s1\nagent: claude\n---\n\n## Notes\n\nnote A\n\n<!-- agent:queue -->\n<!-- /agent:queue -->\n\n<!-- agent:exchange patch=append -->\n### do [#first]\n\nfirst request\n\n### Re: do [#first]\n\nretained response body\n<!-- /agent:exchange -->\n";
    const CLOBBER_CUT: &str = "---\nagent_doc_session: s1\nagent: grok\nqueue: go\n---\n\n## Notes\n\nnote a\nnote b typed by the operator\n\n<!-- agent:queue -->\n- do [#first] first request\n- do [#second] operator queued this after the base\n<!-- /agent:queue -->\n\n<!-- agent:exchange patch=append -->\n### do [#first]\n\nfirst request\n\n### Re: do [#first]\n\nretained response body\n<!-- /agent:exchange -->\n";

    /// `typingdupe` fixture: one Todo line the operator is typing, at three
    /// successive cuts, beside a queue the agent consumed.
    fn typingdupe_doc(queue: &str, answer: &str) -> String {
        format!(
            concat!(
                "---\nagent_doc_format: template\n---\n\n",
                "<!-- agent:exchange patch=append -->\n",
                "❯ Keep agent:todo in sync.\n",
                "<!-- /agent:exchange -->\n\n",
                "<!-- agent:queue go -->\n{}<!-- /agent:queue -->\n\n",
                "<!-- agent:todo -->\n",
                "- [ ] [#automationapiquestions] Answer the design questions\n",
                "  - Where is a hidden (deleted) row stored?\n",
                "{}",
                "  - Is a local sent-command record acceptable?\n",
                "<!-- /agent:todo -->\n",
            ),
            queue, answer,
        )
    }
    const TYPINGDUPE_LIVE: &str = "- `agent:todo` should always be in sync.\n";
    const TYPINGDUPE_STRUCK: &str = "- ~~`agent:todo` should always be in sync.~~\n";
    const TYPINGDUPE_MID: &str =
        "    - If the item is not in the list tree, agent-doc can add the item. If \n";
    const TYPINGDUPE_SNAPSHOT: &str =
        "    - If the item is not in the list tree, agent-doc can add the item. If the item \n";
    const TYPINGDUPE_FINISHED: &str = "    - If the item is not in the list tree, agent-doc can add the item. If the item is in the list tree, the sync can match that item. Do a full walk.\n";

    /// `#fmquotepreserve` (live agent-doc-bugs.md, 2026-10-28 12:57:10): the
    /// resume-id capture's managed write rebased over a live cut in which the
    /// operator was typing a queue row. The operator never touched the
    /// frontmatter, so the rebase must keep its quoted presets byte for byte;
    /// it used to re-serialise the whole block and strip every quote.
    #[test]
    fn a_managed_frontmatter_write_rebased_over_live_typing_keeps_operator_quoting() {
        let base = concat!(
            "---\nagent_doc_session: s1\nresume:\n  claude: old-conversation\n",
            "presets:\n  '#repo': 'https://github.com/btakita/agent-doc'\n",
            "  '#self': 'agent-doc-bugs.md'\nqueue: go\n---\n\n",
            "<!-- agent:run -->\n- first row\n<!-- /agent:run -->\n",
        );
        let target = base.replace("claude: old-conversation", "claude: new-conversation");
        let cut = base.replace("- first row\n", "- first row\n- the operator is typing\n");

        let rebased = rebase_agent_candidate_over_editor_cut(base, &target, &cut).unwrap();
        assert_eq!(
            rebased,
            cut.replace("claude: old-conversation", "claude: new-conversation"),
            "only the managed key moved; the typing and every quote survive:\n{rebased}"
        );
    }

    fn dupwrite_doc(run: &str) -> String {
        format!(
            concat!(
                "---\nagent_doc_format: template\n---\n\n",
                "<!-- agent:exchange patch=append -->\n",
                "❯ Keep going.\n",
                "<!-- /agent:exchange -->\n\n",
                "## Run <!-- agent:run id=\"main\" go -->\n",
                "- ### https://github.com/acme/widget/issues/7\n",
                "{}",
                "<!-- /agent:run -->\n",
            ),
            run
        )
    }

    const DUPWRITE_CLAIM_RUNNING: &str = "- ### 🚧 [#subagent:poolrow#1] do [#poolrow-8ac1]\n";
    const DUPWRITE_CLAIM_LOST: &str = "- ### ⚠️ [#subagent:poolrow#1] do [#poolrow-8ac1]\n";
    const DUPWRITE_CLAIM_REPORTED: &str = "- ### ☑️ [#subagent:poolrow#1] do [#poolrow-8ac1]\n";
    const DUPWRITE_STRUCK: &str = "- ### ~~do [#poolrow-8ac1]~~\n";

    fn dupwrite_rows(text: &str) -> Vec<&str> {
        text.lines()
            .filter(|line| line.contains("Declare lang") || line.contains("pipe operator"))
            .collect()
    }

    /// `#dupwrite`: an older target's copies of the rows the operator kept
    /// typing (one before its `- ` list marker, one with the `📥` intake
    /// projection) are reverted, while the agent's own marker op stays.
    #[test]
    fn dupwrite_stale_queue_row_copies_are_reverted_and_the_agent_marker_stays() {
        let base = dupwrite_doc(&format!("{DUPWRITE_CLAIM_RUNNING}- I do like the pipe\n"));
        let target = dupwrite_doc(&format!(
            "{DUPWRITE_CLAIM_REPORTED}- 📥 I do like the pipe operator.\n📥 [Declare lang](https://example.invalid/d) looks interesting.\n"
        ));
        let finished = "- [Declare lang](https://example.invalid/d) looks interesting. Is this a way to declare guis?\n";
        let cut = dupwrite_doc(&format!(
            "{DUPWRITE_CLAIM_RUNNING}- I do like the pipe operator.\n{finished}"
        ));

        let stale = neutralize_stale_queue_row_copies(&base, &target, &cut)
            .expect("the typed rows are stale copies");
        assert_eq!(stale.reverted, 2);
        assert_eq!(stale.advanced, 0);
        assert_eq!(
            stale.target,
            dupwrite_doc(&format!("{DUPWRITE_CLAIM_REPORTED}- I do like the pipe\n")),
            "the snapshot reverts to the base row it extended; the marker op stays"
        );
        let rebased = rebase_retained_target_over_editor_cut(&base, &target, &cut).unwrap();
        assert_eq!(
            dupwrite_rows(&rebased),
            vec![
                "- I do like the pipe operator.",
                finished.trim_end_matches('\n')
            ],
            "{rebased}"
        );
        assert_eq!(rebased.matches("[#poolrow-8ac1]").count(), 1, "{rebased}");
        assert!(rebased.contains(DUPWRITE_CLAIM_REPORTED), "{rebased}");
    }

    /// `#dupwrite2` (reported by `#pipeprompt`): the FULL editor rebase, not
    /// only the neutralizer, keeps one copy of a nested row when the agent
    /// target repaints its glyph while the operator edits its text.
    #[test]
    fn dupwrite2_full_rebase_keeps_one_copy_of_a_nested_row_repainted_while_typed() {
        let statement = |child: &str| {
            dupwrite_doc(&format!(
                "- ### 🚧 [#subagent:pipe#1] Collect the issues | [#q-0123456789ab]\n  - {child}\n    - draft a summary\n"
            ))
        };
        let base = statement("group them by |");
        let typed = statement("group them by component |");
        for glyph in ["📥", "▶️", "✅"] {
            let repainted = statement(&format!("{glyph} group them by |"));
            let rebased = rebase_agent_candidate_over_editor_cut(&base, &repainted, &typed)
                .unwrap_or_else(|error| panic!("{glyph}: {error}"));
            assert_eq!(
                rebased.matches("group them by").count(),
                1,
                "{glyph}: one copy of the typed row:\n{rebased}"
            );
            assert!(
                rebased.contains("group them by component |"),
                "{glyph}: the operator's text wins:\n{rebased}"
            );
        }
        // The same race while the agent also re-marks another row of the
        // same component (a claim marker): that op lands, the typed row is
        // kept once.
        let with_claim = |claim: &str, child: &str| {
            dupwrite_doc(&format!(
                "- ### {claim}do [#poolrow-8ac1]\n- ### 🚧 [#subagent:pipe#1] Collect the issues | [#q-0123456789ab]\n  - {child}\n    - draft a summary\n"
            ))
        };
        let rebased = rebase_agent_candidate_over_editor_cut(
            &with_claim("", "group them by |"),
            &with_claim("🚧 [#subagent:poolrow#1] ", "📥 group them by |"),
            &with_claim("", "group them by component |"),
        )
        .unwrap();
        assert_eq!(rebased.matches("group them by").count(), 1, "{rebased}");
        assert!(rebased.contains("group them by component |"), "{rebased}");
        assert!(
            rebased.contains("🚧 [#subagent:poolrow#1] do [#poolrow-8ac1]"),
            "{rebased}"
        );
        // The same race on a top-level row.
        let top = |row: &str| dupwrite_doc(&format!("- ### {row}\n"));
        for glyph in ["📥", "👀"] {
            let rebased = rebase_agent_candidate_over_editor_cut(
                &top("group the issues by"),
                &top(&format!("{glyph} group the issues by")),
                &top("group the issues by component"),
            )
            .unwrap_or_else(|error| panic!("{glyph}: {error}"));
            assert_eq!(
                rebased.matches("group the issues by").count(),
                1,
                "{glyph}:\n{rebased}"
            );
        }
    }

    /// `#pipeprompt` stage indicator: a `▶️` / `✅` repaint of a statement row
    /// is binary bookkeeping, the same class as a lifecycle marker. When the
    /// older target repainted a stage glyph on a row the operator kept typing,
    /// that repaint is a stale copy and reverts to the base row, exactly as a
    /// `📥` repaint does.
    #[test]
    fn dupwrite_stage_glyph_repaint_is_a_stale_copy_of_a_typed_row() {
        let statement = |child: &str| {
            dupwrite_doc(&format!(
                "- ### 🚧 [#subagent:pipe#1] Collect the issues | [#q-0123456789ab]\n  - {child}\n    - draft a summary\n"
            ))
        };
        let base = statement("group them by |");
        let typed = statement("group them by component |");
        for glyph in ["▶️", "✅", "📥"] {
            let repainted = statement(&format!("{glyph} group them by |"));
            let stale = neutralize_stale_queue_row_copies(&base, &repainted, &typed)
                .unwrap_or_else(|| panic!("{glyph}: the repaint is a stale copy"));
            assert_eq!((stale.reverted, stale.advanced), (1, 0), "{glyph}");
            assert_eq!(stale.target, base, "{glyph}");
        }
    }

    /// `#dupwrite`: a lifecycle marker is binary-owned. When the older target
    /// only re-marks a row the newer side struck, the strike wins; when the
    /// older target strikes a row the newer side only re-marked, the strike
    /// still wins. Either way the row appears once.
    #[test]
    fn dupwrite_marker_only_change_never_keeps_a_second_copy_of_a_struck_row() {
        let base = dupwrite_doc(DUPWRITE_CLAIM_RUNNING);
        let marked = dupwrite_doc(DUPWRITE_CLAIM_REPORTED);
        let struck = dupwrite_doc(DUPWRITE_STRUCK);
        let lost = dupwrite_doc(DUPWRITE_CLAIM_LOST);

        let stale = neutralize_stale_queue_row_copies(&base, &marked, &struck)
            .expect("the newer strike supersedes the marker");
        assert_eq!((stale.reverted, stale.advanced), (1, 0));
        assert_eq!(stale.target, base);

        let stale = neutralize_stale_queue_row_copies(&base, &struck, &lost)
            .expect("the newer side's marker is base text");
        assert_eq!((stale.reverted, stale.advanced), (0, 1));
        assert_eq!(stale.base, lost);
        assert_eq!(stale.target, struck);

        for (target, cut) in [(&marked, &struck), (&struck, &lost), (&marked, &lost)] {
            let rebased = rebase_retained_target_over_editor_cut(&base, target, cut).unwrap();
            assert_eq!(
                rebased.matches("[#poolrow-8ac1]").count(),
                1,
                "target:\n{target}\ncut:\n{cut}\nrebased:\n{rebased}"
            );
        }
        let rebased = rebase_retained_target_over_editor_cut(&base, &struck, &lost).unwrap();
        assert!(rebased.contains(DUPWRITE_STRUCK), "{rebased}");
    }

    #[test]
    fn retained_response_closes_its_owner_while_operator_types_a_sibling() {
        let base = dupwrite_doc(concat!(
            "- ### Group\n",
            "  - 🚧 [#subagent:work#1] Complete the old work. [#q-0123456789ab]\n",
            "  - Add a new\n",
        ));
        let target = dupwrite_doc(concat!(
            "- ### Group\n",
            "  - ~~Complete the old work. [#q-0123456789ab]~~\n",
            "    - **Response [#r-0123456789ab]**\n",
            "      - **Summary:** Old work was completed.\n",
            "  - Add a new\n",
        ));
        let cut = dupwrite_doc(concat!(
            "- ### Group\n",
            "  - 🚧 [#subagent:work#1] Complete the old work. [#q-0123456789ab]\n",
            "  - Add a new feature.\n",
        ));
        let expected = target.replace("Add a new\n", "Add a new feature.\n");

        assert_eq!(
            rebase_retained_target_over_editor_cut(&base, &target, &cut).unwrap(),
            expected
        );

        // Closeout first reached an editor cut with both siblings. A later
        // retained target preserved the response bytes but lost the struck
        // row, leaving the new sibling as the apparent owner.
        let replay = dupwrite_doc(concat!(
            "- ### Group\n",
            "  - Add a new feature.\n",
            "    - **Response [#r-0123456789ab]**\n",
            "      - **Summary:** Old work was completed.\n",
        ));
        assert_eq!(
            rebase_retained_target_over_editor_cut(&target, &replay, &expected).unwrap(),
            expected
        );
        // If the editor itself removed the old row and response explicitly,
        // neither the row nor the response may be restored from the target.
        let deleted = dupwrite_doc("- ### Group\n  - Add a new feature.\n");
        assert_eq!(
            rebase_retained_target_over_editor_cut(&expected, &replay, &deleted).unwrap(),
            deleted
        );
        // If the editor intentionally keeps the response at the new position,
        // the older base is not authority to change the operator's edit.
        let reparented = replay.replace("Add a new feature.", "Add a different feature.");
        assert_eq!(
            rebase_retained_target_over_editor_cut(&expected, &replay, &reparented).unwrap(),
            reparented
        );
    }

    /// `#typingsnapshotrows`: keystroke cuts of a new row shorter than
    /// [`STALE_ROW_PREFIX_MIN_CHARS`] are stale copies once the newer side
    /// typed on, while the agent's marker op stays. Measured on
    /// tasks/agent-doc/agent-doc-bugs.md 2026-12-03T07:20:34Z: `#g` and
    /// `#gh-fix` each became a row beside `#gh-fix https://…/issues/485`.
    #[test]
    fn typingsnapshot_short_keystroke_cuts_of_a_typed_row_are_stale_copies() {
        const FINISHED: &str = "- #gh-fix https://github.com/acme/widget/issues/485\n";
        let base = dupwrite_doc(DUPWRITE_CLAIM_RUNNING);
        for (older_cut, newer_cut) in [("- #g\n", "- #gh-fix\n"), ("- #gh-fix\n", FINISHED)] {
            let older = dupwrite_doc(&format!("{DUPWRITE_CLAIM_REPORTED}{older_cut}"));
            let newer = dupwrite_doc(&format!("{DUPWRITE_CLAIM_RUNNING}{newer_cut}"));
            let stale = neutralize_stale_queue_row_copies(&base, &older, &newer)
                .unwrap_or_else(|| panic!("{older_cut:?} is a cut of {newer_cut:?}"));
            assert_eq!((stale.reverted, stale.advanced), (1, 0), "{older_cut:?}");
            assert_eq!(
                stale.target,
                dupwrite_doc(DUPWRITE_CLAIM_REPORTED),
                "{older_cut:?}: the cut is dropped; the marker op stays"
            );
            let rebased = rebase_retained_target_over_editor_cut(&base, &older, &newer).unwrap();
            let typed: Vec<&str> = rebased.lines().filter(|line| line.contains("#g")).collect();
            assert_eq!(typed, vec![newer_cut.trim_end()], "{rebased}");
            assert!(rebased.contains(DUPWRITE_CLAIM_REPORTED), "{rebased}");
        }
        // An id-bearing short row is binary-inserted, not a keystroke cut.
        let older = dupwrite_doc(&format!("{DUPWRITE_CLAIM_RUNNING}- [#q1]\n"));
        let newer = dupwrite_doc(&format!("{DUPWRITE_CLAIM_RUNNING}- [#q1] go on\n"));
        assert_eq!(
            neutralize_stale_queue_row_copies(&base, &older, &newer),
            None
        );
    }

    /// `#dupwrite`: what stays the agent's op. A marker on a row the newer side
    /// left alone, an agent-added row unrelated to the operator's typing, a
    /// short row that only shares a generic prefix, and components outside the
    /// queue are untouched.
    #[test]
    fn dupwrite_agent_queue_ops_are_not_mistaken_for_stale_row_copies() {
        let base = dupwrite_doc(&format!("{DUPWRITE_CLAIM_RUNNING}- do\n"));
        let cut = dupwrite_doc(&format!(
            "{DUPWRITE_CLAIM_RUNNING}- do\n- do the release notes now\n"
        ));
        // The marker on a row the operator did not touch.
        let marked = dupwrite_doc(&format!("{DUPWRITE_CLAIM_REPORTED}- do\n"));
        assert_eq!(
            neutralize_stale_queue_row_copies(&base, &marked, &cut),
            None
        );
        // An agent follow-up row.
        let follow_up = dupwrite_doc(&format!(
            "{DUPWRITE_CLAIM_RUNNING}- do\n- ### 🙋 [#q-1] follow-up: operator: verify on Coder [operator-verify]\n"
        ));
        assert_eq!(
            neutralize_stale_queue_row_copies(&base, &follow_up, &cut),
            None
        );
        // `do` is too short to prove a typing lineage with `do the release notes now`.
        let short = dupwrite_doc(&format!("{DUPWRITE_CLAIM_RUNNING}- do\n- do\n"));
        assert_eq!(neutralize_stale_queue_row_copies(&base, &short, &cut), None);
        let rebased = rebase_retained_target_over_editor_cut(&base, &follow_up, &cut).unwrap();
        assert!(
            rebased.contains("follow-up: operator: verify on Coder"),
            "{rebased}"
        );
        assert!(
            rebased.contains("- do the release notes now\n"),
            "{rebased}"
        );
    }

    /// `#dupwrite`: the operator deleting a row's tail is a newer cut of the
    /// same row, so the older, longer copy is not resurrected beside it.
    #[test]
    fn dupwrite_a_deleted_tail_is_not_resurrected_from_an_older_copy() {
        let base = dupwrite_doc(DUPWRITE_CLAIM_RUNNING);
        let older = dupwrite_doc(&format!(
            "{DUPWRITE_CLAIM_REPORTED}- 📥 I do like the pipe operator for commands as well.\n"
        ));
        let cut = dupwrite_doc(&format!(
            "{DUPWRITE_CLAIM_RUNNING}- I do like the pipe operator.\n"
        ));
        let rebased = rebase_retained_target_over_editor_cut(&base, &older, &cut).unwrap();
        assert_eq!(
            dupwrite_rows(&rebased),
            vec!["- I do like the pipe operator."],
            "{rebased}"
        );
    }

    #[test]
    fn typingdupe_stale_typing_snapshot_in_a_retained_target_is_not_rebased_beside_the_finished_line()
     {
        // The retained pair claims the operator's Todo typing: its base holds
        // an older cut of the line than its target.
        let base = typingdupe_doc(TYPINGDUPE_LIVE, TYPINGDUPE_MID);
        let target = typingdupe_doc(TYPINGDUPE_STRUCK, TYPINGDUPE_SNAPSHOT);
        let cut = typingdupe_doc(TYPINGDUPE_LIVE, TYPINGDUPE_FINISHED);

        let (neutralized, scope) = neutralize_stale_operator_typing_snapshots(&base, &target, &cut)
            .expect("the Todo change is only a stale typing snapshot");
        assert_eq!(scope.to_pairs(), vec![("todo".to_string(), 0)]);
        assert_eq!(
            neutralized,
            typingdupe_doc(TYPINGDUPE_STRUCK, TYPINGDUPE_MID),
            "the agent's queue strike stays; the Todo resets to the base"
        );

        let rebased = rebase_retained_target_over_editor_cut(&base, &target, &cut).unwrap();
        assert_eq!(
            rebased,
            typingdupe_doc(TYPINGDUPE_STRUCK, TYPINGDUPE_FINISHED),
            "one copy of the finished line, and the agent's strike:\n{rebased}"
        );
    }

    /// Live 2026-11-18 regression (`agent-doc-bugs.md`): a backlog-only
    /// retained write captured two queue rows while the operator was extending
    /// their parent. Claim projection then prefixed the rows with exact-attempt
    /// markers. Raw-line attribution no longer recognized them as the captured
    /// operator rows, so the retained rebase kept both bare and claimed copies.
    #[test]
    fn typingdupe_claim_projection_does_not_fork_captured_operator_queue_rows() {
        fn doc(queue: &str, backlog: &str) -> String {
            format!(
                concat!(
                    "---\nagent_doc_format: template\n---\n\n",
                    "<!-- agent:queue go -->\n{}<!-- /agent:queue -->\n\n",
                    "<!-- agent:backlog -->\n{}<!-- /agent:backlog -->\n",
                ),
                queue, backlog,
            )
        }

        const PARENT: &str = "- My last prompt was duplicated again.\n";
        const ROW_A: &str = "In agent-doc-bugs.md, row A was corrupted.";
        const ROW_B: &str = "In agent-doc-bugs.md, row B was corrupted by agent-doc.";
        let base = doc(PARENT, "- [#existing] Existing item\n");
        let captured = doc(
            &format!("{PARENT}- {ROW_A}\n- {ROW_B}\n"),
            "- [#existing] Existing item\n- [#agent] Agent backlog patch\n",
        );
        let operator_cut = doc(
            &format!(
                concat!(
                    "- My last prompt was duplicated again. See `- 🟡 [#subagent:a#1] {0}` + ",
                    "`- 🟡 [#subagent:b#1] {1}`.\n",
                    "- 🟡 [#subagent:a#1] {0}\n",
                    "- 🟡 [#subagent:b#1] {1}\n",
                ),
                ROW_A, ROW_B,
            ),
            "- [#existing] Existing item\n",
        );

        let (neutralized, scope) =
            neutralize_stale_operator_typing_snapshots(&base, &captured, &operator_cut)
                .expect("the captured queue branch is operator text modulo claim projection");
        assert_eq!(scope.to_pairs(), vec![("queue".to_string(), 0)]);
        assert_eq!(
            neutralized,
            doc(
                PARENT,
                "- [#existing] Existing item\n- [#agent] Agent backlog patch\n",
            ),
        );

        let rebased =
            rebase_retained_target_over_editor_cut(&base, &captured, &operator_cut).unwrap();
        assert_eq!(
            rebased,
            doc(
                &format!(
                    concat!(
                        "- My last prompt was duplicated again. See `- 🟡 [#subagent:a#1] {0}` + ",
                        "`- 🟡 [#subagent:b#1] {1}`.\n",
                        "- 🟡 [#subagent:a#1] {0}\n",
                        "- 🟡 [#subagent:b#1] {1}\n",
                    ),
                    ROW_A, ROW_B,
                ),
                "- [#existing] Existing item\n- [#agent] Agent backlog patch\n",
            ),
            "the operator fork stays exact, each claimed row stays singular, and the agent backlog op lands",
        );
        assert_eq!(rebased.matches(ROW_A).count(), 2, "{rebased}");
        assert_eq!(rebased.matches(ROW_B).count(), 2, "{rebased}");
    }

    #[test]
    fn typingdupe_a_real_agent_todo_edit_is_never_neutralized() {
        let base = typingdupe_doc(TYPINGDUPE_LIVE, TYPINGDUPE_MID);
        let cut = typingdupe_doc(TYPINGDUPE_LIVE, TYPINGDUPE_FINISHED);
        // The agent checks the Todo off: a removal the operator did not make.
        let checked = typingdupe_doc(TYPINGDUPE_LIVE, TYPINGDUPE_MID).replace(
            "- [ ] [#automationapiquestions]",
            "- [x] [#automationapiquestions]",
        );
        assert_eq!(
            neutralize_stale_operator_typing_snapshots(&base, &checked, &cut),
            None
        );
        // The agent adds its own line: not a prefix of anything the operator typed.
        let added = typingdupe_doc(
            TYPINGDUPE_LIVE,
            &format!("{TYPINGDUPE_MID}    - agent: see #pmsyncstillopen\n"),
        );
        assert_eq!(
            neutralize_stale_operator_typing_snapshots(&base, &added, &cut),
            None
        );
        // The operator did not touch the Todo: nothing is attributable to typing.
        assert_eq!(
            neutralize_stale_operator_typing_snapshots(&base, &added, &base),
            None
        );
        let rebased = rebase_retained_target_over_editor_cut(&base, &checked, &cut).unwrap();
        assert!(
            rebased.contains("- [x] [#automationapiquestions]"),
            "{rebased}"
        );
        assert_eq!(rebased.matches(TYPINGDUPE_FINISHED).count(), 1, "{rebased}");
    }

    #[test]
    fn typingdupe_retained_base_advances_only_over_components_the_chain_never_wrote() {
        let chain_base = typingdupe_doc(TYPINGDUPE_LIVE, TYPINGDUPE_MID);
        let chain_target = typingdupe_doc(TYPINGDUPE_STRUCK, TYPINGDUPE_MID);
        // The successor was derived over a newer cut: the operator typed on,
        // and a reconnecting editor may still lack the chain's queue strike.
        let current_cut = typingdupe_doc(TYPINGDUPE_STRUCK, TYPINGDUPE_SNAPSHOT);
        assert_eq!(
            advance_retained_base_over_untouched_components(
                &chain_base,
                &chain_target,
                &current_cut
            ),
            Some(typingdupe_doc(TYPINGDUPE_LIVE, TYPINGDUPE_SNAPSHOT)),
            "Todo takes the current cut; the queue the chain wrote keeps the original base"
        );
        // The cut does not show the chain's strike yet, and the
        // operator typed a row into the queue the chain wrote. The cut's queue
        // holds no agent op, so the whole base takes the cut.
        let typed_queue = format!("{TYPINGDUPE_LIVE}- 📥 #rebase\n");
        let unapplied_cut = typingdupe_doc(&typed_queue, TYPINGDUPE_SNAPSHOT);
        assert_eq!(
            advance_retained_base_over_untouched_components(
                &chain_base,
                &chain_target,
                &unapplied_cut
            ),
            Some(unapplied_cut.clone()),
            "an unapplied chain component takes the cut, so the operator's row is base text"
        );
        // The chain removed a row the cut no longer holds: that half of the
        // change is visible, so the queue keeps the original base.
        let removed_cut = typingdupe_doc("- 📥 #rebase\n", TYPINGDUPE_SNAPSHOT);
        assert_eq!(
            advance_retained_base_over_untouched_components(
                &chain_base,
                &chain_target,
                &removed_cut
            ),
            Some(typingdupe_doc(TYPINGDUPE_LIVE, TYPINGDUPE_SNAPSHOT)),
        );
        // A chain that rewrote the framing is not component-scoped: no advance.
        let reframed = chain_target.replace("agent_doc_format: template", "agent_doc_format: x");
        assert_eq!(
            advance_retained_base_over_untouched_components(&chain_base, &reframed, &current_cut),
            None
        );
    }

    /// `#q-7f92b345a50c` fixture: a session document whose `agent:run` queue the
    /// operator is typing a new row into, with the agent's response in the
    /// exchange.
    fn lineagedup_doc(exchange: &str, run_tail: &str) -> String {
        format!(
            concat!(
                "---\nagent_doc_format: template\n---\n\n",
                "<!-- agent:exchange patch=append -->\n",
                "❯ Should we rename /games?\n",
                "{}",
                "<!-- /agent:exchange -->\n\n",
                "## scratch <!-- agent:run id=\"scratch\" subagents keep go -->\n",
                "- ### ~~Should we deprecate `/games/{{id}}` with `/apps/{{id}}`? [#q-c41e44ccd5a4]~~\n",
                "- 🙋 [#q-c41e44ccd5a4] follow-up: operator: confirm \"keep `/games`\". [operator-verify]\n",
                "{}",
                "<!-- /agent:run -->\n",
            ),
            exchange, run_tail,
        )
    }
    /// The operator's keystroke cut: `apps` mistyped `appss`, then a space.
    const LINEAGEDUP_TYPO_CUT: &str = "- Haiven's db has an apps table, but the public route is games. Haiven is primarily for games. Non-game apps are possible but not necessarily supported. Should we unify the appss \n";
    /// The finished row: the operator backspaced the stray `s` and typed on.
    const LINEAGEDUP_FINISHED: &str = "- Haiven's db has an apps table, but the public route is games. Haiven is primarily for games. Non-game apps are possible but not necessarily supported. Should we unify the apps table name with the /games route?\n";
    const LINEAGEDUP_RESPONSE: &str = "Keep `/games`.\n";

    /// Live 2026-12-06 13:15:10-13:15:26Z (`haiven-dev` `sdk-dev.md`,
    /// `#q-7f92b345a50c`): the legacy `serialized_atomic_write` rebased the
    /// agent's response target, derived over the editor cut holding the
    /// operator's `…unify the appss ` keystroke cut, from the disk projection
    /// (no row yet) over the newer cut holding the finished row. The stray
    /// `s` the operator later backspaced made the snapshot no prefix of the
    /// finished row, so neither typing guard recognized it and the rebase
    /// kept both rows (`crdt_cp_write … content_len=965359`, the relay cut
    /// plus the 180-byte snapshot row).
    #[test]
    fn lineagedup_backspaced_typo_snapshot_is_not_rebased_beside_the_finished_row() {
        let disk_base = lineagedup_doc("", "");
        let agent_target = lineagedup_doc(LINEAGEDUP_RESPONSE, LINEAGEDUP_TYPO_CUT);
        let editor_cut = lineagedup_doc("", LINEAGEDUP_FINISHED);

        let rebased =
            rebase_agent_candidate_over_editor_cut(&disk_base, &agent_target, &editor_cut).unwrap();
        assert_eq!(
            rebased,
            lineagedup_doc(LINEAGEDUP_RESPONSE, LINEAGEDUP_FINISHED),
            "one finished row and the agent's response:\n{rebased}"
        );
        let retained =
            rebase_retained_target_over_editor_cut(&disk_base, &agent_target, &editor_cut).unwrap();
        assert_eq!(
            retained,
            lineagedup_doc(LINEAGEDUP_RESPONSE, LINEAGEDUP_FINISHED),
            "{retained}"
        );
    }

    /// The same keystroke cut beside a real agent op in the run queue (the
    /// follow-up struck): the component carries the agent's op, so the row
    /// guard, not the component guard, drops the stale cut.
    #[test]
    fn lineagedup_backspaced_typo_snapshot_beside_an_agent_queue_op_is_dropped_by_row() {
        const FOLLOW_UP: &str = "- 🙋 [#q-c41e44ccd5a4] follow-up: operator: confirm \"keep `/games`\". [operator-verify]\n";
        const STRUCK: &str = "- ~~🙋 [#q-c41e44ccd5a4] follow-up: operator: confirm \"keep `/games`\". [operator-verify]~~\n";
        let disk_base = lineagedup_doc("", "");
        let agent_target =
            lineagedup_doc(LINEAGEDUP_RESPONSE, LINEAGEDUP_TYPO_CUT).replacen(FOLLOW_UP, STRUCK, 1);
        let editor_cut = lineagedup_doc("", LINEAGEDUP_FINISHED);
        assert!(
            neutralize_stale_operator_typing_snapshots(&disk_base, &agent_target, &editor_cut)
                .is_none(),
            "precondition: the run component carries the agent's strike"
        );
        let stale = neutralize_stale_queue_row_copies(&disk_base, &agent_target, &editor_cut)
            .expect("the keystroke cut is a stale copy of the finished row");
        assert_eq!(stale.reverted, 1);

        let rebased =
            rebase_agent_candidate_over_editor_cut(&disk_base, &agent_target, &editor_cut).unwrap();
        assert_eq!(
            rebased,
            lineagedup_doc(LINEAGEDUP_RESPONSE, LINEAGEDUP_FINISHED).replacen(FOLLOW_UP, STRUCK, 1),
            "the strike and response land, and the finished row exists once:\n{rebased}"
        );
    }

    /// `#q-409fe052d204` fixture: the operator's `pull/495` tree in the run
    /// queue as the agent's target saw it (the keystroke cut) and as the
    /// operator finished it.
    const DUPPROMPT_URL: &str = "https://github.com/haiven-dev/haiven-sdk/pull/496";
    fn dupprompt_cut_tail() -> String {
        format!(
            "- ### https://github.com/haiven-dev/haiven-sdk/pull/495\n  - Can we merge in {DUPPROMPT_URL} and close {DUPPROMPT_URL} \n"
        )
    }
    fn dupprompt_finished_tail() -> String {
        format!(
            "- ### https://github.com/haiven-dev/haiven-sdk/pull/495\n  - %% fix(release): plan a multi-commit rebase merge and read the integration branch %%\n  - Can we merge in {DUPPROMPT_URL} into haiven-sdk#495 and close {DUPPROMPT_URL}?\n"
        )
    }

    /// Live 2026-12-11 07:13:04-07:13:41Z (`haiven-dev` `sdk-dev.md`,
    /// `#q-409fe052d204`): the legacy `serialized_atomic_write` derived its
    /// target over the cut `  - Can we merge in <#496> and close <#496> `.
    /// While it retried (`compare_and_swap_raced`), the operator inserted
    /// ` into haiven-sdk#495` in the MIDDLE of the row, typed `?` and deleted
    /// the trailing space. The cut is no prefix of the finished row and
    /// abandoned no short tail, so neither typing guard recognized it and the
    /// write added it back as a second row (`crdt_cp_write …
    /// content_len=1923911`: exactly the cut row's 131 bytes over the relay
    /// text), which then dispatched as a duplicate prompt.
    #[test]
    fn dupprompt_mid_row_revised_cut_is_not_rebased_beside_the_finished_row() {
        let disk_base = lineagedup_doc("", "");
        let agent_target = lineagedup_doc(LINEAGEDUP_RESPONSE, &dupprompt_cut_tail());
        let editor_cut = lineagedup_doc("", &dupprompt_finished_tail());

        let rebased =
            rebase_agent_candidate_over_editor_cut(&disk_base, &agent_target, &editor_cut).unwrap();
        assert_eq!(
            rebased,
            lineagedup_doc(LINEAGEDUP_RESPONSE, &dupprompt_finished_tail()),
            "one finished row and the agent's response:\n{rebased}"
        );
        let retained =
            rebase_retained_target_over_editor_cut(&disk_base, &agent_target, &editor_cut).unwrap();
        assert_eq!(
            retained,
            lineagedup_doc(LINEAGEDUP_RESPONSE, &dupprompt_finished_tail()),
            "{retained}"
        );
    }

    /// The same mid-row revision beside a real agent op in the run queue:
    /// the row guard, not the component guard, drops the stale cut.
    #[test]
    fn dupprompt_mid_row_revised_cut_beside_an_agent_queue_op_is_dropped_by_row() {
        const FOLLOW_UP: &str = "- 🙋 [#q-c41e44ccd5a4] follow-up: operator: confirm \"keep `/games`\". [operator-verify]\n";
        const STRUCK: &str = "- ~~🙋 [#q-c41e44ccd5a4] follow-up: operator: confirm \"keep `/games`\". [operator-verify]~~\n";
        let disk_base = lineagedup_doc("", "");
        let agent_target = lineagedup_doc(LINEAGEDUP_RESPONSE, &dupprompt_cut_tail())
            .replacen(FOLLOW_UP, STRUCK, 1);
        let editor_cut = lineagedup_doc("", &dupprompt_finished_tail());
        assert!(
            neutralize_stale_operator_typing_snapshots(&disk_base, &agent_target, &editor_cut)
                .is_none(),
            "precondition: the run component carries the agent's strike"
        );
        let stale = neutralize_stale_queue_row_copies(&disk_base, &agent_target, &editor_cut)
            .expect("the keystroke cut is a stale copy of the finished row");
        assert_eq!(stale.reverted, 1);

        let rebased =
            rebase_agent_candidate_over_editor_cut(&disk_base, &agent_target, &editor_cut).unwrap();
        assert_eq!(
            rebased,
            lineagedup_doc(LINEAGEDUP_RESPONSE, &dupprompt_finished_tail())
                .replacen(FOLLOW_UP, STRUCK, 1),
            "the strike and response land, and the finished row exists once:\n{rebased}"
        );
    }

    /// A revision may insert text anywhere in the row, not only replace a
    /// short tail; the evidence is that the cut survives in the finished row
    /// as long in-order runs.
    #[test]
    fn dupprompt_revised_typing_cut_accepts_mid_row_insertions_only_with_long_surviving_runs() {
        let cut = format!("- Can we merge in {DUPPROMPT_URL} and close {DUPPROMPT_URL}");
        let finished = format!(
            "- Can we merge in {DUPPROMPT_URL} into haiven-sdk#495 and close {DUPPROMPT_URL}?"
        );
        assert!(revised_typing_cut(&cut, &finished, 0));
        // With its trailing space, and with a typo also corrected mid-row.
        assert!(revised_typing_cut(&format!("{cut} "), &finished, 0));
        assert!(revised_typing_cut(
            &cut.replace("merge in", "merg in"),
            &finished,
            0
        ));
        // An agent marker anywhere in the abandoned text is the agent's.
        assert!(!revised_typing_cut(
            &cut.replace(" and close", " [#q-1] and close"),
            &finished,
            0
        ));
        // A row that keeps only the carried-over base prefix plus scattered
        // coincidental characters is not a cut of the finished row.
        let row = "- Check the release notes for the SDK packages";
        assert!(!revised_typing_cut(
            &format!("{row} (done)"),
            &format!("{row} and the docs site"),
            typing_anchor_chars(&format!("{row} (done)"), [row])
        ));
        // Text abandoned in two places is a rewrite, not one backspaced typo.
        assert!(!revised_typing_cut(
            &cut.replace("merge in", "merge on")
                .replace(" and close", " or close"),
            &finished,
            0
        ));
        // A rewrite of the middle is not a revision.
        assert!(!revised_typing_cut(
            &format!(
                "- Can we merge in {DUPPROMPT_URL} after we rebase the whole release train and close {DUPPROMPT_URL}"
            ),
            &finished,
            0
        ));
    }

    /// The revision rule needs the shared prefix to be the operator's typing:
    /// an agent suffix on a base row, a marker in the abandoned tail, a long
    /// rewrite, or a short coincidental prefix is never a keystroke cut.
    #[test]
    fn lineagedup_revised_typing_cut_requires_operator_typing_in_the_shared_prefix() {
        let finished = LINEAGEDUP_FINISHED.trim_end();
        let typo = LINEAGEDUP_TYPO_CUT.trim_end();
        assert!(revised_typing_cut(typo, finished, 0));
        // Typed past the typo, then backspaced several characters.
        assert!(revised_typing_cut(
            &format!("{}s tabl", &finished[..finished.find(" table").unwrap()]),
            finished,
            0
        ));
        // A plain prefix is the existing typed-on rule, not a revision.
        assert!(!revised_typing_cut(&finished[..40], finished, 0));
        // The agent appended to a base row the operator extended.
        let row = "- Check the release notes for the SDK packages";
        let agent = format!("{row} (done)");
        let operator = format!("{row} and the docs site");
        assert!(!revised_typing_cut(
            &agent,
            &operator,
            typing_anchor_chars(&agent, [row])
        ));
        // The agent's new value for a base field the operator also changed.
        let status = "- **Status:** reported";
        assert!(!revised_typing_cut(
            status,
            "- **Status:** lost",
            typing_anchor_chars(status, ["- **Status:** running"])
        ));
        // A binary marker in the abandoned tail is the agent's.
        assert!(!revised_typing_cut(
            &format!("{} [#q-1]", &finished[..120]),
            finished,
            0
        ));
        // A long abandoned tail is a rewrite, not a typo.
        assert!(!revised_typing_cut(
            &format!("{} should we rename the db table", &finished[..150]),
            finished,
            0
        ));
        // A short coincidental prefix (`- o` / `- only`) proves nothing.
        assert!(!revised_typing_cut("- ok", "- only this", 0));
    }

    #[test]
    fn retainedprojectionclobber_retained_rebase_rolls_operator_edits_forward() {
        let rebased =
            rebase_retained_target_over_editor_cut(CLOBBER_BASE, CLOBBER_TARGET, CLOBBER_CUT)
                .unwrap();
        // The operator's frontmatter edit survives the agent's frontmatter
        // edit (field-wise merge, not "ours wins" on the whole block).
        assert!(rebased.contains("\nagent: grok\n"), "{rebased}");
        assert!(!rebased.contains("\nagent: claude\n"), "{rebased}");
        // ...and the agent's own frontmatter edit still applies.
        assert!(!rebased.contains("\nqueue: go\n"), "{rebased}");
        // Operator text in an interstitial both sides edited survives.
        assert!(
            rebased.contains("note b typed by the operator"),
            "{rebased}"
        );
        assert!(rebased.contains("note A"), "{rebased}");
        // The operator's queued work lands; the agent's consumed head does not.
        assert!(rebased.contains("- do [#second] operator queued this after the base"));
        assert!(
            !rebased.contains("- do [#first] first request"),
            "{rebased}"
        );
        assert_eq!(rebased.matches("retained response body").count(), 1);
        assert!(
            operator_lines_lost(CLOBBER_BASE, CLOBBER_TARGET, CLOBBER_CUT, &rebased).is_empty(),
            "{rebased}"
        );
    }

    #[test]
    fn retainedprojectionclobber_same_frontmatter_key_resolves_field_wise_to_the_operator() {
        // Both sides changed `queue:`. The frontmatter is reconciled field-wise
        // (`#fmreset`): the operator owns `queue`, and a text merge of the two
        // values must never splice them into one invalid scalar.
        let base = CLOBBER_BASE;
        let target = CLOBBER_BASE.replace("\nqueue: go\n", "\nqueue: stop\n");
        let cut = CLOBBER_BASE.replace("\nqueue: go\n", "\nqueue: start\n");
        let rebased = rebase_retained_target_over_editor_cut(base, &target, &cut).unwrap();
        let frontmatter = rebased.split("\n---\n").next().unwrap();
        assert!(frontmatter.contains("\nqueue: start"), "{rebased}");
        assert_eq!(frontmatter.matches("queue:").count(), 1, "{rebased}");
        assert!(!frontmatter.contains("stop"), "{rebased}");
    }

    #[test]
    fn empty_list_placeholder_is_not_lost_operator_text() {
        let base = "<!-- agent:queue -->\n- keep this row\n<!-- /agent:queue -->\n";
        let target = base;
        let cut = "<!-- agent:queue -->\n- keep this row\n- \n<!-- /agent:queue -->\n";
        let rebased = base;
        assert!(
            operator_lines_lost(base, target, cut, rebased).is_empty(),
            "a top-level empty bullet is not operator text"
        );
        let cut_real =
            "<!-- agent:queue -->\n- keep this row\n- operator note\n<!-- /agent:queue -->\n";
        assert_eq!(
            operator_lines_lost(base, target, cut_real, rebased),
            vec!["- operator note".to_string()]
        );
        let cleaned = rebase_retained_target_over_editor_cut(base, target, cut).unwrap();
        assert!(
            !cleaned.lines().any(|line| line.trim() == "-"),
            "retained rebase must not write the top-level placeholder back:\n{cleaned}"
        );
        assert!(cleaned.contains("- keep this row"));
    }

    /// `#blanksubitem`: a blank subitem the operator left under a row is
    /// operator structure. Losing it is lost operator text, and a retained
    /// rebase keeps it where it is.
    #[test]
    fn blank_subitem_is_operator_structure_through_retained_rebase() {
        let base = "<!-- agent:queue -->\n- keep this row\n<!-- /agent:queue -->\n";
        let target = base;
        let cut = "<!-- agent:queue -->\n- keep this row\n      - \n<!-- /agent:queue -->\n";
        assert_eq!(
            operator_lines_lost(base, target, cut, base),
            vec!["-".to_string()],
            "dropping the blank subitem loses operator structure"
        );
        let rebased = rebase_retained_target_over_editor_cut(base, target, cut).unwrap();
        assert!(
            rebased.contains("- keep this row\n      - \n"),
            "retained rebase must keep the blank subitem in place:\n{rebased}"
        );
    }

    #[test]
    fn retainedprojectionclobber_operator_lines_lost_counts_only_operator_added_lines() {
        // The agent target itself loses every operator line: exactly what a
        // whole-target overwrite of the cut would publish.
        assert_eq!(
            operator_lines_lost(CLOBBER_BASE, CLOBBER_TARGET, CLOBBER_CUT, CLOBBER_TARGET),
            vec![
                "agent: grok".to_string(),
                "note b typed by the operator".to_string(),
                "- do [#second] operator queued this after the base".to_string(),
            ],
        );
        // Lines the agent removed from the BASE are the agent's to remove.
        assert!(
            operator_lines_lost(CLOBBER_BASE, CLOBBER_TARGET, CLOBBER_BASE, CLOBBER_TARGET)
                .is_empty()
        );
        // A duplicate the operator typed is a second copy that must survive.
        let doubled = CLOBBER_CUT.replace("## Notes\n", "## Notes\n## Notes\n");
        assert_eq!(
            operator_lines_lost(CLOBBER_BASE, CLOBBER_TARGET, &doubled, CLOBBER_CUT),
            vec!["## Notes".to_string()],
        );
        // ...less a base copy the agent itself removed.
        let readded = CLOBBER_CUT.replace("note a\n", "note a\nnote a\n");
        assert!(
            operator_lines_lost(CLOBBER_BASE, CLOBBER_TARGET, &readded, CLOBBER_CUT).is_empty(),
            "the agent removed one base copy, so one operator copy is the full obligation"
        );
        // Binary-owned markers and blank lines are not operator text.
        let marked = CLOBBER_CUT.replace(
            "<!-- /agent:exchange -->",
            "<!-- agent:boundary:abc123 -->\n\n<!-- /agent:exchange -->",
        );
        assert!(operator_lines_lost(CLOBBER_BASE, CLOBBER_TARGET, &marked, CLOBBER_CUT).is_empty());
    }

    #[test]
    fn retainedprojectionclobber_retained_rebase_refuses_a_projection_that_drops_operator_text() {
        // Both sides rewrote the same exchange line. The component merge
        // resolves that conflict to the agent's line, so publishing the rebase
        // would delete the operator's rewrite from every replica and from disk.
        // The retained rebase refuses instead.
        let base = "---\nagent_doc_session: s1\n---\n\n# Doc\n\n<!-- agent:exchange -->\n### do x\n\nbody line\n<!-- /agent:exchange -->\n";
        let target = base.replace("\nbody line\n", "\nbody line agent\n");
        let cut = base.replace("\nbody line\n", "\nbody line operator\n");
        // The unguarded rebase is exactly the lossy projection the controller
        // used to apply.
        let unguarded = rebase_agent_candidate_over_editor_cut(base, &target, &cut).unwrap();
        assert!(!unguarded.contains("body line operator"), "{unguarded}");
        let error = rebase_retained_target_over_editor_cut(base, &target, &cut)
            .expect_err("a rebase that drops the operator's rewrite is refused");
        let loss = error
            .downcast_ref::<OperatorTextWouldBeLost>()
            .expect("the refusal is typed so the controller reports it");
        assert_eq!(loss.lines, vec!["body line operator".to_string()]);
    }

    #[test]
    fn retainedprojectionclobber_a_line_both_sides_edited_is_carried_when_merged() {
        // With a sibling item the merge combines both edits on the line; the
        // guard must accept that merged line rather than demand it verbatim.
        let base = "---\nagent_doc_session: s1\n---\n\n# Doc\n\n<!-- agent:todo -->\n- [ ] [#t1] write tests\n- [ ] [#t2] ship\n<!-- /agent:todo -->\n";
        let target = base.replace("- [ ] [#t1] write tests", "- [x] [#t1] write tests");
        let cut = base.replace(
            "- [ ] [#t1] write tests",
            "- [ ] [#t1] write tests and docs",
        );
        let rebased = rebase_retained_target_over_editor_cut(base, &target, &cut).unwrap();
        assert!(
            rebased.contains("- [x] [#t1] write tests and docs"),
            "{rebased}"
        );
        // The same merged line is NOT accepted when it is the agent's own line.
        assert_eq!(
            operator_lines_lost(base, &target, &cut, &target),
            vec!["- [ ] [#t1] write tests and docs".to_string()],
        );
    }

    #[test]
    fn semantic_repair_settlement_accepts_a_newer_canonical_editor_cut() {
        assert_eq!(
            decide_semantic_repair_settlement(false, false, true),
            SemanticRepairSettlement::AdvancedCanonicalAuthority,
        );
        assert_eq!(
            decide_semantic_repair_settlement(false, false, false),
            SemanticRepairSettlement::UnprovenAdvancedAuthority,
        );
    }

    #[test]
    fn semantic_repair_settlement_retries_only_when_the_defect_remains() {
        assert_eq!(
            decide_semantic_repair_settlement(true, true, false),
            SemanticRepairSettlement::ExactTarget,
            "exact convergence wins even when stale classifier evidence says retry",
        );
        assert_eq!(
            decide_semantic_repair_settlement(false, true, true),
            SemanticRepairSettlement::RepairStillPresent,
        );
    }

    fn complete_session_projection(body: &str) -> String {
        format!(
            "---\nagent_doc_session: test\n---\n\n<!-- agent:exchange patch=append -->\n{body}\n<!-- /agent:exchange -->\n\n<!-- agent:done -->\n<!-- /agent:done -->\n"
        )
    }

    #[test]
    fn exact_document_replay_coalesces_to_one_complete_projection() {
        let canonical = complete_session_projection("operator text");
        let replayed = canonical.repeat(2);

        let coalesced = coalesce_exact_document_replay(&replayed).unwrap();

        assert_eq!(coalesced.canonical, canonical);
        assert_eq!(coalesced.copies, 2);
        assert_eq!(coalesced.retained_additions, 0);
    }

    #[test]
    fn monotonic_document_replay_retains_live_lines_from_newer_projection() {
        let stale = complete_session_projection("operator text");
        let live = complete_session_projection(concat!(
            "operator text\n",
            "In the funding package, move the wire instructions above the notices.\n",
            "#spec-test-commit-push-deploy"
        ));
        let replayed = format!("{live}{stale}");

        let coalesced = coalesce_exact_document_replay(&replayed).unwrap();

        assert_eq!(coalesced.canonical, live);
        assert_eq!(coalesced.copies, 2);
        assert_eq!(coalesced.retained_additions, 2);
    }

    #[test]
    fn monotonic_document_replay_rejects_divergent_complete_copies() {
        let first = complete_session_projection("operator text\nfirst independent edit");
        let second = complete_session_projection("operator text\nsecond independent edit");

        assert!(coalesce_exact_document_replay(&format!("{first}{second}")).is_none());
    }

    #[test]
    fn exact_document_replay_coalesces_repeated_dual_delivery() {
        let canonical = complete_session_projection("operator text");
        let replayed = canonical.repeat(4);

        let coalesced = coalesce_exact_document_replay(&replayed).unwrap();

        assert_eq!(coalesced.canonical, canonical);
        assert_eq!(coalesced.copies, 4);
    }

    #[test]
    fn exact_document_replay_rejects_nonidentical_or_non_session_content() {
        let canonical = complete_session_projection("operator text");
        assert!(
            coalesce_exact_document_replay(&format!("{canonical}{canonical}new typing")).is_none()
        );
        assert!(
            coalesce_exact_document_replay("ordinary repetition\nordinary repetition\n").is_none()
        );
    }

    #[test]
    fn direct_disk_fallback_refusal_tracks_live_editor_authority() {
        assert!(
            !editor_authority_blocks_disk_write(false),
            "no reliable-sync authority + dead socket must allow the disk fallback"
        );
        assert!(
            editor_authority_blocks_disk_write(true),
            "durably live editor + answering socket must fail closed"
        );
        assert!(
            !editor_authority_blocks_disk_write(false),
            "answering socket without reliable-sync authority must allow the disk fallback"
        );
    }

    #[test]
    fn attached_editor_on_dead_socket_retains_authority() {
        // Transport loss is recoverable. Demoting here would resurrect disk-only
        // queue entries over the operator's unsaved Lazily intent.
        assert!(
            editor_authority_blocks_disk_write(true),
            "durably live editor + dead socket must pause until transport recovers"
        );
        assert!(
            editor_authority_blocks_disk_write(true),
            "durably live editor + answering socket must protect editor authority"
        );
    }

    fn identity_normalize(text: &str) -> String {
        text.to_string()
    }

    fn drift_baseline() -> String {
        concat!(
            "---\nsession: test\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ do #fix\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue go -->\n",
            "- do [#fix]\n",
            "<!-- /agent:queue -->\n",
        )
        .to_string()
    }

    fn drift_content_ours() -> String {
        concat!(
            "---\nsession: test\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ do #fix\n",
            "### Re: do #fix — opus-4-8\n\n",
            "Implemented the fix and verified it end to end. The response body is long\n",
            "enough to make the missing-response wedge shape unambiguous for the\n",
            "recovery discriminator under test here.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue go -->\n",
            "- do [#fix]\n",
            "<!-- /agent:queue -->\n",
        )
        .to_string()
    }

    fn doc_with_exchange(exchange: &str, queue: &str) -> String {
        format!(
            "# Plan\n\n<!-- agent:exchange -->\n{exchange}<!-- /agent:exchange -->\n\n<!-- agent:queue -->\n{queue}<!-- /agent:queue -->\n"
        )
    }

    #[test]
    fn normalize_patch_content_empty_prefix_lines_passthrough() {
        let patch_content = "some line\nanother line\n";

        assert_eq!(normalize_patch_content(patch_content, &[]), patch_content);
    }

    #[test]
    fn normalize_patch_content_counts_duplicate_targets() {
        let patch_content = "repeat target\nrepeat target\nrepeat target\n";
        let prefix_lines = vec!["repeat target".to_string(), "repeat target".to_string()];

        assert_eq!(
            normalize_patch_content(patch_content, &prefix_lines),
            "❯ repeat target\n❯ repeat target\nrepeat target\n"
        );
    }

    #[test]
    fn normalize_patch_content_keeps_already_prefixed_lines_idempotent() {
        let patch_content = "❯ already prefixed\nnot prefixed\n";
        let prefix_lines = vec!["already prefixed".to_string(), "not prefixed".to_string()];

        assert_eq!(
            normalize_patch_content(patch_content, &prefix_lines),
            "❯ already prefixed\n❯ not prefixed\n"
        );
    }

    #[test]
    fn normalize_patch_content_preserves_plain_response_lines_after_prompt() {
        let patch_content = "Verification:\nuser directive\n";
        let prefix_lines = vec!["Verification:".to_string(), "user directive".to_string()];

        assert_eq!(
            normalize_patch_content(patch_content, &prefix_lines),
            "Verification:\n❯ user directive\n"
        );
    }

    #[test]
    fn normalize_patch_content_preserves_missing_trailing_newline() {
        let patch_content = "target line";
        let prefix_lines = vec!["target line".to_string()];

        assert_eq!(
            normalize_patch_content(patch_content, &prefix_lines),
            "❯ target line"
        );
    }

    #[test]
    fn response_already_in_current_detects_plugin_applied() {
        let base = "\
<!-- agent:exchange patch=append -->
User prompt here.
<!-- /agent:exchange -->
";
        let content_ours = "\
<!-- agent:exchange patch=append -->
User prompt here.
### Re: answer — opus-4-6
This is the agent response.
With multiple lines.
<!-- /agent:exchange -->
";
        let content_current = "\
<!-- agent:exchange patch=append -->
User prompt here.
User added this line.
### Re: answer — opus-4-6
This is the agent response.
With multiple lines.
<!-- /agent:exchange -->
";
        assert!(
            response_already_in_current(base, content_ours, content_current),
            "should detect plugin-applied response"
        );
    }

    #[test]
    fn response_already_in_current_rejects_partial_line_overlap() {
        let base = "\
<!-- agent:exchange patch=append -->
User prompt here.
<!-- /agent:exchange -->
";
        let content_ours = "\
<!-- agent:exchange patch=append -->
User prompt here.
### Re: answer — gpt-5
Done.
<!-- /agent:exchange -->
";
        let content_current = "\
<!-- agent:exchange patch=append -->
User prompt here.
Done.
<!-- /agent:exchange -->
";
        assert!(
            !response_already_in_current(base, content_ours, content_current),
            "a shared response body line is not proof that the response delta was applied"
        );
    }

    #[test]
    fn response_already_in_current_accepts_normalized_delta_with_bare_prompt() {
        let base = "\
<!-- agent:exchange patch=append -->
do #ipcd
<!-- /agent:exchange -->
";
        let content_ours = "\
<!-- agent:exchange patch=append -->
❯ do #ipcd
### Re: #ipcd — gpt-5

Implemented.
<!-- /agent:exchange -->
";
        let content_current = "\
<!-- agent:exchange patch=append -->
do #ipcd
while typing next prompt
### Re: #ipcd — gpt-5

Implemented.
<!-- /agent:exchange -->
";
        assert!(
            response_already_in_current(base, content_ours, content_current),
            "the response hunk should be detected even when prompt-prefix normalization differs"
        );
    }

    #[test]
    fn response_already_in_current_false_when_not_applied() {
        let base = "\
<!-- agent:exchange patch=append -->
User prompt here.
<!-- /agent:exchange -->
";
        let content_ours = "\
<!-- agent:exchange patch=append -->
User prompt here.
### Re: answer — opus-4-6
This is the agent response.
With multiple lines.
<!-- /agent:exchange -->
";
        let content_current = "\
<!-- agent:exchange patch=append -->
User prompt here.
User typed something new.
<!-- /agent:exchange -->
";
        assert!(
            !response_already_in_current(base, content_ours, content_current),
            "should not detect when plugin hasn't applied"
        );
    }

    #[test]
    fn response_already_in_current_false_when_no_exchange() {
        let base = "No components here.";
        let content_ours = "No components here either.";
        let content_current = "Still no components.";
        assert!(
            !response_already_in_current(base, content_ours, content_current),
            "should return false when no exchange components"
        );
    }

    #[test]
    fn response_already_in_current_false_when_no_changes() {
        let base = "\
<!-- agent:exchange patch=append -->
Same content.
<!-- /agent:exchange -->
";
        assert!(
            !response_already_in_current(base, base, base),
            "should return false when ours equals base"
        );
    }

    #[test]
    fn new_agent_response_headings_returns_candidate_exchange_headings_missing_from_base() {
        let base = doc_with_exchange(
            "❯ do #old\n### Re: do #old - gpt-5\n\nOld response.\n",
            "### Re: queue text is not exchange\n",
        );
        let candidate = doc_with_exchange(
            concat!(
                "❯ do #old\n",
                "### Re: do #old - gpt-5\n\n",
                "Old response.\n",
                "  ### Re: do #new - gpt-5\n\n",
                "New response.\n",
                "### Re: do #second - gpt-5\n\n",
                "Second response.\n",
            ),
            "### Re: queue text is not exchange\n",
        );

        assert_eq!(
            new_agent_response_headings(&base, &candidate),
            vec![
                "### Re: do #new - gpt-5".to_string(),
                "### Re: do #second - gpt-5".to_string(),
            ]
        );
    }

    #[test]
    fn visible_write_contains_latest_response_uses_latest_exchange_block() {
        let target = doc_with_exchange(
            concat!(
                "❯ do #old\n",
                "### Re: do #old - gpt-5\n\n",
                "Old response.\n",
                "### Re: do #latest - gpt-5\n\n",
                "Latest response.\n",
                "<!-- agent:boundary: next -->\n",
                "❯ do #next\n",
            ),
            "",
        );
        let ack_with_latest =
            doc_with_exchange("### Re: do #latest - gpt-5\n\nLatest response.\n", "");
        let ack_with_old = doc_with_exchange("### Re: do #old - gpt-5\n\nOld response.\n", "");

        assert!(visible_write_contains_latest_response(
            &ack_with_latest,
            &target
        ));
        assert!(!visible_write_contains_latest_response(
            &ack_with_old,
            &target
        ));
    }

    #[test]
    fn visible_write_contains_latest_response_allows_targets_without_response_heading() {
        let target = doc_with_exchange("❯ do #pending\nstill typing\n", "");

        assert!(visible_write_contains_latest_response("", &target));
    }

    #[test]
    fn visible_write_contains_latest_response_falls_back_to_whole_content_without_exchange() {
        let target = "### Re: loose response - gpt-5\n\nLoose response body.\n";

        assert!(visible_write_contains_latest_response(target, target));
        assert!(!visible_write_contains_latest_response(
            "### Re: other response - gpt-5\n\nOther body.\n",
            target,
        ));
    }

    #[test]
    fn response_converged_true_when_operator_edited_body_but_kept_heading() {
        // #adoc-live-prompt-drift-operator-edit: the operator edited the response
        // body before commit. The heading is present with a body, so the target is
        // converged — no editor repair required (must NOT wedge), even though the
        // agent's exact bytes are gone.
        let base = doc_with_exchange("❯ fold in the line\n", "");
        let candidate = doc_with_exchange(
            "❯ fold in the line\n### Re: folded draft — opus\n\nAgent's exact draft body.\n",
            "",
        );
        let operator_edited = doc_with_exchange(
            "❯ fold in the line\n### Re: folded draft — opus\n\nOperator's reworded body.\n",
            "",
        );

        assert!(
            response_converged_in_visible_target(&base, &candidate, &operator_edited),
            "operator body-edit with heading + body present is converged"
        );
        // The strict byte check is what used to wedge here.
        assert!(!visible_write_contains_latest_response(
            &candidate,
            &operator_edited
        ));
    }

    #[test]
    fn response_converged_false_when_heading_present_but_body_emptied() {
        let base = doc_with_exchange("❯ do #x\n", "");
        let candidate = doc_with_exchange("❯ do #x\n### Re: do #x — opus\n\nAgent body.\n", "");
        // Operator emptied the body (kept only the heading) → not converged, the
        // fail-closed repair path must still run.
        let emptied = doc_with_exchange("❯ do #x\n### Re: do #x — opus\n\n", "");

        assert!(!response_converged_in_visible_target(
            &base, &candidate, &emptied
        ));
    }

    #[test]
    fn response_converged_false_when_heading_missing() {
        let base = doc_with_exchange("❯ do #x\n", "");
        let candidate = doc_with_exchange("❯ do #x\n### Re: do #x — opus\n\nAgent body.\n", "");
        // Response never landed in the target (editor still shows only the prompt).
        let no_response = doc_with_exchange("❯ do #x\n", "");

        assert!(!response_converged_in_visible_target(
            &base,
            &candidate,
            &no_response
        ));
    }

    #[test]
    fn response_converged_falls_back_to_exact_check_without_new_heading() {
        // No NEW response heading this cycle → preserve prior exact-materialization
        // semantics.
        let base = doc_with_exchange("### Re: pre — opus\n\nOld.\n", "");
        let candidate = doc_with_exchange("### Re: pre — opus\n\nOld.\n", "");
        let target = doc_with_exchange("### Re: pre — opus\n\nOld.\n", "");

        assert!(response_converged_in_visible_target(
            &base, &candidate, &target
        ));
    }

    #[test]
    fn buffer_presents_reference_response_true_for_newer_operator_edit() {
        // Reference = proven visible-write content (carries the response). Buffer = a NEWER
        // operator buffer whose response body was edited. It still presents the
        // response heading with a body, so the stale ack can reconcile forward.
        let reference = doc_with_exchange("❯ prompt\n### Re: topic — opus\n\nAck body.\n", "");
        let newer = doc_with_exchange(
            "❯ prompt\n### Re: topic — opus\n\nOperator edited body, plus a happy-4th line.\n",
            "",
        );

        assert!(buffer_presents_reference_response(&reference, &newer));
    }

    #[test]
    fn buffer_presents_reference_response_false_when_response_dropped_from_newer_buffer() {
        let reference = doc_with_exchange("❯ prompt\n### Re: topic — opus\n\nAck body.\n", "");
        // Operator (or a bad merge) dropped the response entirely in the newer
        // buffer → must NOT reconcile forward (fail closed).
        let newer = doc_with_exchange("❯ prompt\n", "");

        assert!(!buffer_presents_reference_response(&reference, &newer));
    }

    #[test]
    fn operator_reconcile_step_continues_while_buffer_still_changing() {
        let reference = doc_with_exchange("❯ p\n### Re: t — opus\n\nBody.\n", "");
        let prev = doc_with_exchange("❯ p\n### Re: t — opus\n\nBod.\n", "");
        let curr = doc_with_exchange("❯ p\n### Re: t — opus\n\nBody edited.\n", "");
        assert_eq!(
            operator_reconcile_step(&reference, None, Some(&prev), &curr),
            OperatorReconcileStep::Continue,
            "a changed buffer means the operator is still editing"
        );
        // First read (no prev) is never stable.
        assert_eq!(
            operator_reconcile_step(&reference, None, None, &curr),
            OperatorReconcileStep::Continue
        );
    }

    #[test]
    fn operator_reconcile_step_accepts_stable_buffer_presenting_response() {
        let reference = doc_with_exchange("❯ p\n### Re: t — opus\n\nAgent body.\n", "");
        let settled = doc_with_exchange("❯ p\n### Re: t — opus\n\nOperator body, 4th.\n", "");
        assert_eq!(
            operator_reconcile_step(&reference, None, Some(&settled), &settled),
            OperatorReconcileStep::Accept(settled.clone()),
            "a stable buffer still presenting the response is adopted"
        );
    }

    #[test]
    fn operator_reconcile_step_fails_closed_when_stable_buffer_dropped_response() {
        let reference = doc_with_exchange("❯ p\n### Re: t — opus\n\nAgent body.\n", "");
        let dropped = doc_with_exchange("❯ p\n", "");
        assert_eq!(
            operator_reconcile_step(&reference, None, Some(&dropped), &dropped),
            OperatorReconcileStep::FailClosed,
            "a stable buffer that dropped the response must not be adopted"
        );
    }

    #[test]
    fn operator_reconcile_step_defers_when_canonical_is_still_pre_write() {
        let pre_write = doc_with_exchange("❯ p\n", "");
        let reference = doc_with_exchange("❯ p\n### Re: t — opus\n\nAgent body.\n", "");
        assert_eq!(
            operator_reconcile_step(&reference, Some(&pre_write), Some(&pre_write), &pre_write,),
            OperatorReconcileStep::CanonicalPending,
            "two equal stale reads do not prove that a newer buffer dropped the response"
        );
    }

    #[test]
    fn first_response_heading_returns_trimmed_first_re_heading() {
        let response = "preface\n  ### Re: do #fix - gpt-5\n\nBody.\n### Re: later\n";

        assert_eq!(
            first_response_heading(response).as_deref(),
            Some("### Re: do #fix - gpt-5")
        );
        assert_eq!(first_response_heading("no response heading"), None);
    }

    #[test]
    fn normalization_repair_candidate_matches_prefix_only_boundary_equivalent_repair() {
        let bad_state = "\
<!-- agent:exchange patch=append -->
do #norm
<!-- agent:boundary: old -->
### Re: do #norm — gpt-5

Working.
<!-- /agent:exchange -->
";
        let repaired = "\
<!-- agent:exchange patch=append -->
❯ do #norm
<!-- agent:boundary: new -->
### Re: do #norm — gpt-5

Working.
<!-- /agent:exchange -->
";
        let targets = vec!["do #norm".to_string()];

        assert!(normalization_repair_candidate_matches(
            bad_state, repaired, &targets
        ));
        assert!(!normalization_repair_candidate_matches(
            bad_state,
            repaired,
            &[]
        ));
        assert!(!normalization_repair_candidate_matches(
            bad_state,
            &repaired.replace("Working.", "Changed."),
            &targets
        ));
    }

    #[test]
    fn editorless_detached_disk_after_no_delivery_or_no_listener() {
        assert_eq!(
            decide_editorless_disk_fallback(true, false, 3, 3, false),
            EditorlessDiskFallbackDecision::DetachedDisk
        );
        assert_eq!(
            decide_editorless_disk_fallback(false, false, 0, 3, false),
            EditorlessDiskFallbackDecision::DetachedDisk
        );
        assert_eq!(
            decide_editorless_disk_fallback(true, true, 0, 3, true),
            EditorlessDiskFallbackDecision::ForceDiskNoEditor
        );
    }

    #[test]
    fn editorless_fail_closed_protects_live_editor_buffer() {
        assert_eq!(
            decide_editorless_disk_fallback(true, true, 5, 3, false),
            EditorlessDiskFallbackDecision::FailClosed
        );
        assert_eq!(
            decide_editorless_disk_fallback(true, false, 1, 3, false),
            EditorlessDiskFallbackDecision::FailClosed
        );
    }

    #[test]
    fn editorless_converges_via_healthy_editor() {
        assert_eq!(
            decide_editorless_disk_fallback(true, true, 0, 3, false),
            EditorlessDiskFallbackDecision::ConvergeViaEditor
        );
    }

    #[test]
    fn reconnect_buffer_in_sync_when_buffer_matches_disk() {
        assert_eq!(
            decide_reconnect_buffer(true, true, true),
            ReconnectBufferDecision::InSync
        );
        assert_eq!(
            decide_reconnect_buffer(true, false, false),
            ReconnectBufferDecision::InSync
        );
    }

    #[test]
    fn reconnect_buffer_rereads_provably_stale_committed_buffer() {
        assert_eq!(
            decide_reconnect_buffer(false, true, true),
            ReconnectBufferDecision::RereadDisk
        );
    }

    #[test]
    fn reconnect_buffer_keeps_unproven_divergent_buffer() {
        assert_eq!(
            decide_reconnect_buffer(false, true, false),
            ReconnectBufferDecision::KeepBuffer
        );
        assert_eq!(
            decide_reconnect_buffer(false, false, true),
            ReconnectBufferDecision::KeepBuffer
        );
    }

    #[test]
    fn visible_write_guard_defers_when_typing_never_settles() {
        let decision = decide_visible_write_after_typing(VisibleWriteTypingFacts {
            idle_reached: false,
            timeout_ms: 5_000,
        });

        assert_eq!(decision, VisibleWriteDecision::DeferActiveTyping);
    }

    #[test]
    fn visible_write_guard_allows_idle_writes() {
        let decision = decide_visible_write_after_typing(VisibleWriteTypingFacts {
            idle_reached: true,
            timeout_ms: 5_000,
        });

        assert_eq!(decision, VisibleWriteDecision::Apply);
    }

    #[test]
    fn visible_write_commit_candidate_requires_revision_applied_and_matching_hash() {
        let proven = VisibleWriteCommitCandidateFacts {
            commit_candidate_hash: "abc".into(),
            applied_commit_candidate_hash: Some("ABC".into()),
            model_revision: Some(7),
            editor_applied_observed: true,
        };
        assert_eq!(
            visible_write_commit_candidate_state(&proven),
            VisibleWriteCommitCandidateState::Proven
        );
        assert_eq!(
            decide_visible_write_commit_candidate(&proven),
            VisibleWriteCommitCandidateDecision::Proven
        );

        for facts in [
            VisibleWriteCommitCandidateFacts {
                commit_candidate_hash: "abc".into(),
                applied_commit_candidate_hash: None,
                model_revision: Some(7),
                editor_applied_observed: true,
            },
            VisibleWriteCommitCandidateFacts {
                commit_candidate_hash: "abc".into(),
                applied_commit_candidate_hash: Some("abc".into()),
                model_revision: Some(0),
                editor_applied_observed: true,
            },
            VisibleWriteCommitCandidateFacts {
                commit_candidate_hash: "abc".into(),
                applied_commit_candidate_hash: Some("def".into()),
                model_revision: Some(7),
                editor_applied_observed: true,
            },
            VisibleWriteCommitCandidateFacts {
                commit_candidate_hash: "abc".into(),
                applied_commit_candidate_hash: Some("abc".into()),
                model_revision: Some(7),
                editor_applied_observed: false,
            },
        ] {
            assert_eq!(
                decide_visible_write_commit_candidate(&facts),
                VisibleWriteCommitCandidateDecision::MissingProof
            );
        }
    }

    #[test]
    fn visible_write_commit_candidate_chart_requires_ordered_proof_facts() {
        assert_eq!(
            VisibleWriteCommitCandidateMachine::transition(
                VisibleWriteCommitCandidateState::AwaitingProof,
                VisibleWriteCommitCandidateEvent::CommitCandidateHashMatched,
            ),
            None
        );
        assert_eq!(
            VisibleWriteCommitCandidateMachine::transition(
                VisibleWriteCommitCandidateState::AwaitingProof,
                VisibleWriteCommitCandidateEvent::ModelRevisionSeen,
            ),
            Some(VisibleWriteCommitCandidateState::ModelRevisionObserved)
        );
        assert_eq!(
            VisibleWriteCommitCandidateMachine::transition(
                VisibleWriteCommitCandidateState::ModelRevisionObserved,
                VisibleWriteCommitCandidateEvent::EditorAppliedSeen,
            ),
            Some(VisibleWriteCommitCandidateState::ModelRevisionAndAppliedObserved)
        );
        assert_eq!(
            VisibleWriteCommitCandidateMachine::transition(
                VisibleWriteCommitCandidateState::ModelRevisionAndAppliedObserved,
                VisibleWriteCommitCandidateEvent::CommitCandidateHashMatched,
            ),
            Some(VisibleWriteCommitCandidateState::Proven)
        );
    }

    #[test]
    fn visible_write_materialized_carry_forward_requires_revision_and_matching_hashes() {
        let proven = VisibleWriteMaterializedCarryForwardFacts {
            commit_candidate_hash: "candidate".into(),
            proven_commit_candidate_hash: Some("CANDIDATE".into()),
            file_content_hash: "file".into(),
            proven_file_content_hash: Some("FILE".into()),
            live_buffer_hash: "live".into(),
            proven_live_buffer_hash: Some("LIVE".into()),
            model_revision: Some(3),
        };
        assert_eq!(
            visible_write_materialized_carry_forward_state(&proven),
            VisibleWriteMaterializedCarryForwardState::Proven
        );
        assert_eq!(
            decide_visible_write_materialized_carry_forward(&proven),
            VisibleWriteMaterializedCarryForwardDecision::Proven
        );

        for facts in [
            VisibleWriteMaterializedCarryForwardFacts {
                model_revision: Some(0),
                ..proven.clone()
            },
            VisibleWriteMaterializedCarryForwardFacts {
                proven_commit_candidate_hash: Some("other".into()),
                ..proven.clone()
            },
            VisibleWriteMaterializedCarryForwardFacts {
                proven_file_content_hash: Some("other".into()),
                ..proven.clone()
            },
            VisibleWriteMaterializedCarryForwardFacts {
                proven_live_buffer_hash: Some("other".into()),
                ..proven.clone()
            },
        ] {
            assert_eq!(
                decide_visible_write_materialized_carry_forward(&facts),
                VisibleWriteMaterializedCarryForwardDecision::MissingProof
            );
        }
    }

    #[test]
    fn reconcile_visible_write_remerges_foreign_append_then_lands_clean() {
        let base = "BASE";
        let foreign = "BASE+FOREIGN";
        let guard_calls = std::cell::RefCell::new(0usize);
        let recompute_calls = std::cell::RefCell::new(0usize);

        let guard =
            |_context: &&str, expected: &str, _payload: &String| -> Result<VisibleWriteReconcile> {
                let mut n = guard_calls.borrow_mut();
                *n += 1;
                if *n == 1 {
                    assert_eq!(expected, base);
                    Ok(VisibleWriteReconcile::DiskDrifted {
                        fresh_current: foreign.to_string(),
                    })
                } else {
                    assert_eq!(expected, foreign);
                    Ok(VisibleWriteReconcile::Clean)
                }
            };
        let recompute = |current: &str| -> Result<String> {
            *recompute_calls.borrow_mut() += 1;
            Ok(format!("{current}+RESPONSE"))
        };
        let fail_closed = |_context: &&str, _current: &str, _payload: &String| -> Result<()> {
            panic!("must not fail closed on reconcilable disk drift");
        };

        let (current, payload) = reconcile_visible_write(
            &"doc",
            base.to_string(),
            format!("{base}+RESPONSE"),
            3,
            guard,
            recompute,
            fail_closed,
        )
        .unwrap();

        assert_eq!(current, foreign);
        assert_eq!(payload, "BASE+FOREIGN+RESPONSE");
        assert_eq!(*guard_calls.borrow(), 2);
        assert_eq!(*recompute_calls.borrow(), 1);
    }

    #[test]
    fn reconcile_visible_write_falls_back_to_fail_closed_when_drift_never_settles() {
        let counter = std::cell::RefCell::new(0usize);
        let guard = |_context: &&str,
                     _expected: &str,
                     _payload: &String|
         -> Result<VisibleWriteReconcile> {
            let mut n = counter.borrow_mut();
            *n += 1;
            Ok(VisibleWriteReconcile::DiskDrifted {
                fresh_current: format!("drift-{n}"),
            })
        };
        let recompute = |current: &str| -> Result<String> { Ok(current.to_string()) };
        let fail_closed = |_context: &&str, _current: &str, _payload: &String| -> Result<()> {
            anyhow::bail!("document still changing");
        };

        let err = reconcile_visible_write(
            &"doc",
            "start".to_string(),
            "start".to_string(),
            3,
            guard,
            recompute,
            fail_closed,
        )
        .unwrap_err();

        assert!(err.to_string().contains("document still changing"));
        assert_eq!(*counter.borrow(), 3);
    }

    #[test]
    fn full_content_source_proof_matches_original_buffer_only() {
        let proof = FullContentSourceProof::from_content("before");
        let utf8_proof = FullContentSourceProof::from_content("before ❯");

        assert!(proof.matches_current("before"));
        assert!(!proof.matches_current("before\nlive prompt"));
        assert!(!proof.matches_current("beforE"));
        assert_eq!(utf8_proof.expected_content_len, "before ❯".len());
        assert!(utf8_proof.expected_content_len > "before ❯".chars().count());
    }

    #[test]
    fn full_content_visible_replacement_blocks_stale_source_buffer() {
        let proof = FullContentSourceProof::from_content("before");
        let decision = decide_full_content_visible_replacement("before\nlive prompt", Some(&proof));

        assert_eq!(
            decision,
            FullContentVisibleReplacementDecision::RejectStaleSourceBuffer
        );
    }

    #[test]
    fn full_content_scope_rejects_template_frontmatter() {
        let template_format = "---\nagent_doc_format: template\n---\nplain\n";
        let stream_mode = "---\nagent_doc_mode: stream\n---\nplain\n";

        assert_eq!(
            full_content_scope_rejection_reason(&[Some(template_format)]),
            Some(FullContentScopeRejection::TemplateFrontmatter)
        );
        assert_eq!(
            full_content_scope_rejection_reason(&[Some(stream_mode)]),
            Some(FullContentScopeRejection::TemplateFrontmatter)
        );
    }

    #[test]
    fn full_content_scope_rejects_agent_component_markers() {
        let target = "plain\n";
        let source = "<!-- agent:exchange -->\nbody\n<!-- /agent:exchange -->\n";

        assert_eq!(
            full_content_scope_rejection_reason(&[Some(target), Some(source), None]),
            Some(FullContentScopeRejection::AgentComponentMarkers)
        );
    }

    #[test]
    fn full_content_scope_allows_plain_documents() {
        assert_eq!(
            full_content_scope_rejection_reason(&[Some("plain\n"), None, Some("other\n")]),
            None
        );
    }

    #[test]
    fn whole_buffer_table_observes_disabled_full_content() {
        let decision = decide_whole_buffer_delivery(WholeBufferAuthorityFacts {
            delivery: WholeBufferDelivery::FullContentEditorIpc,
            authority: WholeBufferAuthority::ReliableSyncOperatorText,
            source_buffer_matches: true,
            scope_rejection: None,
            enabled: false,
        });

        assert_eq!(decision.action, WholeBufferDeliveryAction::ObserveOnly);
        assert_eq!(decision.reason, "disabled_by_default");
    }

    #[test]
    fn whole_buffer_table_rejects_stale_source_before_authority() {
        let decision = decide_whole_buffer_delivery(WholeBufferAuthorityFacts {
            delivery: WholeBufferDelivery::FullContentEditorIpc,
            authority: WholeBufferAuthority::ReliableSyncOperatorText,
            source_buffer_matches: false,
            scope_rejection: None,
            enabled: false,
        });

        assert_eq!(decision.action, WholeBufferDeliveryAction::Reject);
        assert_eq!(decision.reason, "stale_source_buffer");
    }

    #[test]
    fn whole_buffer_table_allows_visible_write_through_only_with_operator_authority() {
        let allowed = decide_whole_buffer_delivery(WholeBufferAuthorityFacts {
            delivery: WholeBufferDelivery::VisibleWriteDiskWriteThrough,
            authority: WholeBufferAuthority::ReliableSyncOperatorText,
            source_buffer_matches: true,
            scope_rejection: None,
            enabled: true,
        });
        let blocked = decide_whole_buffer_delivery(WholeBufferAuthorityFacts {
            delivery: WholeBufferDelivery::VisibleWriteDiskWriteThrough,
            authority: WholeBufferAuthority::None,
            source_buffer_matches: true,
            scope_rejection: None,
            enabled: true,
        });

        assert_eq!(allowed.action, WholeBufferDeliveryAction::Apply);
        assert_eq!(blocked.action, WholeBufferDeliveryAction::Reject);
        assert_eq!(blocked.reason, "missing_operator_text_authority");
    }

    #[test]
    fn whole_buffer_table_rejects_visible_write_through_stale_source() {
        let decision = decide_whole_buffer_delivery(WholeBufferAuthorityFacts {
            delivery: WholeBufferDelivery::VisibleWriteDiskWriteThrough,
            authority: WholeBufferAuthority::ReliableSyncOperatorText,
            source_buffer_matches: false,
            scope_rejection: None,
            enabled: true,
        });

        assert_eq!(decision.action, WholeBufferDeliveryAction::Reject);
        assert_eq!(decision.reason, "stale_source_buffer");
    }

    #[test]
    fn whole_buffer_authority_table_is_exhaustive_and_fail_closed() {
        let deliveries = [
            WholeBufferDelivery::FullContentEditorIpc,
            WholeBufferDelivery::VisibleWriteDiskWriteThrough,
            WholeBufferDelivery::EditorRepairRedelivery,
            WholeBufferDelivery::CloseoutCheckpoint,
        ];
        let authorities = [
            WholeBufferAuthority::ReliableSyncOperatorText,
            WholeBufferAuthority::None,
        ];
        let scope_rejections = [None, Some(FullContentScopeRejection::AgentComponentMarkers)];

        for delivery in deliveries {
            for authority in authorities {
                for source_buffer_matches in [false, true] {
                    for enabled in [false, true] {
                        for scope_rejection in scope_rejections {
                            let decision =
                                decide_whole_buffer_delivery(WholeBufferAuthorityFacts {
                                    delivery,
                                    authority,
                                    source_buffer_matches,
                                    scope_rejection,
                                    enabled,
                                });
                            let expected = if scope_rejection.is_some() || !source_buffer_matches {
                                WholeBufferDeliveryAction::Reject
                            } else if delivery == WholeBufferDelivery::FullContentEditorIpc
                                && !enabled
                            {
                                WholeBufferDeliveryAction::ObserveOnly
                            } else if authority == WholeBufferAuthority::None {
                                WholeBufferDeliveryAction::Reject
                            } else {
                                WholeBufferDeliveryAction::Apply
                            };

                            assert_eq!(
                                decision.action,
                                expected,
                                "delivery={} authority={} source_buffer_matches={} enabled={} scope_rejection={:?}",
                                delivery.as_str(),
                                authority.as_str(),
                                source_buffer_matches,
                                enabled,
                                scope_rejection,
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn ack_mismatch_classifies_stale_queue_prompt_artifact_as_revert() {
        let exchange = "### Re: do [#head]\n\nAnswered from the agent.\n";
        let target = doc_with_exchange(exchange, "- do [#head]\n");
        let recovered = doc_with_exchange(
            &format!("{exchange}> **Queue prompt:** stale leftover from failed queue consume\n"),
            "- do [#head]\n",
        );

        assert_eq!(
            classify_socket_receipt_mismatch_recovery(&target, &recovered, identity_normalize),
            Some(AckMismatchRecovery::RevertUntrustedAckToCurrent)
        );
    }

    #[test]
    fn ack_mismatch_classifies_missing_agent_response_as_target_replay() {
        let target = doc_with_exchange(
            "❯ do [#head]\n\n### Re: do [#head]\n\nAnswered from the agent.\n",
            "- do [#head]\n",
        );
        let recovered = doc_with_exchange("❯ do [#head]\n", "- do [#head]\n");

        assert_eq!(
            classify_socket_receipt_mismatch_recovery(&target, &recovered, identity_normalize),
            Some(AckMismatchRecovery::ReplayMissingAgentResponseToTarget)
        );
    }

    #[test]
    fn ack_mismatch_rejects_user_prompt_drift() {
        let exchange = "### Re: do [#head]\n\nAnswered from the agent.\n";
        let target = doc_with_exchange(exchange, "- do [#head]\n");
        let recovered =
            doc_with_exchange(&format!("{exchange}❯ do [#followup]\n"), "- do [#head]\n");

        assert_eq!(
            classify_socket_receipt_mismatch_recovery(&target, &recovered, identity_normalize),
            None
        );
    }

    #[test]
    fn exchange_change_is_safe_historical_reduction_accepts_response_block_trim() {
        let snapshot = concat!(
            "❯ do [#old]\n",
            "### Re: do [#old]\n\nOld response body.\n",
            "❯ do [#new]\n",
            "### Re: do [#new]\n\nNew response body.\n",
        );
        let current = concat!(
            "❯ do [#old]\n",
            "### Re: do [#old]\n\nOld response body.\n",
            "❯ do [#new]\n",
        );

        assert!(exchange_change_is_safe_historical_reduction(
            snapshot, current
        ));
    }

    #[test]
    fn exchange_change_is_safe_historical_reduction_accepts_compact_summary_replacement() {
        let snapshot = concat!(
            "### Re: archived 0 - gpt-5\n\nArchived response body.\n",
            "### Re: archived 1 - gpt-5\n\nArchived response body.\n",
        );
        let current = concat!(
            "### Session Summary\n\n",
            "*Compacted. Content archived to `.agent-doc/archives/session.md`*\n\n",
            "Compacted content:\n",
            "- Archived 2 response topic(s): archived 0; archived 1\n",
        );

        assert!(exchange_change_is_safe_historical_reduction(
            snapshot, current
        ));
    }

    #[test]
    fn exchange_change_is_safe_historical_reduction_rejects_unproven_rewrite() {
        let snapshot = "### Re: archived 0 - gpt-5\n\nArchived response body.\n";
        let current =
            "### Session Summary\n\nOperator-authored replacement without compact archive proof.\n";

        assert!(!exchange_change_is_safe_historical_reduction(
            snapshot, current
        ));
    }

    #[test]
    fn live_prompt_drift_auto_recovery_safe_accepts_benign_wedge() {
        let snapshot = drift_content_ours();
        let fragmented = drift_baseline();

        assert!(live_prompt_drift_auto_recovery_safe(
            &snapshot,
            &fragmented,
            identity_normalize
        ));
    }

    #[test]
    fn live_prompt_drift_auto_recovery_safe_rejects_no_wedge() {
        let snapshot = drift_content_ours();

        assert!(!live_prompt_drift_auto_recovery_safe(
            &snapshot,
            &snapshot,
            identity_normalize
        ));
    }

    #[test]
    fn live_prompt_drift_auto_recovery_safe_accepts_new_exchange_prompt() {
        let snapshot = drift_content_ours();
        let fragmented = drift_baseline().replace(
            "❯ do #fix\n<!-- /agent:exchange -->",
            "❯ do #fix\n❯ do #brand-new-user-prompt-typed-after-preflight\n<!-- /agent:exchange -->",
        );

        assert!(live_prompt_drift_auto_recovery_safe(
            &snapshot,
            &fragmented,
            identity_normalize
        ));
        let target = live_prompt_drift_recovery_target(&snapshot, &fragmented, identity_normalize)
            .expect("the response cell should append after the live prompt");
        assert!(target.contains("❯ do #brand-new-user-prompt-typed-after-preflight"));
        assert!(target.contains("### Re: do #fix"));
    }

    #[test]
    fn visible_recovery_compare_normalizes_boundary_and_transient_markers() {
        let left = "<!-- agent:boundary:HEAD -->\n### Re: do #fix\nbody\n";
        let right = "<!-- agent:boundary:OURS -->\n### Re: do #fix\nbody\n";

        assert_eq!(
            normalize_visible_recovery_compare(left),
            normalize_visible_recovery_compare(right)
        );
    }

    #[test]
    fn visible_recovery_compare_preserves_response_text_difference() {
        let left = "<!-- agent:boundary:HEAD -->\n### Re: do #fix\nbody\n";
        let right = "<!-- agent:boundary:HEAD -->\n### Re: do #fix\nchanged\n";

        assert_ne!(
            normalize_visible_recovery_compare(left),
            normalize_visible_recovery_compare(right)
        );
    }

    /// `#closeoutduplicatedcommit` (agent-doc-bugs.md 2026-10-15 19:51,
    /// cycle-1792108257994): the live document already held the response, but
    /// its copy carried the binary's done-id `> **Queue prompt:**` echo under
    /// the heading while the snapshot copy did not. The contiguous containment
    /// check called the response missing and the convergence re-appended a
    /// whole second copy. A copy modulo binary-owned decoration is present.
    #[test]
    fn live_prompt_drift_recovery_target_does_not_reappend_a_response_the_document_holds() {
        let snapshot = drift_content_ours();
        let echoed = snapshot.replace(
            "### Re: do #fix — opus-4-8\n\n",
            "### Re: do #fix — opus-4-8\n\n> **Queue prompt:**\n>\n> do [#fix]\n>\n> do [#other]\n\n\n",
        );
        assert!(
            echoed.contains("> do [#other]"),
            "fixture must carry the echo"
        );
        assert_eq!(
            live_prompt_drift_recovery_target(&snapshot, &echoed, identity_normalize),
            None,
            "a response present modulo the binary echo must not be re-appended"
        );
        let prefixed = snapshot.replace("Implemented the fix", "\u{276f} Implemented the fix");
        assert_eq!(
            live_prompt_drift_recovery_target(&snapshot, &prefixed, identity_normalize),
            None,
            "a response present modulo `❯ ` prompt prefixes must not be re-appended"
        );
        // A genuinely missing response still lands exactly once.
        let target =
            live_prompt_drift_recovery_target(&snapshot, &drift_baseline(), identity_normalize)
                .expect("the missing response is rebased onto the live document");
        assert_eq!(target.matches("### Re: do #fix").count(), 1);
    }

    fn exchange_doc(exchange: &str) -> String {
        format!(
            "---\nagent_doc_format: template\n---\n\n<!-- agent:exchange patch=append -->\n{exchange}<!-- agent:boundary:next -->\n<!-- /agent:exchange -->\n"
        )
    }

    const SECOND_REPLY_OPENING: &str =
        "### Re: Response\n\n> **Queue prompt:** Many duplicate tags\n\n";

    fn second_reply_exchange() -> String {
        format!(
            "### Re: Earlier\n\nRunning.\n\n{SECOND_REPLY_OPENING}### Duplicate request tags: integrated\n\nFixed.\n"
        )
    }

    /// `#responseanchornodeidentity`: a retained target superseded while the
    /// editor held a follow-up prompt. The stale reply shares its opening with the
    /// reply before it, and the rebased document must not keep that opening.
    #[test]
    fn rebase_drops_a_stale_reply_sharing_an_opening_with_a_held_reply() {
        let held = format!("{SECOND_REPLY_OPENING}### Batch j integrated\n\nPushed.\n\n");
        let base = exchange_doc(&format!(
            "\u{276f} prompt\n\n{held}{SECOND_REPLY_OPENING}### Stale section\n\nStale.\n"
        ));
        let target = exchange_doc(&format!(
            "\u{276f} prompt\n\n{held}### Re: latest\n\nLatest.\n"
        ));
        let cut = base.replace(
            "<!-- agent:boundary:next -->",
            "\n\u{276f} operator follow-up\n<!-- agent:boundary:next -->",
        );

        let rebased = rebase_agent_candidate_over_editor_cut(&base, &target, &cut).unwrap();

        assert!(!rebased.contains("Stale."), "{rebased}");
        assert!(rebased.contains("Latest."), "{rebased}");
        assert!(rebased.contains("\u{276f} operator follow-up"), "{rebased}");
        assert_eq!(rebased.matches("**Queue prompt:**").count(), 1, "{rebased}");
    }

    /// A retained base whose `agent:run` close was corrupted to `/agent:22un`
    /// must still CRDT-merge once both the agent target and the editor cut
    /// already carry `/agent:run`. The operator's frontmatter and run row
    /// stay. The agent's exchange reply lands because the operator left that
    /// component alone.
    #[test]
    fn rebase_heals_one_agreed_corrupt_close_before_the_crdt_merge() {
        let base = "\
---
agent: codex
---

## Exchange <!-- agent:exchange -->
<!-- /agent:exchange -->

## Run <!-- agent:run -->
- base row
<!-- /agent:22un -->

## Todo <!-- agent:todo -->
- keep
<!-- /agent:todo -->
";
        let agent = "\
---
agent: codex
---

## Exchange <!-- agent:exchange -->
### Re: landed reply

The closeout text.
<!-- /agent:exchange -->

## Run <!-- agent:run -->
- base row
<!-- /agent:run -->

## Todo <!-- agent:todo -->
- keep
<!-- /agent:todo -->
";
        let editor = "\
---
agent: grok
---

## Exchange <!-- agent:exchange -->
<!-- /agent:exchange -->

## Run <!-- agent:run -->
- base row
- editor row
<!-- /agent:run -->

## Todo <!-- agent:todo -->
- keep
<!-- /agent:todo -->
";

        let rebased = rebase_agent_candidate_over_editor_cut(base, agent, editor)
            .expect("agreed close heal lets the CRDT merge run");

        assert!(element::parse(&rebased).is_ok(), "{rebased}");
        assert!(rebased.contains("agent: grok"), "{rebased}");
        assert!(!rebased.contains("agent: codex"), "{rebased}");
        assert!(rebased.contains("The closeout text."), "{rebased}");
        assert!(rebased.contains("- editor row"), "{rebased}");
        assert!(rebased.contains("- keep"), "{rebased}");
        assert!(rebased.contains("<!-- /agent:run -->"), "{rebased}");
        assert!(!rebased.contains("22un"), "{rebased}");
    }

    #[test]
    fn rebase_leaves_a_corrupt_close_when_one_side_still_has_it() {
        let base = "\
## Run <!-- agent:run -->
- base row
<!-- /agent:22un -->
";
        let agent = "\
## Run <!-- agent:run -->
- base row
<!-- /agent:run -->
";
        let editor = "\
## Run <!-- agent:run -->
- base row
<!-- /agent:22un -->
";

        let error = rebase_agent_candidate_over_editor_cut(base, agent, editor)
            .expect_err("a side that still has the bad close must not be rewritten");
        assert!(
            error.to_string().contains("mismatched component tags"),
            "{error:#}"
        );
    }

    /// `#responseanchornodeidentity`: the operator's edit to a section an earlier
    /// reply also carries survives a rebase. The edit leaves the targets with no
    /// provable anchor, so the rebase is additive: the stale reply stays. Stepping
    /// back to an earlier anchor would remove it, and the edited section with it.
    #[test]
    fn rebase_keeps_an_operator_edit_to_a_repeated_section() {
        const SECTION: &str = "### Verification\n\nmake check exit 0.\n\n";
        let held = format!("### Re: first\n\nOne.\n\n{SECTION}### Re: second\n\nTwo.\n\n{SECTION}");
        let base = exchange_doc(&format!("{held}### Re: stale\n\nStale.\n"));
        let target = exchange_doc(&format!("{held}### Re: latest\n\nLatest.\n"));
        let last_copy = base.rfind("make check exit 0.").unwrap();
        let mut cut = base.clone();
        cut.replace_range(
            last_copy..last_copy + "make check exit 0.".len(),
            "make check exit 0, rerun by the operator.",
        );

        let rebased = rebase_agent_candidate_over_editor_cut(&base, &target, &cut).unwrap();

        assert!(rebased.contains("rerun by the operator"), "{rebased}");
        assert_eq!(rebased.matches("### Verification").count(), 2, "{rebased}");
        assert!(rebased.contains("Latest."), "{rebased}");
        assert!(rebased.contains("Stale."), "{rebased}");
    }

    /// `#rebaseresponseafterboundary`: with no provable position anchor the
    /// rebase stays additive. The missing reply used to be appended after an
    /// exchange body that already ended on `agent:boundary`, so the latest reply
    /// sat outside the insertion cursor. The stale reply, the operator edit, and
    /// the latest reply stay, and they sit before one standalone boundary at
    /// exchange end.
    #[test]
    fn rebase_without_anchor_keeps_latest_response_before_terminal_boundary() {
        const SECTION: &str = "### Verification\n\nmake check exit 0.\n\n";
        let held = format!("### Re: first\n\nOne.\n\n{SECTION}### Re: second\n\nTwo.\n\n{SECTION}");
        let base = exchange_doc(&format!("{held}### Re: stale\n\nStale.\n"));
        let target = exchange_doc(&format!("{held}### Re: latest\n\nLatest.\n"));
        let last_copy = base.rfind("make check exit 0.").unwrap();
        let mut cut = base.clone();
        cut.replace_range(
            last_copy..last_copy + "make check exit 0.".len(),
            "make check exit 0, rerun by the operator.",
        );

        let rebased = rebase_agent_candidate_over_editor_cut(&base, &target, &cut).unwrap();

        assert_singleton_boundary_terminates_exchange(
            &rebased,
            &["Latest.", "Stale.", "rerun by the operator"],
        );
        assert!(
            rebased.contains("<!-- agent:boundary:next -->"),
            "the newest target's boundary id stays, got:\n{rebased}"
        );

        let opening = "### Re: one\n\nFirst.\n\n";
        let prior = format!(
            "---\nagent_doc_format: template\n---\n\n<!-- agent:exchange patch=append -->\n\u{276f} prompt\n\n{opening}### Draft\n\nDraft.\n<!-- agent:boundary:stale -->\n<!-- /agent:exchange -->\n"
        );
        let latest = format!(
            "---\nagent_doc_format: template\n---\n\n<!-- agent:exchange patch=append -->\n\u{276f} prompt\n\n{opening}### Final\n\nFinal.\n<!-- agent:boundary:latest -->\n<!-- /agent:exchange -->\n"
        );
        let edited = prior.replace("First.", "First, edited by the operator.");

        let rebased = rebase_agent_candidate_over_editor_cut(&prior, &latest, &edited).unwrap();

        assert_singleton_boundary_terminates_exchange(
            &rebased,
            &["Final.", "First, edited by the operator."],
        );
        assert!(
            rebased.contains("<!-- agent:boundary:latest -->"),
            "fallback keeps the newest target boundary id:\n{rebased}"
        );
        assert!(
            !rebased.contains("<!-- agent:boundary:stale -->"),
            "the editor marker must not remain beside the target marker:\n{rebased}"
        );
    }

    /// A fallback that already ends on one protocol boundary keeps its bytes,
    /// including an editor-chosen id. Repair must not mint a marker the merge
    /// dropped, and a fenced example is not the protocol marker it moves.
    #[test]
    fn crdt_fallback_boundary_repair_touches_only_a_misplaced_protocol_marker() {
        let terminal = exchange_doc("### Re: latest\n\nLatest.\n");
        assert!(
            !exchange_boundary_needs_terminal_repair(&terminal),
            "{terminal}"
        );
        assert_eq!(
            canonicalize_rebase_exchange_boundary(&terminal, &terminal),
            terminal
        );

        let dropped = "---\nagent_doc_format: template\n---\n\n<!-- agent:exchange patch=append -->\n### Re: latest\n\nLatest.\n<!-- /agent:exchange -->\n";
        assert_eq!(
            canonicalize_rebase_exchange_boundary(dropped, &terminal),
            dropped
        );

        let merged = "---\nagent_doc_format: template\n---\n\n<!-- agent:exchange patch=append -->\n### Re: stale\n\nStale.\n<!-- agent:boundary:stale -->\n### Re: latest\n\nLatest.\n\n```\n<!-- agent:boundary:quoted -->\n```\n<!-- /agent:exchange -->\n";
        let target = "---\nagent_doc_format: template\n---\n\n<!-- agent:exchange patch=append -->\n### Re: latest\n\nLatest.\n\n```\n<!-- agent:boundary:quoted -->\n```\n<!-- agent:boundary:latest -->\n<!-- /agent:exchange -->\n";
        let repaired = canonicalize_rebase_exchange_boundary(merged, target);
        assert_singleton_boundary_terminates_exchange(
            &repaired,
            &["Latest.", "Stale.", "<!-- agent:boundary:quoted -->"],
        );
        assert!(
            repaired.contains("```\n<!-- agent:boundary:quoted -->\n```\n"),
            "{repaired}"
        );
        assert!(
            repaired.contains("<!-- agent:boundary:latest -->"),
            "{repaired}"
        );
        assert!(
            !repaired.contains("<!-- agent:boundary:stale -->"),
            "{repaired}"
        );
    }

    fn assert_singleton_boundary_terminates_exchange(doc: &str, needles: &[&str]) {
        let components = element::parse(doc).unwrap_or_else(|err| panic!("{err}\n{doc:?}"));
        let exchange = components
            .iter()
            .find(|component| component.name == "exchange")
            .expect("exchange");
        let code_ranges = element::find_code_ranges(doc);
        let mut spans = Vec::new();
        let mut offset = 0usize;
        for line in doc[exchange.open_end..exchange.close_start].split_inclusive('\n') {
            let abs = exchange.open_end + offset;
            let trimmed = line.trim_end_matches(['\n', '\r']).trim();
            offset += line.len();
            if let Some(rest) = trimmed.strip_prefix("<!-- agent:boundary:")
                && let Some(id) = rest.strip_suffix(" -->")
                && !id.is_empty()
                && trimmed == format!("<!-- agent:boundary:{id} -->")
                && !code_ranges
                    .iter()
                    .any(|&(start, end)| abs >= start && abs < end)
            {
                spans.push(abs);
            }
        }
        assert_eq!(
            spans.len(),
            1,
            "exchange needs one standalone protocol boundary:\n{doc}"
        );
        let boundary_at = spans[0];
        let line_end = doc[boundary_at..]
            .find('\n')
            .map_or(doc.len(), |relative| boundary_at + relative + 1);
        assert!(
            doc[line_end..exchange.close_start].trim().is_empty(),
            "protocol boundary is not at exchange end:\n{doc}"
        );
        for needle in needles {
            let at = doc
                .find(needle)
                .unwrap_or_else(|| panic!("missing {needle}\n{doc}"));
            assert!(
                at < boundary_at,
                "{needle} landed after the boundary:\n{doc}"
            );
        }
    }

    /// `#responseblockmovedtail` (agent-doc-bugs.md, 2026-11-05 17:52 EST): the
    /// reply lost only its heading and quoted prompt, so the block looked missing
    /// and commit recovery re-appended it, which moved the heading to the tail and
    /// gave the document a second copy of the section.
    #[test]
    fn live_prompt_drift_recovery_target_never_appends_a_block_whose_sections_are_held() {
        let snapshot = exchange_doc(&second_reply_exchange());
        let live = snapshot.replace(SECOND_REPLY_OPENING, "");
        assert_ne!(live, snapshot, "fixture must lose the opening node");

        assert_eq!(
            live_prompt_drift_recovery_target(&snapshot, &live, identity_normalize),
            None
        );
    }

    /// A multi-section response is still recovered when its sections are gone.
    #[test]
    fn live_prompt_drift_recovery_target_appends_a_multi_section_response_that_is_missing() {
        let snapshot = exchange_doc(&second_reply_exchange());
        let live = exchange_doc("### Re: Earlier\n\nRunning.\n\n");

        let target = live_prompt_drift_recovery_target(&snapshot, &live, identity_normalize)
            .expect("the whole response is missing");

        assert_eq!(target.matches("### Duplicate request tags").count(), 1);
        assert_eq!(target.matches("### Re: Response").count(), 1);
    }

    #[test]
    fn missing_block_committed_heading_names_only_a_block_head_holds() {
        let snapshot = exchange_doc(&second_reply_exchange());
        let live = exchange_doc("### Re: Earlier\n\nRunning.\n\n");

        assert_eq!(
            live_prompt_drift_missing_block_committed_heading(
                &snapshot,
                &live,
                &snapshot,
                identity_normalize,
            )
            .as_deref(),
            Some("### Re: Response"),
            "a response HEAD holds is committed history"
        );
        assert_eq!(
            live_prompt_drift_missing_block_committed_heading(
                &snapshot,
                &live,
                &live,
                identity_normalize,
            ),
            None,
            "an uncommitted response is this cycle's, and recovery may rebase it"
        );
    }

    #[test]
    fn live_prompt_drift_recovery_target_preserves_disk_only_queue_item() {
        let snapshot = drift_content_ours();
        let fragmented = drift_baseline().replace(
            "- do [#fix]\n<!-- /agent:queue -->",
            "- do [#fix]\n- do [#user-added-queue-item]\n<!-- /agent:queue -->",
        );

        let target = live_prompt_drift_recovery_target(&snapshot, &fragmented, identity_normalize)
            .expect("queue edits should be preserved while the response lands");

        assert!(target.contains("### Re: do #fix"));
        assert!(target.contains("- do [#user-added-queue-item]"));
    }

    #[test]
    fn live_prompt_drift_recovery_target_preserves_partial_exchange_word() {
        let snapshot = drift_content_ours();
        let fragmented = drift_baseline().replace(
            "❯ do #fix\n<!-- /agent:exchange -->",
            "❯ do #fix\noperator-partial-wo\n<!-- /agent:exchange -->",
        );

        let target = live_prompt_drift_recovery_target(&snapshot, &fragmented, identity_normalize)
            .expect("partial exchange text should be preserved while the response lands");

        assert!(target.contains("### Re: do #fix"));
        assert!(
            target.contains("operator-partial-wo"),
            "operator-typed partial word must survive recovery:\n{target}"
        );
    }

    #[test]
    fn live_prompt_drift_recovery_target_preserves_operator_edited_backlog_text() {
        let snapshot = format!(
            "{}\n<!-- agent:backlog -->\n- original backlog wording\n<!-- /agent:backlog -->\n",
            drift_content_ours()
        );
        let fragmented = format!(
            "{}\n<!-- agent:backlog -->\n- edited backlog wording\n<!-- /agent:backlog -->\n",
            drift_baseline()
        );

        let target = live_prompt_drift_recovery_target(&snapshot, &fragmented, identity_normalize)
            .expect("backlog edits should be preserved while the response lands");

        assert!(target.contains("### Re: do #fix"));
        assert!(target.contains("- edited backlog wording"));
        assert!(!target.contains("- original backlog wording"));
    }

    #[test]
    fn snapshot_contains_dropped_prompt_matches_consumed_and_active() {
        let snapshot = concat!(
            "<!-- agent:queue go -->\n",
            "- ~~do [#consumed]~~\n",
            "- do [#active]\n",
            "<!-- /agent:queue -->\n",
        );

        assert!(snapshot_contains_dropped_prompt(snapshot, "do [#consumed]"));
        assert!(snapshot_contains_dropped_prompt(snapshot, "do [#active]"));
        assert!(!snapshot_contains_dropped_prompt(snapshot, "do [#gone]"));
    }

    #[test]
    fn classify_safe_out_of_band_agent_doc_mutation_exchange_and_pending() {
        let snapshot = "---\nagent_doc_session: test\n---\n\n\
            <!-- agent:exchange patch=append -->\n\
            ### Re: older\n\
            old body\n\
            <!-- agent:boundary:oldid -->\n\
            <!-- /agent:exchange -->\n\
            <!-- agent:pending -->\n\
            - [ ] [#a1b2] existing\n\
            <!-- /agent:pending -->\n";
        let file = "---\nagent: codex\nagent_doc_session: test\n---\n\n\
            <!-- agent:exchange patch=append -->\n\
            ### Re: older\n\
            old body\n\
            ### Re: newer\n\
            new body\n\
            <!-- agent:boundary:newid -->\n\
            <!-- /agent:exchange -->\n\
            <!-- agent:pending -->\n\
            - [ ] [#c3d4] new pending\n\
            - [ ] [#a1b2] existing\n\
            <!-- /agent:pending -->\n";

        assert_eq!(
            classify_safe_out_of_band_agent_doc_mutation(snapshot, file),
            Some("exchange+pending")
        );
    }

    #[test]
    fn classify_safe_out_of_band_pending_rejects_existing_item_mutation() {
        let snapshot = concat!(
            "---\nagent_doc_session: test\n---\n\n",
            "<!-- agent:pending -->\n",
            "- [ ] [#a1b2] existing\n",
            "<!-- /agent:pending -->\n"
        );
        let file = concat!(
            "---\nagent_doc_session: test\n---\n\n",
            "<!-- agent:pending -->\n",
            "- [ ] [#a1b2] silently changed\n",
            "<!-- /agent:pending -->\n"
        );

        assert_eq!(
            classify_safe_out_of_band_agent_doc_mutation(snapshot, file),
            None
        );
    }

    #[test]
    fn classify_safe_out_of_band_agent_doc_mutation_rejects_user_prompt_append() {
        let snapshot = "---\nagent_doc_session: test\n---\n\n\
            <!-- agent:exchange patch=append -->\n\
            ### Re: older\n\
            old body\n\
            <!-- agent:boundary:oldid -->\n\
            <!-- /agent:exchange -->\n";
        let file = "---\nagent_doc_session: test\n---\n\n\
            <!-- agent:exchange patch=append -->\n\
            ### Re: older\n\
            old body\n\
            ❯ follow-up question\n\
            <!-- agent:boundary:newid -->\n\
            <!-- /agent:exchange -->\n";

        assert_eq!(
            classify_safe_out_of_band_agent_doc_mutation(snapshot, file),
            None
        );
    }

    /// A retired hand-back is attested feedback. The operator `### Re:` after
    /// it is not, and absorbing the suffix would commit that response.
    #[test]
    fn out_of_band_exchange_growth_rejects_operator_prose_after_a_handback() {
        let snapshot = "### Re: pending — agent-doc\n\nAlready committed.";
        let handback = concat!(
            "### Re: Subagent hand-back: `subagent:penvkey` for queue item “do [#envkeypinadvance]” [#r-abcdef012345]\n",
            "> **Subagent response:**\n",
            ">\n",
            "> Pinned.",
        );
        let attested_only = format!("{snapshot}\n{handback}");
        assert!(is_safe_out_of_band_exchange_growth(
            snapshot,
            &attested_only
        ));
        let with_operator =
            format!("{attested_only}\n\n### Re: operator answer — gpt-5\n\nSecret.");
        assert!(!is_safe_out_of_band_exchange_growth(
            snapshot,
            &with_operator
        ));
        let plain = format!("{snapshot}\n### Re: newer\nnew body");
        assert!(is_safe_out_of_band_exchange_growth(snapshot, &plain));
    }

    #[test]
    fn classify_safe_out_of_band_agent_doc_mutation_status_and_exchange() {
        let snapshot = "---\nagent_doc_session: test\n---\n\n\
            <!-- agent:status patch=replace -->\n\
            Older status\n\
            <!-- /agent:status -->\n\
            <!-- agent:exchange patch=append -->\n\
            ### Re: older\n\
            old body\n\
            <!-- agent:boundary:oldid -->\n\
            <!-- /agent:exchange -->\n";
        let file = "---\nagent: codex\nagent_doc_session: test\n---\n\n\
            <!-- agent:status patch=replace -->\n\
            Newer status\n\
            <!-- /agent:status -->\n\
            <!-- agent:exchange patch=append -->\n\
            ### Re: older\n\
            old body\n\
            ### Re: newer\n\
            new body\n\
            <!-- agent:boundary:newid -->\n\
            <!-- /agent:exchange -->\n";

        assert_eq!(
            classify_safe_out_of_band_agent_doc_mutation(snapshot, file),
            Some("status+exchange")
        );
    }

    #[test]
    fn classify_safe_out_of_band_keeps_status_when_recap_is_only_an_in_progress_stand_in() {
        let snapshot = concat!(
            "---\nagent_doc_session: test\n---\n\n",
            "## Status\n\n",
            "<!-- agent:status patch=replace -->\n",
            "Waiting.\n",
            "<!-- /agent:status -->\n\n",
            "## Recap <!-- agent:recap patch=replace -->\n",
            "Committed.\n",
            "<!-- /agent:recap -->\n",
        );
        let file = agent_doc_element::recap::project_in_progress_turn_status(
            &snapshot.replace(
                "Waiting.\n",
                "Added follow-ups. Top backlog item: #first.\n",
            ),
            "Added follow-ups. Top backlog item: #first.",
        )
        .expect("project status stand-in");
        assert_ne!(snapshot, file);
        assert!(file.contains("<!-- recap-status -->"));
        assert_eq!(
            classify_safe_out_of_band_agent_doc_mutation(snapshot, &file),
            Some("status")
        );
    }

    #[test]
    fn classify_safe_out_of_band_rejects_a_real_recap_change_beside_status() {
        let snapshot = concat!(
            "---\nagent_doc_session: test\n---\n\n",
            "<!-- agent:status patch=replace -->\n",
            "Waiting.\n",
            "<!-- /agent:status -->\n\n",
            "<!-- agent:recap patch=replace -->\n",
            "Committed.\n",
            "<!-- /agent:recap -->\n",
        );
        let file = snapshot
            .replace("Waiting.\n", "Added follow-ups.\n")
            .replace("Committed.\n", "A different completed turn.\n");
        assert_eq!(
            classify_safe_out_of_band_agent_doc_mutation(snapshot, &file),
            None
        );
    }

    #[test]
    fn classify_safe_out_of_band_agent_doc_mutation_rejects_status_prompt_preset_reference() {
        let snapshot = "---\nagent_doc_session: test\n---\n\n\
            <!-- agent:status patch=replace -->\n\
            Compacted.\n\
            <!-- /agent:status -->\n";
        let file = "---\nagent_doc_session: test\n---\n\n\
            <!-- agent:status patch=replace -->\n\
            #next-steps\n\
            <!-- /agent:status -->\n";

        assert_eq!(
            classify_safe_out_of_band_agent_doc_mutation(snapshot, file),
            None
        );
    }

    #[test]
    fn classify_safe_out_of_band_agent_doc_mutation_rejects_status_prompt_preset_reference_with_guidance()
     {
        let snapshot = "---\nagent_doc_session: test\n---\n\n\
            <!-- agent:status patch=replace -->\n\
            Compacted.\n\
            <!-- /agent:status -->\n";
        let file = "---\nagent_doc_session: test\n---\n\n\
            <!-- agent:status patch=replace -->\n\
            #next-steps for calibrating session benchmarks with expected scores\n\
            <!-- /agent:status -->\n";

        assert_eq!(
            classify_safe_out_of_band_agent_doc_mutation(snapshot, file),
            None
        );
    }

    #[test]
    fn is_safe_historical_exchange_growth_allows_prompt_target_before_response() {
        let snapshot = "### Re: older\nold body\n";
        let head = "### Re: older\nold body\n\ndo #7mqc. spec-test-news-commit-push\n### Re: do `#7mqc` - codex\nCompleted.\n";

        assert!(is_safe_historical_exchange_insert_block(
            "do #7mqc. spec-test-news-commit-push\n### Re: do `#7mqc` - codex\nCompleted."
        ));
        assert!(is_safe_historical_exchange_growth(snapshot, head));
    }

    #[test]
    fn classify_safe_committed_historical_agent_doc_mutation_exchange() {
        let snapshot = "---\nagent_doc_session: test\n---\n\n\
            <!-- agent:exchange patch=append -->\n\
            ### Re: older\n\
            old body\n\
            ### Re: newer\n\
            new body\n\
            <!-- /agent:exchange -->\n";
        let file = "---\nagent_doc_session: test\n---\n\n\
            <!-- agent:exchange patch=append -->\n\
            ### Re: older\n\
            old body\n\
            ### Re: historical\n\
            repaired body\n\
            #### #next-steps\n\
            Follow up.\n\
            ### Re: newer\n\
            new body\n\
            <!-- /agent:exchange -->\n";

        assert_eq!(
            classify_committed_historical_agent_doc_mutation(snapshot, file),
            Some("exchange")
        );
        assert_eq!(
            classify_safe_out_of_band_agent_doc_mutation(snapshot, file),
            None
        );
    }

    #[test]
    fn safe_exchange_user_prompt_insert_basic() {
        let snapshot = "### Re: prev - model\nprev response\n<!-- agent:boundary:abc -->\n### Re: new - model\nnew response";
        let file = "### Re: prev - model\nprev response\nUSER PROMPT\n<!-- agent:boundary:abc -->\n### Re: new - model\nnew response";
        assert!(is_safe_exchange_user_prompt_insert(snapshot, file));
    }

    #[test]
    fn safe_exchange_user_prompt_insert_rejects_after_response() {
        let snapshot = "### Re: prev - model\nprev response\n<!-- agent:boundary:abc -->\n### Re: new - model\nnew response";
        let file = "### Re: prev - model\nprev response\n<!-- agent:boundary:abc -->\n### Re: new - model\nnew response\nEXTRA TEXT";
        assert!(!is_safe_exchange_user_prompt_insert(snapshot, file));
    }

    #[test]
    fn safe_exchange_user_prompt_insert_rejects_deletions() {
        let snapshot = "### Re: prev - model\nprev response\n<!-- agent:boundary:abc -->\n### Re: new - model\nnew response";
        let file =
            "### Re: prev - model\n<!-- agent:boundary:abc -->\n### Re: new - model\nnew response";
        assert!(!is_safe_exchange_user_prompt_insert(snapshot, file));
    }

    #[test]
    fn safe_exchange_user_prompt_insert_rejects_agent_markers() {
        let snapshot = "### Re: prev - model\nprev response\n<!-- agent:boundary:abc -->\n### Re: new - model\nnew response";
        let file = "### Re: prev - model\nprev response\n### Re: injected - model\n<!-- agent:boundary:abc -->\n### Re: new - model\nnew response";
        assert!(!is_safe_exchange_user_prompt_insert(snapshot, file));
    }

    #[test]
    fn safe_exchange_user_prompt_insert_no_boundary() {
        let snapshot = "### Re: new - model\nnew response";
        let file = "USER PROMPT\n### Re: new - model\nnew response";
        assert!(is_safe_exchange_user_prompt_insert(snapshot, file));
    }

    #[test]
    fn safe_exchange_user_prompt_insert_identical() {
        let snapshot = "### Re: prev - model\nprev response\n### Re: new - model\nnew response";
        assert!(!is_safe_exchange_user_prompt_insert(snapshot, snapshot));
    }

    #[test]
    fn safe_exchange_user_prompt_insert_multiline_prompts() {
        let snapshot = "### Re: prev - model\nprev response\n<!-- agent:boundary:abc -->\n### Re: new - model\nnew response";
        let file = "### Re: prev - model\nprev response\nline one\nline two\nline three\n<!-- agent:boundary:abc -->\n### Re: new - model\nnew response";
        assert!(is_safe_exchange_user_prompt_insert(snapshot, file));
    }

    #[test]
    fn safe_exchange_user_prompt_insert_classify_integration() {
        let snapshot_doc = "---\nagent_doc_format: template\n---\n\n\
            <!-- agent:exchange patch=append -->\n\
            ### Re: prev - model\nprev response\n\
            <!-- agent:boundary:abc -->\n\
            ### Re: new - model\nnew response\n\
            <!-- /agent:exchange -->\n\n\
            <!-- agent:backlog -->\n\
            - [ ] item\n\
            <!-- /agent:backlog -->\n";

        let file_doc = "---\nagent_doc_format: template\n---\n\n\
            <!-- agent:exchange patch=append -->\n\
            ### Re: prev - model\nprev response\n\
            USER PROMPT\n\
            <!-- agent:boundary:abc -->\n\
            ### Re: new - model\nnew response\n\
            <!-- /agent:exchange -->\n\n\
            <!-- agent:backlog -->\n\
            - [ ] item\n\
            <!-- /agent:backlog -->\n";

        assert_eq!(
            classify_safe_out_of_band_agent_doc_mutation(snapshot_doc, file_doc),
            Some("exchange")
        );
    }

    #[test]
    fn dropped_prompt_lines_after_content_ours_captures_unowned_prompt() {
        let baseline = concat!(
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior — gpt-5\n\nAnswered.\n",
            "<!-- agent:boundary:b0 -->\n",
            "<!-- /agent:exchange -->\n",
        );
        let candidate = baseline.replace(
            "<!-- agent:boundary:b0 -->",
            "go\n<!-- agent:boundary:b0 -->",
        );

        let dropped = dropped_prompt_lines_after_content_ours(baseline, &candidate, baseline);
        assert_eq!(dropped, vec!["go".to_string()]);
    }

    #[test]
    fn dropped_prompt_lines_after_content_ours_empty_when_content_ours_owns_prompt() {
        let baseline = concat!(
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior — gpt-5\n\nAnswered.\n",
            "<!-- agent:boundary:b0 -->\n",
            "<!-- /agent:exchange -->\n",
        );
        let with_go = baseline.replace(
            "<!-- agent:boundary:b0 -->",
            "go\n<!-- agent:boundary:b0 -->",
        );

        let dropped = dropped_prompt_lines_after_content_ours(baseline, &with_go, &with_go);
        assert!(dropped.is_empty());
    }

    #[test]
    fn content_ours_drops_operator_text_true_when_candidate_has_unowned_prompt() {
        let baseline = concat!(
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior — gpt-5\n\nAnswered.\n",
            "<!-- agent:boundary:b0 -->\n",
            "<!-- /agent:exchange -->\n",
        );
        // final buffer carries a concurrent operator prompt; content_ours does not.
        let candidate = baseline.replace(
            "<!-- agent:boundary:b0 -->",
            "❯ concurrent operator prompt\n<!-- agent:boundary:b0 -->",
        );
        assert!(content_ours_drops_operator_text(
            baseline, &candidate, baseline
        ));
    }

    #[test]
    fn committed_snapshot_excludes_carry_forward_prompt_keeps_operator_edit() {
        let base = concat!(
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior — gpt-5\n\nAnswered.\n",
            "<!-- agent:boundary:b0 -->\n",
            "<!-- /agent:exchange -->\n",
        );
        // Agent applied a new response; NO new operator prompt in the agent candidate.
        let content_ours = base.replace(
            "\nAnswered.\n",
            "\nAnswered EDITED BY OPERATOR.\n### Re: now — gpt-5\n\nFresh answer.\n",
        );
        // Operator concurrently edited existing text AND typed a new prompt.
        let content_current = base.replace(
            "\nAnswered.\n<!-- agent:boundary:b0 -->",
            "\nAnswered EDITED BY OPERATOR.\n❯ carry me forward\n<!-- agent:boundary:b0 -->",
        );
        // The union already written to disk = agent response + operator edit + prompt.
        let final_content = base.replace(
            "\nAnswered.\n<!-- agent:boundary:b0 -->",
            "\nAnswered EDITED BY OPERATOR.\n### Re: now — gpt-5\n\nFresh answer.\n❯ carry me forward\n<!-- agent:boundary:b0 -->",
        );

        let snapshot = committed_snapshot_union_excluding_carry_forward(
            base,
            &content_ours,
            &content_current,
            &final_content,
        );
        // Operator edit to existing text is retained (no #qftlossdelta loss).
        assert!(
            snapshot.contains("Answered EDITED BY OPERATOR."),
            "operator edit must be committed, not dropped: {snapshot}"
        );
        // Agent response retained.
        assert!(
            snapshot.contains("Fresh answer."),
            "agent response retained"
        );
        // Carry-forward prompt excluded from the committed snapshot (stays uncommitted).
        assert!(
            !snapshot.contains("carry me forward"),
            "carry-forward prompt must NOT be committed (it carries forward): {snapshot}"
        );
    }

    #[test]
    fn committed_snapshot_union_is_verbatim_final_without_carry_forward() {
        let base = "<!-- agent:exchange -->\n### Re: a\nDone.\n<!-- /agent:exchange -->\n";
        let content_ours = base;
        let content_current = base;
        let final_content = "<!-- agent:exchange -->\n### Re: a\nDone.\n### Re: b\nMore.\n<!-- /agent:exchange -->\n";
        // No concurrently-typed prompt → snapshot is the union verbatim.
        assert_eq!(
            committed_snapshot_union_excluding_carry_forward(
                base,
                content_ours,
                content_current,
                final_content
            ),
            final_content
        );
    }

    #[test]
    fn content_ours_drops_operator_text_false_when_owned_or_unchanged() {
        let baseline = concat!(
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior — gpt-5\n\nAnswered.\n",
            "<!-- agent:boundary:b0 -->\n",
            "<!-- /agent:exchange -->\n",
        );
        let with_prompt = baseline.replace(
            "<!-- agent:boundary:b0 -->",
            "❯ concurrent operator prompt\n<!-- agent:boundary:b0 -->",
        );
        // content_ours already carries the same operator prompt → nothing dropped.
        assert!(!content_ours_drops_operator_text(
            baseline,
            &with_prompt,
            &with_prompt
        ));
        // candidate identical to baseline → no operator drift at all.
        assert!(!content_ours_drops_operator_text(
            baseline, baseline, baseline
        ));
    }

    #[test]
    fn explicit_baseline_preserves_concurrent_user_edits_for_next_cycle() {
        let baseline = Some("baseline");
        let content_ours =
            "<!-- agent:exchange -->\n### Re: answer\nDone.\n<!-- /agent:exchange -->\n";
        let final_content = "<!-- agent:exchange -->\n### Re: answer\nDone.\n❯ late follow-up\n<!-- /agent:exchange -->\n";

        assert_eq!(
            snapshot_persist_mode(baseline, content_ours, final_content),
            SnapshotPersistMode::ContentOurs
        );
        assert_eq!(
            snapshot_content_to_persist(
                snapshot_persist_mode(baseline, content_ours, final_content),
                content_ours,
                final_content
            ),
            content_ours
        );
    }

    #[test]
    fn explicit_baseline_forward_merges_concurrent_comment_tail_into_this_cycle() {
        let baseline = Some("baseline");
        let base = "<!-- agent:exchange -->\n❯ prompt\n<!-- /agent:exchange -->\n###\n\n<!--\nold note\n-->\n";
        let content_current = "<!-- agent:exchange -->\n❯ prompt\n<!-- /agent:exchange -->\n###\n\n<!--\nedited note\n-->\n";
        let content_ours = "<!-- agent:exchange -->\n❯ prompt\n### Re: answer\nDone.\n<!-- /agent:exchange -->\n###\n\n<!--\nold note\n-->\n";
        let final_content = "<!-- agent:exchange -->\n❯ prompt\n### Re: answer\nDone.\n<!-- /agent:exchange -->\n###\n\n<!--\nedited note\n-->\n";

        assert_eq!(
            snapshot_persist_mode_with_current(
                baseline,
                base,
                content_current,
                content_ours,
                final_content
            ),
            SnapshotPersistMode::FinalContent
        );
        assert_eq!(
            snapshot_content_to_persist(
                snapshot_persist_mode_with_current(
                    baseline,
                    base,
                    content_current,
                    content_ours,
                    final_content
                ),
                content_ours,
                final_content
            ),
            final_content
        );
    }

    #[test]
    fn committed_snapshot_union_restores_new_post_exchange_gap_from_content_ours() {
        let base = concat!(
            "<!-- agent:exchange -->\n",
            "❯ prompt\n",
            "<!-- /agent:exchange -->\n",
            "<!-- agent:backlog -->\n",
            "<!-- /agent:backlog -->\n",
        );
        let content_current = base.replace(
            "<!-- agent:backlog -->",
            "###\n\n<!--\nnew scratch note\n-->\n\n<!-- agent:backlog -->",
        );
        let content_ours = base.replace("❯ prompt\n", "❯ prompt\n### Re: answer\nDone.\n");
        let final_content = content_ours.replace(
            "<!-- agent:backlog -->",
            "###\n\n<!--\nnew scratch note\n-->\n\n<!-- agent:backlog -->",
        );

        assert_eq!(
            snapshot_persist_mode_with_current(
                Some(base),
                base,
                &content_current,
                &content_ours,
                &final_content,
            ),
            SnapshotPersistMode::ContentOurs
        );

        let snapshot = committed_snapshot_union_excluding_carry_forward(
            base,
            &content_ours,
            &content_current,
            &final_content,
        );

        assert!(
            snapshot.contains("### Re: answer"),
            "agent response should still be committed: {snapshot}"
        );
        assert!(
            !snapshot.contains("new scratch note"),
            "new post-exchange scratch comments should carry forward: {snapshot}"
        );
    }

    #[test]
    fn committed_snapshot_union_restores_prompt_edit_in_existing_post_exchange_comment() {
        let base = concat!(
            "<!-- agent:exchange -->\n",
            "❯ prompt\n",
            "<!-- /agent:exchange -->\n",
            "###\n",
            "<!--\n",
            "-->\n\n",
            "<!-- agent:backlog -->\n",
            "<!-- /agent:backlog -->\n",
        );
        let live_prompt = "Does the operator need a follow-up email?";
        let content_current = base.replace("<!--\n-->", &format!("<!--\n{live_prompt}\n-->"));
        let content_ours = base.replace("❯ prompt\n", "❯ prompt\n### Re: answer\nDone.\n");
        let final_content = content_ours.replace("<!--\n-->", &format!("<!--\n{live_prompt}\n-->"));

        assert_eq!(
            snapshot_persist_mode_with_current(
                Some(base),
                base,
                &content_current,
                &content_ours,
                &final_content,
            ),
            SnapshotPersistMode::ContentOurs
        );

        let snapshot = committed_snapshot_union_excluding_carry_forward(
            base,
            &content_ours,
            &content_current,
            &final_content,
        );

        assert!(
            snapshot.contains("### Re: answer"),
            "agent response should still be committed: {snapshot}"
        );
        assert!(
            !snapshot.contains(live_prompt),
            "prompt text typed into an existing post-exchange comment should carry forward: {snapshot}"
        );
    }

    #[test]
    fn implicit_baseline_still_persists_final_merged_disk_state() {
        let content_ours =
            "<!-- agent:exchange -->\n### Re: answer\nDone.\n<!-- /agent:exchange -->\n";
        let final_content = "<!-- agent:exchange -->\n### Re: answer\nDone.\n❯ late follow-up\n<!-- /agent:exchange -->\n";

        assert_eq!(
            snapshot_persist_mode(None, content_ours, final_content),
            SnapshotPersistMode::FinalContent
        );
        assert_eq!(
            snapshot_content_to_persist(
                snapshot_persist_mode(None, content_ours, final_content),
                content_ours,
                final_content
            ),
            final_content
        );
    }

    #[test]
    fn explicit_baseline_keeps_final_content_when_delta_is_prior_streamed_agent_prefix() {
        let baseline = Some("baseline");
        let content_ours = "<!-- agent:exchange -->\nImplemented and verified.\n\nVerification:\n- `cargo test`\n<!-- /agent:exchange -->\n";
        let final_content = "<!-- agent:exchange -->\n### Re: orchestrate streaming — gpt-5\n\nImplemented and verified.\n\nVerification:\n- `cargo test`\n<!-- /agent:exchange -->\n";

        assert_eq!(
            snapshot_persist_mode(baseline, content_ours, final_content),
            SnapshotPersistMode::FinalContent
        );
        assert_eq!(
            snapshot_content_to_persist(
                snapshot_persist_mode(baseline, content_ours, final_content),
                content_ours,
                final_content
            ),
            final_content
        );
    }

    #[test]
    fn response_target_disjoint_from_user_edit_carries_queue_directives_forward() {
        let baseline = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ do #fix\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue auto -->\n",
            "- do [#fix]\n",
            "<!-- /agent:queue -->\n",
        );
        let ours = baseline.replace(
            "<!-- /agent:exchange -->",
            "### Re: do #fix — opus-4-8\n\nImplemented.\n<!-- /agent:exchange -->",
        );
        let candidate = ours.replace(
            "- do [#fix]\n<!-- /agent:queue -->",
            "- do [#fix]\n- do [#user-added-directive]\n<!-- /agent:queue -->",
        );

        assert!(!response_target_disjoint_from_user_edit(
            baseline,
            &ours,
            &candidate,
            |_, _, candidate| Some(candidate.to_string())
        ));
    }

    #[test]
    fn response_target_disjoint_from_user_edit_accepts_plain_outside_edit() {
        let baseline = concat!(
            "---\nsession: test\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ do #fix\n",
            "<!-- /agent:exchange -->\n\n",
            "<!--\nold parked note body\n-->\n",
        )
        .to_string();
        let ours = baseline.replace(
            "<!-- /agent:exchange -->",
            "### Re: do #fix — opus-4-8\n\nImplemented and verified with a long-enough response body to matter.\n<!-- /agent:exchange -->",
        );
        let candidate = ours.replace("old parked note body", "edited parked note body");

        assert!(response_target_disjoint_from_user_edit(
            &baseline,
            &ours,
            &candidate,
            |_, _, candidate| Some(candidate.to_string())
        ));
    }

    #[test]
    fn response_target_disjoint_from_user_edit_accepts_quoted_conflict_notation() {
        // `#editorauth4`: a session document that QUOTES conflict notation (as
        // agent-doc-bugs.md does) is not a conflict; only marks the merge added are.
        let baseline = concat!(
            "---\nsession: test\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "Blocks read `<<<<<<< yours`; inline reads `{~~yours~>agent~~}`.\n",
            "❯ do #fix\n",
            "<!-- /agent:exchange -->\n\n",
            "<!--\nold parked note body\n-->\n",
        )
        .to_string();
        let ours = baseline.replace(
            "<!-- /agent:exchange -->",
            "### Re: do #fix — opus-4-8\n\nImplemented and verified with a long-enough response body to matter.\n<!-- /agent:exchange -->",
        );
        let candidate = ours.replace("old parked note body", "edited parked note body");

        assert!(response_target_disjoint_from_user_edit(
            &baseline,
            &ours,
            &candidate,
            |_, _, candidate| Some(candidate.to_string())
        ));
        let with_new_mark = candidate.replace("edited parked", "{~~edited~>agent~~} parked");
        assert!(!response_target_disjoint_from_user_edit(
            &baseline,
            &ours,
            &candidate,
            move |_, _, _| Some(with_new_mark)
        ));
    }

    #[test]
    fn response_target_disjoint_from_user_edit_blocks_unproven_queue_deletion() {
        let baseline = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ do #fix\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue auto -->\n",
            "- do [#keep]\n",
            "<!-- /agent:queue -->\n\n",
            "<!--\nold parked note body\n-->\n",
        )
        .to_string();
        let ours = baseline.replace(
            "<!-- /agent:exchange -->",
            "### Re: do #fix — opus-4-8\n\nImplemented and verified with a long-enough response body to matter.\n<!-- /agent:exchange -->",
        );
        let candidate = ours
            .replace("- do [#keep]\n", "")
            .replace("old parked note body", "edited parked note body");

        assert!(!response_target_disjoint_from_user_edit(
            &baseline,
            &ours,
            &candidate,
            |_, _, candidate| Some(candidate.to_string())
        ));
    }

    #[test]
    fn response_target_disjoint_from_user_edit_blocks_response_rewrite_and_new_prompt() {
        let baseline = concat!(
            "<!-- agent:exchange patch=append -->\n",
            "❯ do #fix\n",
            "<!-- /agent:exchange -->\n",
        );
        let ours = baseline.replace(
            "<!-- /agent:exchange -->",
            "### Re: do #fix — opus-4-8\n\nImplemented the fix and verified it end to end.\n<!-- /agent:exchange -->",
        );
        let rewritten = ours.replace(
            "Implemented the fix and verified it end to end.",
            "User rewrote the committed response body inside the live buffer.",
        );
        let new_prompt = ours.replace(
            "<!-- /agent:exchange -->",
            "❯ a brand new prompt typed during closeout\n<!-- /agent:exchange -->",
        );

        for candidate in [rewritten, new_prompt, ours.clone()] {
            assert!(!response_target_disjoint_from_user_edit(
                baseline,
                &ours,
                &candidate,
                |_, _, candidate| Some(candidate.to_string())
            ));
        }
    }

    #[test]
    fn response_target_disjoint_from_user_edit_requires_clean_merge() {
        let baseline = concat!(
            "<!-- agent:exchange patch=append -->\n",
            "❯ do #fix\n",
            "<!-- /agent:exchange -->\n\n",
            "<!--\nold note\n-->\n",
        );
        let ours = baseline.replace(
            "<!-- /agent:exchange -->",
            "### Re: do #fix — opus-4-8\n\nImplemented.\n<!-- /agent:exchange -->",
        );
        let candidate = ours.replace("old note", "edited note");

        assert!(!response_target_disjoint_from_user_edit(
            baseline,
            &ours,
            &candidate,
            |_, _, _| None
        ));
        assert!(!response_target_disjoint_from_user_edit(
            baseline,
            &ours,
            &candidate,
            |_, _, _| Some("<<<<<<< conflict\n>>>>>>>".to_string())
        ));
    }

    #[test]
    fn reintroduced_reaped_guard_accepts_done_mark_and_rejects_live_reopen() {
        let reaped_ids = HashSet::from(["5bzd".to_string()]);
        let marked_done = concat!(
            "<!-- agent:backlog -->\n",
            "- [x] [#5bzd] completed routing fix\n",
            "<!-- /agent:backlog -->\n",
        );

        assert_eq!(
            detect_reintroduced_reaped_pending_ids(marked_done, &reaped_ids).unwrap(),
            Vec::<String>::new(),
            "the first --done phase is terminal work, not a stale editor resurrection"
        );

        let reopened = marked_done.replace("- [x]", "- [ ]");
        assert_eq!(
            detect_reintroduced_reaped_pending_ids(&reopened, &reaped_ids).unwrap(),
            vec!["5bzd".to_string()],
            "only an active/gated copy should block closeout as reintroduced"
        );
    }
}

#[test]
fn crdt_write_admission_backpressures_until_visible_ack() {
    assert_eq!(
        decide_crdt_write_admission(false),
        CrdtWriteAdmission::WaitForDeliveryProjection,
    );
    assert_eq!(
        decide_crdt_write_admission(true),
        CrdtWriteAdmission::ApplyLatest,
    );
}

#[test]
fn crdt_write_completion_defers_only_an_exact_retained_target() {
    use CrdtWriteCompletion::{
        BlockMissingRetention, RetainedForAsyncDelivery, VisibleAndAcknowledged,
    };

    for exact_target_retained in [false, true] {
        for async_delivery_recovery_active in [false, true] {
            for delivery_converged in [false, true] {
                let decision = decide_crdt_write_completion(CrdtWriteCompletionEvidence {
                    exact_target_retained,
                    async_delivery_recovery_active,
                    delivery_converged,
                });
                let expected = if delivery_converged {
                    VisibleAndAcknowledged
                } else if exact_target_retained && async_delivery_recovery_active {
                    RetainedForAsyncDelivery
                } else {
                    BlockMissingRetention
                };
                assert_eq!(decision, expected);
            }
        }
    }
}

#[test]
fn crdt_retry_admission_keeps_external_events_behind_backoff() {
    assert_eq!(
        decide_crdt_retry_admission(true),
        CrdtRetryAdmission::RetainUntilBackoffExpires,
    );
    assert_eq!(
        decide_crdt_retry_admission(false),
        CrdtRetryAdmission::StartDrain,
    );
}

#[test]
fn editor_delivery_admission_routes_each_liveness_registration_pair() {
    assert_eq!(
        decide_editor_delivery_admission(EditorDeliveryAdmissionFacts {
            reliable_editor_live: true,
            registration_available: true,
        }),
        EditorDeliveryAdmission::DeliverToLiveEditor,
    );
    assert_eq!(
        decide_editor_delivery_admission(EditorDeliveryAdmissionFacts {
            reliable_editor_live: true,
            registration_available: false,
        }),
        EditorDeliveryAdmission::RecoverThroughDocumentAuthority,
        "a temporarily missing registration must recover through retained document authority",
    );
    assert_eq!(
        decide_editor_delivery_admission(EditorDeliveryAdmissionFacts {
            reliable_editor_live: false,
            registration_available: false,
        }),
        EditorDeliveryAdmission::Detached,
    );
    assert_eq!(
        decide_editor_delivery_admission(EditorDeliveryAdmissionFacts {
            reliable_editor_live: false,
            registration_available: true,
        }),
        EditorDeliveryAdmission::RefuseIncompleteRegistration,
        "a registration without a reliable open-set fact must not receive recovery payloads",
    );
}

/// `#replayafterack`: fpe.md 2026-09-29 — the retained rebase left response
/// lines and a torn boundary tail after `<!-- /agent:done -->`.
#[test]
fn rebase_residue_outside_every_component_is_detected() {
    let cut = "## Queue\n<!-- agent:queue -->\n- slow?\n<!-- /agent:queue -->\n<!-- agent:done -->\n<!-- /agent:done -->\n";
    let target = cut;
    let rebased = format!("{cut}Recommend 4 vCPU / 8 GiB.\n60c81193 -->\n");
    assert!(rebase_introduces_unscoped_text(&rebased, cut, target));

    // Text the operator typed outside components is in the cut, so it is kept.
    let operator = format!("{cut}## Notes typed by the operator\n");
    assert!(!rebase_introduces_unscoped_text(
        &operator, &operator, target
    ));
    // Text the agent's own target adds outside components is intended.
    let agent_heading = format!("## Status\n{cut}");
    assert!(!rebase_introduces_unscoped_text(
        &agent_heading,
        cut,
        &agent_heading
    ));
    // Changes inside a component never count.
    let inside = cut.replace("- slow?\n", "- slow?\n- new item\n");
    assert!(!rebase_introduces_unscoped_text(&inside, cut, target));
}

/// `#queueretargetchild`: a stale disk target reused the reported attempt id
/// with different work text. The rejected retarget deleted the editor's parent
/// and left `#rebase` beneath the new tracker row.
#[test]
fn queue_attempt_retarget_cannot_reparent_operator_child() {
    let base = concat!(
        "<!-- agent:queue -->\n",
        "- ### ☑️ [#subagent:sample_rebase#1] https://github.com/example/sample-sdk/pull/344 ⟦published⟧\n",
        "<!-- /agent:queue -->\n",
    );
    let agent = concat!(
        "<!-- agent:queue -->\n",
        "- ### target node [#subagent:sample_rebase#1]\n",
        "- #tracker follow-up SAMPLE-347 [#q-tracker]\n",
        "<!-- /agent:queue -->\n",
    );
    let editor = concat!(
        "<!-- agent:queue -->\n",
        "- ### ☑️ [#subagent:sample_rebase#1] https://github.com/example/sample-sdk/pull/344 ⟦published⟧\n",
        "  - #rebase\n",
        "- Destination question? [#q-destination-1]\n",
        "- Destination question, clarified? [#q-destination-2]\n",
        "- do [#q-do]\n",
        "<!-- /agent:queue -->\n",
    );

    let rebased = rebase_agent_candidate_over_editor_cut(base, agent, editor).unwrap();
    assert!(!rebased.contains("target node"), "{rebased}");
    assert_eq!(rebased.matches("pull/344").count(), 1, "{rebased}");
    assert!(
        rebased.contains(concat!(
            "- ### ☑️ [#subagent:sample_rebase#1] https://github.com/example/sample-sdk/pull/344 ⟦published⟧\n",
            "  - #rebase\n",
        )),
        "the operator child must stay beneath its exact parent:\n{rebased}",
    );
    assert_eq!(
        rebased.matches("#tracker follow-up SAMPLE-347").count(),
        1,
        "{rebased}"
    );
    assert!(
        !rebased.contains("#tracker follow-up SAMPLE-347 [#q-tracker]\n  - #rebase"),
        "the child must never migrate beneath the tracker addition:\n{rebased}",
    );
}

#[cfg(test)]
mod status_patch_drop_tests {
    //! `#statuspatchdrop`: an agent component patch must survive the
    //! response-only rebase onto a newer editor cut (agent-doc-bugs.md,
    //! 2026-10-28 13:01Z: the closeout's `patch:status` won the cell merge, then
    //! vanished when the target was rebuilt from the editor cut plus the
    //! response, and nothing said so).
    use super::*;

    const LEGEND: &str = "Queue markers: 📥 pending · 🚧 running";

    fn doc(status_body: &str, exchange_tail: &str, queue: &str) -> String {
        format!(
            "---\nagent_doc_format: template\n---\n\n\
             ## Status <!-- agent:status patch=replace sync=\"##sync-release\" -->\n\
             {status_body}<!-- /agent:status -->\n\n\
             ## Exchange <!-- agent:exchange patch=append -->\n\
             ❯ release status?\n{exchange_tail}<!-- /agent:exchange -->\n\n\
             ## Queue <!-- agent:queue -->\n{queue}<!-- /agent:queue -->\n"
        )
    }

    fn status_body(payload: &str) -> String {
        format!(
            "\nMain is at `b6b9af6e15` (older prose).\n\n<!-- status:sync -->\n{payload}\n<!-- /status:sync -->\n\n{LEGEND}\n"
        )
    }

    fn status_of(content: &str) -> String {
        let components = agent_doc_element::element::parse(content).unwrap();
        components
            .iter()
            .find(|component| component.name == "status")
            .unwrap()
            .content(content)
            .to_string()
    }

    const AGENT_STATUS: &str =
        "\nReleased v0.35.559 from `5870713c02`.\n\nQueue markers: 📥 pending · 🚧 running\n";
    const RESPONSE: &str = "### Re: release status — opus\n\nReleased v0.35.559.\n";

    const CLOSED_TREE: &str = concat!(
        "- ### ~~do [#alpha]~~\n",
        "  - **Response [#r-0123456789ab]**\n",
        "    - **Timestamp:** 2026-11-05T19:10:10.000Z\n",
        "    - **Summary:** Alpha landed.\n",
        "    - **State:** Complete.\n",
        "    - **Guidance:** Safe to delete this completed row.\n",
    );
    const OPEN_REPLIES: &str = concat!(
        "- ### re [#parent] response\n",
        "  - first reply [#q-aaaaaaaaaaaa]\n",
        "  - second reply [#q-bbbbbbbbbbbb]\n",
    );
    const STRUCK_REPLIES: &str = concat!(
        "- ### re [#parent] response\n",
        "  - ~~first reply [#q-aaaaaaaaaaaa]~~\n",
        "    - **Response [#r-0123456789ab]**\n",
        "      - **Timestamp:** 2026-11-05T19:10:10.000Z\n",
        "      - **Summary:** The reply landed.\n",
        "      - **State:** Complete.\n",
        "      - **Guidance:** Keep the tree under [#parent]: [#parent] is still open.\n",
        "  - ~~second reply [#q-bbbbbbbbbbbb]~~\n",
        "    - **Closed by:** [#r-0123456789ab]\n",
    );

    fn queue_doc(queue: &str) -> String {
        format!(
            "---\nagent_doc_session: s1\nagent: claude\n---\n\n<!-- agent:exchange -->\n### Re: closeout\n\nDone.\n<!-- /agent:exchange -->\n\n<!-- agent:queue go -->\n{queue}<!-- /agent:queue -->\n"
        )
    }

    /// `#responsewrapperlossrootcause`: on 2026-11-05 the controller derived an
    /// answered-head strike over one cut, and a backlog route added queue rows
    /// before the write landed. The rebase over the newer cut kept
    /// `**Summary:**` and lost `**Response**`, `**Timestamp:**`, `**State:**`,
    /// `**Guidance:**` and `**Closed by:**`, because each of those repeats an
    /// earlier row's merge identity.
    #[test]
    fn a_stale_strike_target_keeps_its_whole_response_tree_over_a_newer_queue_row() {
        let routed = "- ### do [#routed]\n";
        let base = queue_doc(&format!("{CLOSED_TREE}{OPEN_REPLIES}"));
        let target = queue_doc(&format!("{CLOSED_TREE}{STRUCK_REPLIES}"));
        let cut = queue_doc(&format!("{routed}{CLOSED_TREE}{OPEN_REPLIES}"));

        let rebased = rebase_agent_candidate_over_editor_cut(&base, &target, &cut).unwrap();

        assert_eq!(
            rebased,
            queue_doc(&format!("{routed}{CLOSED_TREE}{STRUCK_REPLIES}"))
        );
        assert!(
            dropped_agent_rows(&base, &target, &cut, &rebased).is_empty(),
            "a carried response tree is not a dropped row: {rebased}"
        );
    }

    /// `#losefollowrows`: `queue report-complete` publishes the reported row's
    /// new lifecycle marker and its follow-up rows in one write. The live cut
    /// holds another binary projection of that same row. Neither the marker nor
    /// the shared `[#origin]` reference makes a follow-up row the operator's.
    #[test]
    fn losefollowrows_followups_land_when_their_parent_marker_changed_in_the_cut() {
        const AGENT_ROW: &str =
            "[#q-0123456789ab] follow-up: agent: check the sample output [#q-1111111111aa]";
        const DECISION: &str = "[#q-0123456789ab] follow-up: operator: choose the sample format [operator-verify] [#q-2222222222bb]";
        let parent = |marker: &str| {
            format!("- do [#tree]\n  - {marker}Compare the two samples. [#q-0123456789ab]\n")
        };
        let base = queue_doc(&format!("{}- later work\n", parent("")));
        let target = queue_doc(&format!(
            "{}  - {AGENT_ROW}\n  - 🙋 {DECISION}\n- later work\n",
            parent("☑️ [#subagent:sample#2] ")
        ));
        for cut_marker in ["", "🚧 [#subagent:sample#2] ", "☑️ [#subagent:sample#2] "] {
            let cut = queue_doc(&format!(
                "- typed meanwhile\n{}- later work\n",
                parent(cut_marker)
            ));
            let rebased = rebase_agent_candidate_over_editor_cut(&base, &target, &cut).unwrap();
            // The controller projects a report's retained write through this one.
            let retained = rebase_retained_target_over_editor_cut(&base, &target, &cut).unwrap();
            assert_eq!(retained, rebased, "{cut_marker:?}");
            for row in [AGENT_ROW, DECISION, "- typed meanwhile", "- later work"] {
                assert_eq!(
                    rebased.matches(row).count(),
                    1,
                    "{cut_marker:?} {row}: {rebased}"
                );
            }
            let dropped = dropped_agent_rows(&base, &target, &cut, &rebased);
            assert!(
                dropped.iter().all(|row| !row.row.contains("follow-up:")),
                "{cut_marker:?}: {dropped:?}"
            );
            // A retry over the landed document adds nothing.
            let again = rebase_agent_candidate_over_editor_cut(&base, &target, &rebased).unwrap();
            assert_eq!(again.matches(AGENT_ROW).count(), 1, "{again}");
            assert_eq!(again.matches(DECISION).count(), 1, "{again}");
        }
    }

    /// `#losefollowrows`: the rows `queue add` and `backlog add` write take the
    /// same rebase. Each names the reported item, and each lands beside an
    /// edit of that item's own row.
    #[test]
    fn losefollowrows_queue_add_and_backlog_add_rows_land_beside_a_changed_row() {
        let doc = |queue: &str, backlog: &str| {
            format!(
                "{}\n<!-- agent:backlog -->\n{backlog}<!-- /agent:backlog -->\n",
                queue_doc(queue)
            )
        };
        const HEAD: &str = "- [from:ci key=sample] do [#alpha]\n";
        const ITEM: &str = "- [ ] [#beta] follow-up: check what [#alpha] left\n";
        let base = doc("- do [#alpha]\n", "- [ ] [#alpha] Compare the samples\n");
        let target = doc(
            &format!("- ☑️ do [#alpha]\n{HEAD}"),
            &format!("{ITEM}- [ ] [#alpha] Compare the samples\n"),
        );
        let cut = doc(
            "- typed meanwhile\n- 🚧 do [#alpha]\n",
            "- [ ] [#alpha] Compare the three samples\n",
        );
        let rebased = rebase_agent_candidate_over_editor_cut(&base, &target, &cut).unwrap();
        for row in [HEAD, ITEM, "- typed meanwhile\n", "the three samples\n"] {
            assert_eq!(rebased.matches(row).count(), 1, "{row}: {rebased}");
        }
    }

    /// `#losefollowrows`: a landed follow-up row the operator deletes stays
    /// deleted while the agent rewrites its parent and its sibling stays.
    #[test]
    fn losefollowrows_an_operator_deleted_followup_stays_deleted() {
        const KEPT: &str =
            "  - [#q-0123456789ab] follow-up: agent: check the sample output [#q-1111111111aa]\n";
        const DELETED: &str =
            "  - [#q-0123456789ab] follow-up: agent: remove the old sample [#q-2222222222bb]\n";
        let parent = |marker: &str| {
            format!("- do [#tree]\n  - {marker}Compare the two samples. [#q-0123456789ab]\n")
        };
        let base = queue_doc(&format!("{}{KEPT}{DELETED}", parent("🚧 ")));
        let target = queue_doc(&format!("{}{KEPT}{DELETED}", parent("☑️ ")));
        let cut = queue_doc(&format!("{}{KEPT}", parent("🚧 ")));
        let rebased = rebase_agent_candidate_over_editor_cut(&base, &target, &cut).unwrap();
        assert!(!rebased.contains(DELETED), "{rebased}");
        assert_eq!(rebased.matches(KEPT).count(), 1, "{rebased}");
        assert!(rebased.contains("☑️"), "{rebased}");
    }

    /// `#rebasedroppedrowswarning`: the whole-component warning compares bodies.
    /// Keeping `**Summary:**` makes the queue body differ from the editor cut,
    /// so the wrapper rows lost around it used to be silent.
    #[test]
    fn a_rebase_that_keeps_only_the_summary_reports_the_dropped_wrapper_rows() {
        let routed = "- ### do [#routed]\n";
        let base = queue_doc(&format!("{CLOSED_TREE}{OPEN_REPLIES}"));
        let target = queue_doc(&format!("{CLOSED_TREE}{STRUCK_REPLIES}"));
        let cut = queue_doc(&format!("{routed}{CLOSED_TREE}{OPEN_REPLIES}"));
        let carried = rebase_agent_candidate_over_editor_cut(&base, &target, &cut).unwrap();
        let stripped = carried
            .lines()
            .filter(|line| {
                let trimmed = line.trim();
                !trimmed.starts_with("- **Response")
                    && !trimmed.starts_with("- **Timestamp:")
                    && !trimmed.starts_with("- **State:")
                    && !trimmed.starts_with("- **Guidance:")
                    && !trimmed.starts_with("- **Closed by:")
            })
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";

        assert!(
            dropped_agent_component_ops(&base, &target, &cut, &stripped).is_empty(),
            "summary and the strikes still differ from the editor cut: {stripped}"
        );
        let rows = dropped_agent_rows(&base, &target, &cut, &stripped);
        let labels: Vec<&str> = rows.iter().map(|row| row.row.as_str()).collect();
        assert_eq!(
            labels,
            vec![
                "- **Response [#r-0123456789ab]**",
                "- **Timestamp:** 2026-11-05T19:10:10.000Z",
                "- **State:** Complete.",
                "- **Guidance:** Keep the tree under [#parent]: [#parent] is still open.",
                "- **Closed by:** [#r-0123456789ab]",
            ],
            "{rows:?}"
        );
        assert!(
            rows.iter().all(|row| !row.operator_changed),
            "the operator added a different row; they did not edit these: {rows:?}"
        );
    }

    /// An operator edit of one row, kept by the rebase, is attributed to them.
    /// Another agent row landing in the same component keeps the whole-component
    /// warning silent, which is the hole the row report exists to close.
    #[test]
    fn dropped_agent_rows_attributes_an_operator_row_inside_a_carried_component() {
        let base = doc(&status_body("p"), "", "- do [#alpha]\n- do [#beta]\n");
        let target = doc(
            &status_body("p"),
            RESPONSE,
            "- do [#alpha] from the agent\n- do [#beta] kept\n",
        );
        let cut = doc(
            &status_body("p"),
            "",
            "- do [#alpha] from the operator\n- do [#beta]\n",
        );
        let rebased = doc(
            &status_body("p"),
            RESPONSE,
            "- do [#alpha] from the operator\n- do [#beta] kept\n",
        );

        assert!(
            dropped_agent_component_ops(&base, &target, &cut, &rebased).is_empty(),
            "{rebased}"
        );
        assert_eq!(
            dropped_agent_rows(&base, &target, &cut, &rebased),
            vec![DroppedAgentRow {
                component: "queue".to_string(),
                occurrence: 0,
                key: "id:alpha".to_string(),
                row: "- do [#alpha] from the agent".to_string(),
                operator_changed: true,
            }]
        );
    }

    /// A leaf merge that rewrites a row into neither side's text did not drop it.
    #[test]
    fn dropped_agent_rows_ignores_a_leaf_merged_row() {
        let base = doc(&status_body("p"), "", "- do [#alpha]\n");
        let target = doc(
            &status_body("p"),
            RESPONSE,
            "- do [#alpha] from the agent\n",
        );
        let cut = doc(&status_body("p"), "", "- do [#alpha] from the operator\n");
        let rebased = doc(
            &status_body("p"),
            RESPONSE,
            "- do [#alpha] from the agent and the operator\n",
        );

        assert!(dropped_agent_rows(&base, &target, &cut, &rebased).is_empty());
    }

    /// `#stricksnapshotdivergence`: the same rebase publishes the routed operator
    /// row on the live side only. That row is not the strike's effect, so the
    /// snapshot projection of the strike stays quiet. Dropping the strike's
    /// `**Closed by:**` row — the incident's wrapper loss, built by hand because
    /// generated rows no longer share a merge identity — is the disagreement.
    /// A snapshot that only catches up to a strike the live queue already holds
    /// stays quiet too, including when the live queue has an operator row the
    /// snapshot never stored.
    #[test]
    fn a_rebased_strike_logs_only_when_its_queue_effect_misses_the_snapshot() {
        let routed = "- ### do [#routed]\n";
        let base = queue_doc(&format!("{CLOSED_TREE}{OPEN_REPLIES}"));
        let target = queue_doc(&format!("{CLOSED_TREE}{STRUCK_REPLIES}"));
        let cut = queue_doc(&format!("{routed}{CLOSED_TREE}{OPEN_REPLIES}"));
        let rebased = rebase_agent_candidate_over_editor_cut(&base, &target, &cut).unwrap();

        assert!(
            strike_snapshot_queue_divergence(&base, &target, &rebased, &base, &target).is_none(),
            "an operator row the rebase carried in is not a snapshot disagreement"
        );

        let lossy = rebased.replacen("    - **Closed by:** [#r-0123456789ab]\n", "", 1);
        let divergence = strike_snapshot_queue_divergence(&base, &target, &lossy, &base, &target)
            .expect("a wrapper the live rebase dropped and the snapshot kept");
        assert_ne!(
            divergence.live_effect_delta_hash,
            divergence.snapshot_effect_delta_hash
        );
        assert!(divergence.live_effect_line_delta < divergence.snapshot_effect_line_delta);

        let untouched = queue_doc(&format!("{routed}{CLOSED_TREE}{STRUCK_REPLIES}"));
        assert!(
            strike_snapshot_queue_divergence(&untouched, &untouched, &untouched, &target, &target)
                .is_none(),
            "the same strike on a snapshot that lacks an untouched operator row stays quiet"
        );
        assert!(
            strike_snapshot_queue_divergence(&untouched, &untouched, &untouched, &base, &target)
                .is_none(),
            "a snapshot catching up to a strike the live queue already holds stays quiet"
        );

        let frontmatter_only = target.replace("agent: claude", "agent: codex");
        assert!(
            strike_snapshot_queue_divergence(&target, &target, &target, &target, &frontmatter_only)
                .is_none(),
            "bytes outside the queue are not a strike-target disagreement"
        );

        assert!(
            strike_snapshot_queue_divergence(&base, &target, &target, &base, &base).is_some(),
            "a head struck only on the live side disagrees with an unstruck snapshot"
        );
    }

    /// A tree inserted ahead of an older one must not renumber it: ordinal
    /// identities made the older tree's rows pair with the new tree's rows, and
    /// the last occurrence was the one dropped.
    #[test]
    fn a_response_tree_added_ahead_of_an_older_tree_leaves_the_older_tree_in_place() {
        let routed = "- ### do [#routed]\n";
        let base = queue_doc(&format!("{OPEN_REPLIES}{CLOSED_TREE}"));
        let target = queue_doc(&format!("{STRUCK_REPLIES}{CLOSED_TREE}"));
        let cut = queue_doc(&format!("{OPEN_REPLIES}{CLOSED_TREE}{routed}"));

        let rebased = rebase_agent_candidate_over_editor_cut(&base, &target, &cut).unwrap();

        assert_eq!(
            rebased,
            queue_doc(&format!("{STRUCK_REPLIES}{CLOSED_TREE}{routed}"))
        );
    }

    /// The incident shape: the merge base already carries the agent's status,
    /// the operator never touches status, but types a queue row while the
    /// response is in flight. The rebase must keep the status patch, the
    /// operator's row, and land the response once.
    #[test]
    fn response_rebase_keeps_the_agents_status_patch_when_the_operator_typed_elsewhere() {
        let base = doc(&status_body("Latest release: v0.35.558"), "", "- old row\n");
        let target = doc(AGENT_STATUS, RESPONSE, "- old row\n");
        let cut = doc(
            &status_body("Latest release: v0.35.558"),
            "",
            "- old row\n- typed while the response was in flight\n",
        );

        let rebased = rebase_agent_candidate_over_editor_cut(&base, &target, &cut).unwrap();

        assert_eq!(status_of(&rebased), AGENT_STATUS, "{rebased}");
        assert!(
            rebased.contains("- typed while the response was in flight"),
            "{rebased}"
        );
        assert_eq!(
            rebased.matches("### Re: release status").count(),
            1,
            "{rebased}"
        );
        assert!(dropped_agent_component_ops(&base, &target, &cut, &rebased).is_empty());

        // The retained-delivery path shares the same semantic owner.
        let retained = rebase_retained_target_over_editor_cut(&base, &target, &cut).unwrap();
        assert_eq!(status_of(&retained), AGENT_STATUS, "{retained}");
        assert!(retained.contains("- typed while the response was in flight"));
    }

    /// The editor already shows the response: whichever path rebases it, the
    /// status patch still lands and the response is not duplicated.
    #[test]
    fn response_already_visible_still_carries_the_status_patch() {
        let base = doc(&status_body("Latest release: v0.35.558"), "", "- old row\n");
        let target = doc(AGENT_STATUS, RESPONSE, "- old row\n");
        let cut = doc(
            &status_body("Latest release: v0.35.558"),
            RESPONSE,
            "- old row\n- typed\n",
        );

        let rebased = rebase_agent_candidate_over_editor_cut(&base, &target, &cut).unwrap();

        assert_eq!(status_of(&rebased), AGENT_STATUS, "{rebased}");
        assert!(rebased.contains("- typed\n"), "{rebased}");
        assert_eq!(
            rebased.matches("### Re: release status").count(),
            1,
            "{rebased}"
        );
    }

    /// When the operator edited status too, the per-cell authorship policy
    /// decides instead of the response shortcut silently keeping the cut:
    /// disjoint edits converge, so the operator's prose edit and the agent's
    /// payload both survive.
    #[test]
    fn operator_and_agent_status_edits_go_through_the_cell_policy() {
        let base_status = status_body("Latest release: v0.35.558");
        let base = doc(&base_status, "", "- old row\n");
        let agent_status =
            base_status.replace("Latest release: v0.35.558", "Latest release: v0.35.559");
        let target = doc(&agent_status, RESPONSE, "- old row\n");
        let operator_status = base_status.replace("(older prose)", "(operator note)");
        let cut = doc(&operator_status, "", "- old row\n");

        let rebased = rebase_agent_candidate_over_editor_cut(&base, &target, &cut).unwrap();

        let status = status_of(&rebased);
        assert!(status.contains("Latest release: v0.35.559"), "{status}");
        assert!(status.contains("(operator note)"), "{status}");
        assert!(!status.contains("v0.35.558"), "{status}");
    }

    /// An operator-owned component the agent and the operator both changed
    /// keeps the operator's edit (cell policy), and the drop is reported as
    /// the operator's, never as a silent defect.
    #[test]
    fn dropped_agent_component_ops_attributes_operator_owned_drops() {
        let base = doc(&status_body("p"), "", "- row\n");
        let target = doc(&status_body("p"), RESPONSE, "- agent row\n");
        let cut = doc(&status_body("p"), "", "- operator row\n");
        let rebased = cut.clone();

        assert_eq!(
            dropped_agent_component_ops(&base, &target, &cut, &rebased),
            vec![DroppedAgentComponentOp {
                component: "queue".to_string(),
                occurrence: 0,
                operator_changed: true,
            }]
        );
        // The unjustified case: the operator never touched status.
        let status_target = doc(AGENT_STATUS, RESPONSE, "- row\n");
        assert_eq!(
            dropped_agent_component_ops(&base, &status_target, &base, &base),
            vec![DroppedAgentComponentOp {
                component: "status".to_string(),
                occurrence: 0,
                operator_changed: false,
            }]
        );
    }

    fn with_section_before_exchange(doc: &str, section: &str) -> String {
        doc.replacen(
            "## Exchange <!-- agent:exchange patch=append -->\n",
            &format!("{section}## Exchange <!-- agent:exchange patch=append -->\n"),
            1,
        )
    }

    /// `#recapcreaterebasecarry`: the response shortcut used to refuse any
    /// layout change, so the first `agent:recap` (and a status patch beside it)
    /// vanished with `dropped_agent_component_ops` empty.
    #[test]
    fn response_rebase_carries_a_recap_the_agent_created() {
        let recap = "## Recap <!-- agent:recap patch=replace -->\nThe cycle committed.\n<!-- /agent:recap -->\n\n";
        let base = doc(&status_body("Latest release: v0.35.558"), "", "- old row\n");
        let target =
            with_section_before_exchange(&doc(AGENT_STATUS, RESPONSE, "- old row\n"), recap);
        let cut = doc(
            &status_body("Latest release: v0.35.558"),
            RESPONSE,
            "- old row\n- typed\n",
        );

        let carried =
            carry_agent_component_ops_onto_response_rebase(&base, &target, &cut, cut.clone());
        assert!(carried.contains("The cycle committed."), "{carried}");
        assert!(carried.contains("- typed\n"), "{carried}");
        assert_eq!(status_of(&carried), AGENT_STATUS, "{carried}");
        assert_eq!(
            carried.matches("### Re: release status").count(),
            1,
            "{carried}"
        );
        assert!(
            carried.find("<!-- /agent:status -->").unwrap() < carried.find("agent:recap").unwrap()
        );
        assert!(
            carried.find("<!-- /agent:recap -->").unwrap() < carried.find("## Exchange").unwrap()
        );
        assert!(dropped_agent_component_ops(&base, &target, &cut, &carried).is_empty());

        let rebased = rebase_agent_candidate_over_editor_cut(&base, &target, &cut).unwrap();
        assert!(rebased.contains("The cycle committed."), "{rebased}");
        assert_eq!(status_of(&rebased), AGENT_STATUS, "{rebased}");
        assert!(rebased.contains("- typed\n"), "{rebased}");
        assert!(dropped_agent_component_ops(&base, &target, &cut, &rebased).is_empty());
    }

    /// A `patch:todo` that creates `agent:todo` is the same hole: the component
    /// is new, so the shared-layout carry used to return the editor cut unchanged.
    #[test]
    fn response_rebase_carries_a_todo_the_agent_created_beside_a_status_patch() {
        let todo = "## Todo\n\n<!-- agent:todo priority -->\n- [ ] [#recapcreaterebasecarry] carry the created component\n<!-- /agent:todo -->\n\n";
        let base = doc(&status_body("Latest release: v0.35.558"), "", "- old row\n");
        let target =
            with_section_before_exchange(&doc(AGENT_STATUS, RESPONSE, "- old row\n"), todo);
        let cut = doc(
            &status_body("Latest release: v0.35.558"),
            "",
            "- old row\n- typed while the response was in flight\n",
        );

        let rebased = rebase_agent_candidate_over_editor_cut(&base, &target, &cut).unwrap();

        assert!(
            rebased.contains("- [ ] [#recapcreaterebasecarry] carry the created component"),
            "{rebased}"
        );
        assert_eq!(status_of(&rebased), AGENT_STATUS, "{rebased}");
        assert!(
            rebased.contains("- typed while the response was in flight"),
            "{rebased}"
        );
        assert_eq!(
            rebased.matches("### Re: release status").count(),
            1,
            "{rebased}"
        );
        assert!(dropped_agent_component_ops(&base, &target, &cut, &rebased).is_empty());
        assert!(
            rebased.find("<!-- /agent:queue -->").unwrap() < rebased.find("agent:todo").unwrap(),
            "todo lands at its canonical slot, after queue: {rebased}"
        );
    }

    /// Disjoint status edits still converge when the only layout change is the
    /// component the agent created. The cell merge used to fall back and drop
    /// both the status edit and the new component.
    #[test]
    fn created_recap_does_not_block_the_cell_policy_on_status() {
        let recap = "## Recap <!-- agent:recap patch=replace -->\nThe cycle committed.\n<!-- /agent:recap -->\n\n";
        let base_status = status_body("Latest release: v0.35.558");
        let base = doc(&base_status, "", "- old row\n");
        let agent_status =
            base_status.replace("Latest release: v0.35.558", "Latest release: v0.35.559");
        let target =
            with_section_before_exchange(&doc(&agent_status, RESPONSE, "- old row\n"), recap);
        let operator_status = base_status.replace("(older prose)", "(operator note)");
        let cut = doc(&operator_status, RESPONSE, "- old row\n");

        let rebased = rebase_agent_candidate_over_editor_cut(&base, &target, &cut).unwrap();
        let status = status_of(&rebased);
        assert!(status.contains("Latest release: v0.35.559"), "{status}");
        assert!(status.contains("(operator note)"), "{status}");
        assert!(rebased.contains("The cycle committed."), "{rebased}");
        assert!(dropped_agent_component_ops(&base, &target, &cut, &rebased).is_empty());
    }

    /// When the carry cannot land the created component, the drop is visible.
    /// An editor that already holds its own copy keeps that copy.
    #[test]
    fn a_created_component_left_behind_is_reported_dropped() {
        let agent_recap =
            "## Recap <!-- agent:recap patch=replace -->\nAgent recap.\n<!-- /agent:recap -->\n\n";
        let operator_recap = "## Recap <!-- agent:recap patch=replace -->\nOperator recap.\n<!-- /agent:recap -->\n\n";
        let base = doc(&status_body("p"), "", "- row\n");
        let target =
            with_section_before_exchange(&doc(&status_body("p"), RESPONSE, "- row\n"), agent_recap);
        let untouched = base.clone();

        assert_eq!(
            dropped_agent_component_ops(&base, &target, &untouched, &untouched),
            vec![DroppedAgentComponentOp {
                component: "recap".to_string(),
                occurrence: 0,
                operator_changed: false,
            }]
        );

        let cut = with_section_before_exchange(
            &doc(&status_body("p"), RESPONSE, "- row\n"),
            operator_recap,
        );
        let rebased = rebase_agent_candidate_over_editor_cut(&base, &target, &cut).unwrap();
        assert!(rebased.contains("Operator recap."), "{rebased}");
        assert!(!rebased.contains("Agent recap."), "{rebased}");
        assert_eq!(
            dropped_agent_component_ops(&base, &target, &cut, &rebased),
            vec![DroppedAgentComponentOp {
                component: "recap".to_string(),
                occurrence: 0,
                operator_changed: true,
            }]
        );
    }
}

#[cfg(test)]
#[path = "write_policy_struck_id_tests.rs"]
mod struck_id_tests;

#[cfg(test)]
#[path = "write_policy_retained_fixed_point_tests.rs"]
mod retained_fixed_point_tests;

#[cfg(test)]
#[path = "write_policy_large_document_tests.rs"]
mod large_document_tests;
