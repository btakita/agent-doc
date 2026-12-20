//! Pure queue free-text admission policy.
//!
//! Orchestration owns file IO and document mutation. This module owns the
//! queue-specific question: which queue prompt text is eligible to become
//! tracked backlog work, and which queue-origin prompts may be admitted for the
//! current maintenance pass.

use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result};

/// Queue-origin prompt admission scope for a maintenance pass.
#[derive(Debug, Clone, Default)]
pub enum FreeTextAdmissionScope {
    /// Admit no queue-origin prompts.
    #[default]
    None,
    /// Admit every actionable queue-origin prompt.
    All,
    /// Admit only queue-origin prompts whose normalized keys are listed.
    NormalizedKeys(HashSet<String>),
}

impl FreeTextAdmissionScope {
    /// Whether a raw queue prompt is actionable and allowed by this scope.
    pub fn allows_prompt(&self, text: &str) -> bool {
        if !free_text_prompt_is_backlog_task(text) {
            return false;
        }
        match self {
            Self::None => false,
            Self::All => true,
            Self::NormalizedKeys(keys) => {
                let key = crate::queue_response::normalize_for_answer_match(
                    &normalize_admitted_free_text(text),
                );
                keys.contains(&key)
            }
        }
    }
}

/// Normalize prompt text before using it as admitted backlog work.
///
/// Binary-owned queue projection (lifecycle markers such as `☑️`/`🚧`, the
/// `[#owner#generation]` attempt annotation) is never work text, so it never
/// reaches the backlog: promoting a claimed or reported head once produced
/// `- [ ] ☑️ [#movedsingleplugin] ☑️ [#subagent:jbsingleplugin#1] Have we …`.
/// Operator pins are kept.
pub fn normalize_admitted_free_text(text: &str) -> String {
    let text = text.trim().trim_start_matches('❯').trim();
    agent_doc_document::queue_projection::strip_in_progress_marker(text)
        .trim()
        .to_string()
}

/// The backlog text a queue prompt is admitted as.
///
/// `#queuecruft`: a bulleted queue item that wraps onto lazy or indented
/// continuation lines is ONE item (see `document_queue::parse_spans`). Its lines
/// are joined with single spaces into the one-line backlog item text, so every
/// continuation line's words survive the promotion. A fenced multiline prompt
/// (`~~~prompt` / `---`) keeps its line structure: the backlog renders those as
/// item continuation, and literal fenced examples must stay literal.
///
/// Compatibility: if an older caller supplies a folded `#nestedsubprompts`
/// prompt, its child rows stay nested rather than flattening into prose.
/// Canonical queue parsing admits one leaf at a time, in its authored slot.
pub fn admitted_prompt_text(prompt: &crate::document_queue::QueuePrompt) -> String {
    if !prompt.multiline
        && let (head, Some(block)) =
            agent_doc_element_queue::subprompts::split_subprompt_block(&prompt.text)
    {
        let head = crate::document_queue::QueuePrompt {
            text: head.to_string(),
            ..prompt.clone()
        };
        let joined = format!("{}\n{}", admitted_prompt_text(&head), block.trim_end());
        return agent_doc_element_queue::subprompts::strip_subprompt_projections(&joined)
            .unwrap_or(joined);
    }
    if prompt.multiline || !prompt.text.contains('\n') {
        return normalize_admitted_free_text(&prompt.text);
    }
    let joined = prompt
        .text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    normalize_admitted_free_text(&joined)
}

/// True when free text is suitable to materialize as tracked backlog work.
///
/// `#halftypedcoin`: text the shared typing gate calls plainly unfinished
/// (`Add a ``, `… publish the`, an open delimiter) is never coined into a
/// backlog id, however long it has been quiet: a coined id is durable, and a
/// half-typed stub plus the operator's finished line beside it is a meaningless
/// item and a duplicate. The line stays free text until it reads finished.
///
/// An opening question sentence with more text after it is the same prompt
/// target as a line that ends with `?` (`#freetextqueue`). `Is this tree still
/// blocked? If not, update the head run item.` is one backlog task. A question
/// later in a prose paragraph is not.
pub fn free_text_prompt_is_backlog_task(text: &str) -> bool {
    let trimmed = normalize_admitted_free_text(text);
    !trimmed.is_empty()
        && !trimmed.starts_with('/')
        && !trimmed.starts_with('#')
        && !crate::queue_heads::is_do_directive(&trimmed)
        && (agent_doc_prompt_lines::text_line_looks_like_prompt_target(&trimmed)
            || line_has_interior_question(&trimmed))
        && !free_text_looks_unfinished(&trimmed)
        // `#responserowqueuehead`: generated response structure is never work.
        && !agent_doc_markdown_ast::overlay::is_generated_response_structure_row(&trimmed)
        // `#treestatusquery`: the binary answers a status query itself.
        && agent_doc_markdown_ast::tree_status_row::status_query_kind(&trimmed).is_none()
}

/// Whether the queue entry at `index` sits in an operator-reply slot
/// (`#replyasbacklog`): text the operator typed to answer something agent-doc
/// asked, not work of its own.
///
/// A reply is decision evidence for the row it answers and must stay the
/// operator's words. Coining it into a backlog id and replacing the row with
/// `do [#id]` made the dispatch preamble quote `do [#want]` instead of "Why do
/// we want this?", and turned an answer under an offered choice into
/// `do [#q-c2010d98af04]` (its own stable handle minted as the backlog id).
///
/// The slot is structural, never a text guess:
/// - any row inside a waiting item's packet
///   ([`crate::waiting_packet::is_packet_row`]);
/// - any row beneath a `**Choices:**` label (an offered choice and its
///   answers);
/// - any row beneath an operator request: the request-key row
///   `[#subagent-operator-request-x]`, or a work row carrying that request
///   annotation, whose live sub-prompt is the answer (`#subpromptanswer`);
/// - any row beneath an operator gate: a row that waits on the operator
///   inline (`[operator-verify]` with no verdict, resting as `🙋`), such as
///   `🙋 [#q-…] follow-up: operator: … [operator-verify] [#q-…]`. The answer
///   attaches to that row and its generated id (`#replyasbacklog`); its claim
///   key is the gate's nest vector (`… [#q-…]: approved`).
///
/// Free text nested under an ordinary work row is not a reply and keeps its
/// in-place promotion (`#queuenest`).
pub fn entry_is_operator_reply_slot(
    entries: &[crate::document_queue::QueueEntry],
    index: usize,
) -> bool {
    use crate::waiting_packet::entry_list_indent;
    if crate::waiting_packet::is_packet_row(entries, index) {
        return true;
    }
    let Some(mut depth) = entries.get(index).and_then(entry_list_indent) else {
        return false;
    };
    for candidate in (0..index).rev() {
        let Some(indent) = entry_list_indent(&entries[candidate]) else {
            continue;
        };
        if indent >= depth {
            continue;
        }
        if row_solicits_operator_reply(&entries[candidate]) {
            return true;
        }
        if indent == 0 {
            return false;
        }
        depth = indent;
    }
    false
}

/// A plain yes/no answer nested directly under a question is the executable
/// leaf of that question. Keep both authored rows intact so promotion cannot
/// split the decision or fold the leaf into a newly tracked parent.
fn plain_question_reply_parent(
    entries: &[crate::document_queue::QueueEntry],
    index: usize,
) -> Option<usize> {
    use crate::document_queue::QueueEntry;
    use crate::waiting_packet::entry_list_indent;

    let QueueEntry::Prompt(reply) = entries.get(index)? else {
        return None;
    };
    if reply.indent == 0 || reply.ordered_marker.is_some() || reply.multiline {
        return None;
    }
    let work = admitted_prompt_text(reply);
    let work = agent_doc_element_queue::strip_generated_queue_prompt_id_annotation(&work);
    let answer = work.trim().trim_end_matches(['.', '!']);
    if !answer.eq_ignore_ascii_case("yes") && !answer.eq_ignore_ascii_case("no") {
        return None;
    }
    let (parent, entry) = entries[..index]
        .iter()
        .enumerate()
        .rev()
        .find(|(_, entry)| entry_list_indent(entry).is_some_and(|indent| indent < reply.indent))?;
    let (QueueEntry::Prompt(question) | QueueEntry::Completed(question)) = entry else {
        return None;
    };
    is_written_question(question).then_some(parent)
}

fn is_written_question(prompt: &crate::document_queue::QueuePrompt) -> bool {
    let text = agent_doc_element_queue::strip_generated_queue_prompt_id_annotation(
        &admitted_prompt_text(prompt),
    );
    let text = text.trim();
    text.ends_with('?') || line_has_interior_question(text)
}

fn entry_must_keep_authored_text(
    entries: &[crate::document_queue::QueueEntry],
    index: usize,
) -> bool {
    use crate::document_queue::QueueEntry;
    use crate::waiting_packet::entry_list_indent;

    if entry_is_operator_reply_slot(entries, index)
        || plain_question_reply_parent(entries, index).is_some()
    {
        return true;
    }
    let Some(QueueEntry::Prompt(question)) = entries.get(index) else {
        return false;
    };
    is_written_question(question)
        && entries
            .iter()
            .enumerate()
            .skip(index + 1)
            .take_while(|(_, entry)| {
                entry_list_indent(entry).is_none_or(|indent| indent > question.indent)
            })
            .any(|(child, _)| plain_question_reply_parent(entries, child) == Some(index))
}

/// An ancestor row whose descendants are answers: a `**Choices:**` label or an
/// operator request (key row or request-annotated work row).
fn row_solicits_operator_reply(entry: &crate::document_queue::QueueEntry) -> bool {
    let body = match entry {
        crate::document_queue::QueueEntry::Prompt(prompt)
        | crate::document_queue::QueueEntry::Completed(prompt) => {
            agent_doc_element_queue::subprompts::head_without_subprompts(&prompt.text).to_string()
        }
        crate::document_queue::QueueEntry::Freeform(line) => {
            let first = line.lines().next().unwrap_or_default().trim_start();
            match ["- ", "* ", "+ "]
                .iter()
                .find_map(|bullet| first.strip_prefix(bullet))
            {
                Some(body) => body.to_string(),
                None => return false,
            }
        }
        _ => return false,
    };
    let row = agent_doc_markdown_ast::reply_row::reply_row_text(&body);
    let work = agent_doc_element_queue::strip_attempt_projection_prefix(&row).trim();
    if work == "**Choices:**" {
        return true;
    }
    // `#replyasbacklog`: a row that waits on the operator (an inline
    // `[operator-verify]` with no verdict yet, resting as `🙋`) is answered by
    // the child line typed under it (`#gatereplyclose`). That answer belongs
    // to the row and its generated `[#q-…]` id; coining it made `approved`
    // its own backlog item and `do [#approved]` a fresh queue head.
    if crate::queue_continuation::head_awaits_operator_inline(work) {
        return true;
    }
    if let Some((id, after)) = work
        .strip_prefix("[#")
        .and_then(|rest| rest.split_once(']'))
        && agent_doc_document::queue_projection::is_reserved_operator_action_id(id)
        && matches!(after.trim(), "" | ":")
    {
        return true;
    }
    !agent_doc_document::queue_projection::operator_request_annotation_ids(work).is_empty()
}

/// The item opens with a question sentence and then continues.
///
/// A query-string `?` (`https://host/path?x=1`) has no whitespace after it and
/// is not a sentence. A `.` or `!` before that `?` means the question is not
/// the opening sentence, so a prose paragraph that asks something later stays
/// prose. A line that ends with `?` is already a prompt target.
fn line_has_interior_question(text: &str) -> bool {
    let Some(idx) = text.find('?') else {
        return false;
    };
    let before = &text[..idx];
    if before.chars().any(|ch| matches!(ch, '.' | '!')) {
        return false;
    }
    let before_has_word = before
        .chars()
        .rev()
        .find(|ch| !ch.is_whitespace())
        .is_some_and(|ch| ch.is_alphanumeric());
    let after = &text[idx + 1..];
    before_has_word && after.starts_with(char::is_whitespace) && !after.trim().is_empty()
}

/// The shared typing gate's structural verdict (`#steeringtypinggate`):
/// true when the text is plainly still being typed.
fn free_text_looks_unfinished(text: &str) -> bool {
    agent_doc_debounce::edit_settle::completion_signal(text)
        == agent_doc_debounce::edit_settle::CompletionSignal::Incomplete
}

/// Typing-gate evidence for coining free text into backlog ids
/// (`#halftypedcoin`).
///
/// Preflight's operator-edit quiescence wait (`#qheadcomposing`) observes the
/// live text while the operator types. When it saw edits, it knows the text it
/// last settled on and how long ago that text last changed. A queue line that
/// is not in that settled text appeared (or changed) after the wait returned:
/// the operator is still typing it. Each candidate line goes through the same
/// [`agent_doc_debounce::edit_settle::settle_decision`] steering delivery
/// reads; a line the gate holds is left as free text for this pass instead of
/// being coined.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FreeTextCoinGate {
    /// `None`: no edit was observed during preflight, so there is no live
    /// typing evidence and only the structural rule applies.
    pub observed: Option<FreeTextCoinObservation>,
    /// The document's quiet window.
    pub debounce_ms: u64,
    /// Hard max-hold, past which a structurally finished line coins anyway.
    pub max_hold_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FreeTextCoinObservation {
    /// The text the quiescence wait last observed.
    pub settled_text: String,
    /// How long before this maintenance pass that text last changed.
    pub quiet_for_ms: u64,
}

impl FreeTextCoinGate {
    /// No live typing evidence: only the structural rule applies.
    pub fn structural_only() -> Self {
        Self::default()
    }

    /// The settle decision for coining one queue prompt.
    pub fn decision(&self, text: &str) -> agent_doc_debounce::edit_settle::SettleDecision {
        use agent_doc_debounce::edit_settle::{
            CompletionSignal, SettleDecision, SettleInputs, completion_signal,
            has_unbalanced_delimiters, settle_decision,
        };
        let normalized = normalize_admitted_free_text(text);
        let signal = completion_signal(&normalized);
        if signal == CompletionSignal::Incomplete {
            // Never coined on quiescence or max-hold: an unfinished line stays
            // free text rather than becoming a durable stub id.
            return SettleDecision::Held {
                recheck_after_ms: (self.debounce_ms / 2).max(100),
            };
        }
        let Some(observed) = &self.observed else {
            return SettleDecision::Settled;
        };
        let quiet_for_ms = if text_present_in_settled(&normalized, &observed.settled_text) {
            observed.quiet_for_ms
        } else {
            0
        };
        settle_decision(SettleInputs {
            quiet_for_ms: Some(quiet_for_ms),
            stable_for_ms: None,
            held_for_ms: quiet_for_ms,
            debounce_ms: self.debounce_ms,
            max_hold_ms: self.max_hold_ms,
            signal,
            unbalanced_delimiters: has_unbalanced_delimiters(&normalized),
            verdict: None,
        })
    }

    /// Whether the gate lets this queue prompt be coined in this pass.
    pub fn allows_coining(&self, text: &str) -> bool {
        self.decision(text).deliver()
    }

    /// `#inboxdup`: whether maintenance may prefix a cosmetic `📥` onto a bare
    /// row. With no live observation, a saved document still receives the
    /// marker. While the operator-edit wait has an observation, the row follows
    /// the same settle decision as coining, so a line still being typed is not
    /// rewritten. A navigation heading or a stable `[#q-…]` identity added
    /// during this pass is presentation, not a new edit.
    pub fn allows_cosmetic_pending(&self, text: &str) -> bool {
        if self.observed.is_none() {
            return true;
        }
        let text = text.trim().strip_prefix("### ").unwrap_or(text.trim());
        self.allows_coining(without_trailing_prompt_identity(text))
    }

    /// `#promptseen`: agent-doc has seen this prompt and prepare has not emitted
    /// it yet. The prefix for that interval is the seen glyph `👀`.
    ///
    /// True when a live observation contains the line and the line is not
    /// plainly unfinished. Quiet time stays with [`Self::allows_cosmetic_pending`]:
    /// once that gate opens, prepare emits `📥` instead. No observation, an
    /// unfinished line, and a line absent from the settled text stay unmarked.
    pub fn seen_prompt_awaiting_prepare_emit(&self, text: &str) -> bool {
        let Some(observed) = &self.observed else {
            return false;
        };
        let text = text.trim().strip_prefix("### ").unwrap_or(text.trim());
        let work = normalize_admitted_free_text(without_trailing_prompt_identity(text));
        if work.is_empty()
            || agent_doc_debounce::edit_settle::completion_signal(&work)
                == agent_doc_debounce::edit_settle::CompletionSignal::Incomplete
        {
            return false;
        }
        text_present_in_settled(&work, &observed.settled_text)
    }
}

/// Drop one trailing stable prompt id (` [#q-…]`) so a marker decision sees
/// the operator's line rather than the identity maintenance just admitted.
fn without_trailing_prompt_identity(text: &str) -> &str {
    let end = text.trim_end().len();
    let head = &text[..end];
    let Some(start) = head.rfind(" [#q-") else {
        return head;
    };
    let token = &head[start + 1..];
    if token.starts_with("[#q-")
        && token.ends_with(']')
        && token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'#' | b'-' | b'[' | b']'))
    {
        return head[..start].trim_end();
    }
    head
}

/// True when every line of `text` already stood as a whole line (modulo list
/// marker) in `settled`: the line existed, unchanged, when the operator last
/// paused.
fn text_present_in_settled(text: &str, settled: &str) -> bool {
    let strip_marker = |line: &str| -> String {
        let t = line.trim();
        let t = t
            .strip_prefix("- ")
            .or_else(|| t.strip_prefix("* "))
            .or_else(|| t.strip_prefix("+ "))
            .unwrap_or_else(|| {
                let digits = t.chars().take_while(char::is_ascii_digit).count();
                if digits > 0 && (t[digits..].starts_with(". ") || t[digits..].starts_with(") ")) {
                    &t[digits + 2..]
                } else {
                    t
                }
            });
        normalize_admitted_free_text(t)
    };
    let settled_lines: HashSet<String> = settled.lines().map(strip_marker).collect();
    let mut any = false;
    for line in text
        .lines()
        .map(strip_marker)
        .filter(|line| !line.is_empty())
    {
        any = true;
        if !settled_lines.contains(&line) {
            return false;
        }
    }
    any
}

/// Narrow a queue admission scope to the prompts the typing gate lets coin
/// this pass (`#halftypedcoin`). Returns the narrowed scope and the raw texts
/// of the prompts it held back.
pub fn gate_free_text_admission_scope(
    scope: FreeTextAdmissionScope,
    entries: &[crate::document_queue::QueueEntry],
    gate: &FreeTextCoinGate,
) -> (FreeTextAdmissionScope, Vec<String>) {
    if matches!(scope, FreeTextAdmissionScope::None) {
        return (scope, Vec::new());
    }
    let mut allowed = HashSet::new();
    let mut held = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        let crate::document_queue::QueueEntry::Prompt(prompt) = entry else {
            continue;
        };
        if !scope.allows_prompt(&prompt.text) || entry_must_keep_authored_text(entries, index) {
            continue;
        }
        if gate.allows_coining(&prompt.text) {
            allowed.insert(crate::queue_response::normalize_for_answer_match(
                &normalize_admitted_free_text(&prompt.text),
            ));
        } else {
            held.push(prompt.text.clone());
        }
    }
    if held.is_empty() {
        return (scope, held);
    }
    let narrowed = if allowed.is_empty() {
        FreeTextAdmissionScope::None
    } else {
        FreeTextAdmissionScope::NormalizedKeys(allowed)
    };
    (narrowed, held)
}

/// Match the editor race where queue maintenance admitted a partial free-text
/// draft into backlog and the editor then projected the continued draft beside
/// the generated `do [#id]` head. The adjacency and strict-prefix requirements
/// keep intentionally similar, independently queued tasks distinct.
fn adjacent_snapshot_extension_claims(
    entries: &[crate::document_queue::QueueEntry],
    existing_items: &[agent_doc_element_backlog::backlog::PendingItem],
    actionable_keys: &HashSet<String>,
) -> Vec<(String, String, String, usize)> {
    let mut provisional = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        let crate::document_queue::QueueEntry::Prompt(prompt) = entry else {
            continue;
        };
        if entry_must_keep_authored_text(entries, index) {
            continue;
        }
        let new_text = admitted_prompt_text(prompt);
        let new_key = crate::queue_response::normalize_for_answer_match(&new_text);
        if new_key.is_empty() || !actionable_keys.contains(&new_key) {
            continue;
        }

        let adjacent_ids = [index.checked_sub(1), index.checked_add(1)]
            .into_iter()
            .flatten()
            .filter_map(|neighbor_index| {
                entries.get(neighbor_index).and_then(|neighbor| {
                    crate::queue_projection::queue_entry_do_id(neighbor)
                        .map(|id| (id, neighbor_index))
                })
            })
            .collect::<HashMap<_, _>>();
        let mut candidates = existing_items
            .iter()
            .filter(|item| item.state != agent_doc_element_backlog::backlog::PendingState::Done)
            .filter(|item| adjacent_ids.contains_key(&item.id.trim().to_ascii_lowercase()))
            .filter_map(|item| {
                let old_key = crate::queue_response::normalize_for_answer_match(&item.text);
                // `#halftypedcoin`: a stub coined from a half-typed line
                // (`Add a ``) is too short for the prefix floor, but the typing
                // gate already says it was unfinished, so the operator's
                // continued line is its completion, not a second task.
                let prefix_floor_met = old_key.len() >= 8 || free_text_looks_unfinished(&item.text);
                (!old_key.is_empty()
                    && prefix_floor_met
                    && new_key.len() > old_key.len()
                    && new_key.starts_with(&old_key))
                .then(|| (item.id.trim().to_ascii_lowercase(), new_text.clone()))
            })
            .collect::<Vec<_>>();
        candidates.sort();
        candidates.dedup();
        if let [candidate] = candidates.as_slice() {
            let superseded_index = adjacent_ids[&candidate.0];
            provisional.push((
                new_key,
                candidate.0.clone(),
                candidate.1.clone(),
                superseded_index,
            ));
        }
    }

    let mut claims_per_id = HashMap::<String, usize>::new();
    for (_, id, _, _) in &provisional {
        *claims_per_id.entry(id.clone()).or_default() += 1;
    }
    provisional
        .into_iter()
        .filter(|(_, id, _, _)| claims_per_id.get(id) == Some(&1))
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FreeTextWorkPrompt {
    pub text: String,
}

/// A proven revision of free text that one agent projection already
/// materialized as an id-backed queue/backlog item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaterializedFreeTextRevision {
    pub id: String,
    pub text: String,
}

/// Result of reconciling one raced materialization projection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaterializedFreeTextReconciliation {
    pub queue_entries: Vec<crate::document_queue::QueueEntry>,
    pub backlog_edits: Vec<MaterializedFreeTextRevision>,
}

/// Reconcile an operator revision that raced free-text materialization.
///
/// Identity here is the three-way projection provenance, never a text-prefix
/// guess:
///
/// 1. `baseline -> projected` removes a set of free-text source nodes and adds
///    one `do [#id]` node per source. The projected backlog text establishes a
///    unique bijection from each removed source node to its durable id.
/// 2. Removing those exact projected id nodes from `observed` must recover the
///    baseline queue shape, with only the proven source slots allowed to differ.
/// 3. Each differing source slot must still be actionable free text. Its text is
///    the authoritative revision of the same source identity, so the backlog id
///    is edited and the id-less replay row is removed.
///
/// Any extra row, missing id, ambiguous equal-text source, or change outside a
/// source slot makes the proof fail closed. Consequently retries are idempotent:
/// after one reconciliation the projected ids remain but the source replay rows
/// do not, so step 2 can no longer match.
pub fn reconcile_materialized_free_text_projection(
    baseline: &[crate::document_queue::QueueEntry],
    projected: &[crate::document_queue::QueueEntry],
    observed: &[crate::document_queue::QueueEntry],
    projected_backlog_text_by_id: &HashMap<String, String>,
) -> Option<MaterializedFreeTextReconciliation> {
    use crate::document_queue::QueueEntry;

    let mut baseline_id_counts = HashMap::<String, usize>::new();
    for id in baseline
        .iter()
        .filter_map(crate::queue_projection::queue_entry_do_id)
    {
        *baseline_id_counts.entry(id).or_default() += 1;
    }

    let mut projected_seen = HashMap::<String, usize>::new();
    let mut projected_ids = Vec::<String>::new();
    for id in projected
        .iter()
        .filter_map(crate::queue_projection::queue_entry_do_id)
    {
        let seen = projected_seen.entry(id.clone()).or_default();
        *seen += 1;
        if *seen > baseline_id_counts.get(&id).copied().unwrap_or_default() {
            projected_ids.push(id);
        }
    }
    if projected_ids.is_empty() {
        return None;
    }
    let projected_id_set = projected_ids.iter().cloned().collect::<HashSet<_>>();
    if projected_id_set.len() != projected_ids.len()
        || projected_id_set
            .iter()
            .any(|id| baseline_id_counts.contains_key(id))
    {
        return None;
    }

    // Establish the materialization receipt. Exact text is used only to bind
    // the pre-projection source node to the id minted from that same text; it is
    // never used to decide whether the later operator revision is "similar".
    let mut source_by_id = HashMap::<String, usize>::new();
    let mut claimed_sources = HashSet::<usize>::new();
    for id in &projected_ids {
        let backlog_text = projected_backlog_text_by_id.get(id)?;
        let candidates = baseline
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                let QueueEntry::Prompt(prompt) = entry else {
                    return None;
                };
                (!claimed_sources.contains(&index)
                    && free_text_prompt_is_backlog_task(&prompt.text)
                    && admitted_prompt_text(prompt) == normalize_admitted_free_text(backlog_text))
                .then_some(index)
            })
            .collect::<Vec<_>>();
        let [source_index] = candidates.as_slice() else {
            return None;
        };
        claimed_sources.insert(*source_index);
        source_by_id.insert(id.clone(), *source_index);
    }

    let baseline_without_sources = baseline
        .iter()
        .enumerate()
        .filter(|(index, _)| !claimed_sources.contains(index))
        .map(|(_, entry)| entry.clone())
        .collect::<Vec<_>>();
    let projected_without_materialized_ids = projected
        .iter()
        .filter(|entry| {
            crate::queue_projection::queue_entry_do_id(entry)
                .is_none_or(|id| !projected_id_set.contains(&id))
        })
        .cloned()
        .collect::<Vec<_>>();
    if projected_without_materialized_ids != baseline_without_sources {
        return None;
    }

    let mut remaining_projected_ids =
        projected_ids
            .iter()
            .fold(HashMap::<String, usize>::new(), |mut counts, id| {
                *counts.entry(id.clone()).or_default() += 1;
                counts
            });
    let mut observed_without_ids = Vec::<(usize, &QueueEntry)>::new();
    for (index, entry) in observed.iter().enumerate() {
        let remove_projected_id = crate::queue_projection::queue_entry_do_id(entry)
            .and_then(|id| remaining_projected_ids.get_mut(&id))
            .is_some_and(|remaining| {
                if *remaining == 0 {
                    false
                } else {
                    *remaining -= 1;
                    true
                }
            });
        if !remove_projected_id {
            observed_without_ids.push((index, entry));
        }
    }
    if remaining_projected_ids
        .values()
        .any(|remaining| *remaining != 0)
        || observed_without_ids.len() != baseline.len()
    {
        return None;
    }

    let id_by_source = source_by_id
        .into_iter()
        .map(|(id, source)| (source, id))
        .collect::<HashMap<_, _>>();
    let mut replay_rows = HashSet::<usize>::new();
    let mut backlog_edits = Vec::with_capacity(id_by_source.len());
    for (source_index, baseline_entry) in baseline.iter().enumerate() {
        let (observed_index, observed_entry) = observed_without_ids[source_index];
        let Some(id) = id_by_source.get(&source_index) else {
            if observed_entry != baseline_entry {
                return None;
            }
            continue;
        };
        let QueueEntry::Prompt(prompt) = observed_entry else {
            return None;
        };
        if !free_text_prompt_is_backlog_task(&prompt.text) {
            return None;
        }
        replay_rows.insert(observed_index);
        backlog_edits.push(MaterializedFreeTextRevision {
            id: id.clone(),
            text: admitted_prompt_text(prompt),
        });
    }
    backlog_edits.sort_by(|left, right| left.id.cmp(&right.id));

    let queue_entries = observed
        .iter()
        .enumerate()
        .filter(|(index, _)| !replay_rows.contains(index))
        .map(|(_, entry)| entry.clone())
        .collect();
    Some(MaterializedFreeTextReconciliation {
        queue_entries,
        backlog_edits,
    })
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ActionableFreeTextPrompts {
    pub prompts: Vec<FreeTextWorkPrompt>,
}

impl ActionableFreeTextPrompts {
    pub fn has_work(&self) -> bool {
        !self.prompts.is_empty()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FreeTextAdmissionExecution {
    Goal,
    Queue,
}

impl FreeTextAdmissionExecution {
    pub fn label(self) -> &'static str {
        match self {
            Self::Goal => "goal",
            Self::Queue => "queue",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FreeTextAdmission {
    pub content: String,
    pub queued_ids: Vec<String>,
    pub admitted_count: usize,
    pub execution_label: &'static str,
}

/// Exact lineage receipt of one promoted free-text queue head
/// (`#freetextqueue`): admission minted backlog `id` from `source_text`.
/// `entry_index` is the authored tree slot that becomes `do [#id]`; both
/// top-level and nested rows are replaced in place. Claims follow this receipt
/// to the `do [#id]` head; no text-similarity guess is involved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FreeTextPromotion {
    /// The queue line's prompt text as it stood before promotion.
    pub source_text: String,
    /// The lowercase backlog id minted (or matched) for it.
    pub id: String,
    /// Exact entry slot in the parsed queue supplied to admission.
    pub entry_index: usize,
    /// Older adjacent mirror row retired when this is a continued draft.
    pub superseded_entry_index: Option<usize>,
}

#[derive(Debug, Clone, Copy)]
pub struct FreeTextAdmissionTarget<'a> {
    pub document_id: &'a str,
    pub queue_id: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedFreeTextAdmission {
    pub content: String,
    pub unique_ids: Vec<String>,
    pub admitted_count: usize,
    pub warnings: Vec<String>,
    /// Queue heads promoted into backlog ids by this admission.
    pub promotions: Vec<FreeTextPromotion>,
    queue_id: String,
    queue_entries: Vec<crate::document_queue::QueueEntry>,
    queue_start_required: bool,
}

impl PreparedFreeTextAdmission {
    pub fn finish(self, execution: FreeTextAdmissionExecution) -> Result<FreeTextAdmission> {
        let components = agent_doc_element::element::parse(&self.content)?;
        let queue = crate::queue_set::component_for_id(&self.content, &components, &self.queue_id)?
            .context("free-text admission: selected queue component missing")?
            .clone();
        let mut queue_entries = self.queue_entries;
        let queued_ids = match execution {
            FreeTextAdmissionExecution::Goal => {
                // Queue mode replaces promoted rows in place. Goal removes
                // those exact rows and inserts `/goal` instead.
                drop_promoted_free_text(&mut queue_entries, &self.promotions);
                let command = goal_command_for_ids(&self.unique_ids);
                if !goal_command_already_queued(&queue_entries, &self.unique_ids) {
                    queue_entries.insert(
                        0,
                        crate::document_queue::QueueEntry::Prompt(
                            crate::document_queue::QueuePrompt {
                                note: None,
                                text: command,
                                multiline: false,
                                indent: 0,
                                ordered_marker: None,
                            },
                        ),
                    );
                    if self.queue_start_required {
                        queue_entries
                            .insert(0, crate::document_queue::QueueEntry::StartFence(None));
                    }
                }
                Vec::new()
            }
            FreeTextAdmissionExecution::Queue => {
                // Snapshot before the in-place `do [#id]` exists, or the new
                // id is omitted from `queued_ids` (`#qrepeatid`).
                let before_ids: HashSet<String> = queue_entries
                    .iter()
                    .filter_map(crate::queue_projection::queue_entry_do_id)
                    .collect();
                replace_promoted_free_text_in_place(&mut queue_entries, &self.promotions);
                retire_superseded_promotion_rows(&mut queue_entries, &self.promotions);
                let synced = crate::document_queue::sync_backlog_into_queue(
                    &queue_entries,
                    &self.unique_ids,
                    crate::document_queue::BacklogQueueSyncMode::Prepend,
                )
                .unwrap_or_else(|| queue_entries.clone());
                queue_entries = synced;
                if self.queue_start_required
                    && !matches!(
                        queue_entries.first(),
                        Some(crate::document_queue::QueueEntry::StartFence(_))
                    )
                {
                    queue_entries.insert(0, crate::document_queue::QueueEntry::StartFence(None));
                }
                queue_entries
                    .iter()
                    .filter_map(crate::queue_projection::queue_entry_do_id)
                    .filter(|id| !before_ids.contains(id))
                    .collect()
            }
        };

        let new_queue_body = crate::document_queue::render(&queue_entries);
        let mut content = queue.replace_content(&self.content, &new_queue_body);
        if execution == FreeTextAdmissionExecution::Queue {
            content = ensure_queue_priority_attr_for_queue(&content, &self.queue_id)?;
        }
        Ok(FreeTextAdmission {
            content,
            queued_ids,
            admitted_count: self.admitted_count,
            execution_label: execution.label(),
        })
    }
}

pub fn collect_actionable_free_text_prompts(
    exchange_prompt: Option<&str>,
    entries: &[crate::document_queue::QueueEntry],
    queue_scope: &FreeTextAdmissionScope,
) -> ActionableFreeTextPrompts {
    let mut prompts = Vec::new();
    if let Some(exchange_prompt) = exchange_prompt
        && free_text_prompt_is_backlog_task(exchange_prompt)
        && !exchange_prompt_echoes_authored_reply_tree(exchange_prompt, entries)
    {
        prompts.push(FreeTextWorkPrompt {
            text: normalize_admitted_free_text(exchange_prompt),
        });
    }
    for (index, entry) in entries.iter().enumerate() {
        if let crate::document_queue::QueueEntry::Prompt(prompt) = entry
            && queue_scope.allows_prompt(&prompt.text)
            && !entry_must_keep_authored_text(entries, index)
        {
            prompts.push(FreeTextWorkPrompt {
                text: admitted_prompt_text(prompt),
            });
        }
    }
    let mut seen = std::collections::HashSet::new();
    prompts.retain(|prompt| {
        let key = crate::queue_response::normalize_for_answer_match(&prompt.text);
        !key.is_empty() && seen.insert(key)
    });
    ActionableFreeTextPrompts { prompts }
}

/// `#replyasbacklog`: the exchange prompt repeats an operator reply or its
/// question in the queue. Admitting it would file separate work beside the
/// authored tree.
fn exchange_prompt_echoes_authored_reply_tree(
    exchange_prompt: &str,
    entries: &[crate::document_queue::QueueEntry],
) -> bool {
    let authored_key = |text: &str| {
        crate::queue_response::normalize_for_answer_match(
            &agent_doc_element_queue::strip_generated_queue_prompt_id_annotation(text),
        )
    };
    let key = authored_key(&normalize_admitted_free_text(exchange_prompt));
    !key.is_empty()
        && entries.iter().enumerate().any(|(index, entry)| {
            matches!(entry, crate::document_queue::QueueEntry::Prompt(prompt)
                if authored_key(&admitted_prompt_text(prompt)) == key)
                && entry_must_keep_authored_text(entries, index)
        })
}

pub fn prepare_free_text_admission(
    content: &str,
    entries: &[crate::document_queue::QueueEntry],
    exchange_prompt: Option<&str>,
    queue_scope: &FreeTextAdmissionScope,
    queue_start_required: bool,
    document_id: &str,
) -> Result<Option<PreparedFreeTextAdmission>> {
    let queue_id = first_queue_id(content)?;
    prepare_free_text_admission_for_queue_with_reserved(
        content,
        entries,
        exchange_prompt,
        queue_scope,
        queue_start_required,
        FreeTextAdmissionTarget {
            document_id,
            queue_id: &queue_id,
        },
        &HashSet::new(),
    )
}

fn first_queue_id(content: &str) -> Result<String> {
    let components = agent_doc_element::element::parse(content)?;
    crate::queue_set::QueueSet::parse(content, &components)
        .map_err(anyhow::Error::new)?
        .blocks()
        .first()
        .map(|block| block.id.clone())
        .context("free-text admission: queue component missing")
}

/// Prepare free-text admission for one identified queue while reserving
/// identities held outside the document bytes.
pub fn prepare_free_text_admission_for_queue_with_reserved(
    content: &str,
    entries: &[crate::document_queue::QueueEntry],
    exchange_prompt: Option<&str>,
    queue_scope: &FreeTextAdmissionScope,
    queue_start_required: bool,
    target: FreeTextAdmissionTarget<'_>,
    externally_reserved: &HashSet<String>,
) -> Result<Option<PreparedFreeTextAdmission>> {
    prepare_free_text_admission_for_queue(
        content,
        entries,
        exchange_prompt,
        queue_scope,
        queue_start_required,
        target,
        externally_reserved,
    )
}

/// Prepare free-text admission while reserving identities held outside the
/// document bytes, such as a configured external `agent:done` archive.
pub fn prepare_free_text_admission_with_reserved(
    content: &str,
    entries: &[crate::document_queue::QueueEntry],
    exchange_prompt: Option<&str>,
    queue_scope: &FreeTextAdmissionScope,
    queue_start_required: bool,
    document_id: &str,
    externally_reserved: &HashSet<String>,
) -> Result<Option<PreparedFreeTextAdmission>> {
    let queue_id = first_queue_id(content)?;
    prepare_free_text_admission_for_queue(
        content,
        entries,
        exchange_prompt,
        queue_scope,
        queue_start_required,
        FreeTextAdmissionTarget {
            document_id,
            queue_id: &queue_id,
        },
        externally_reserved,
    )
}

fn prepare_free_text_admission_for_queue(
    content: &str,
    entries: &[crate::document_queue::QueueEntry],
    exchange_prompt: Option<&str>,
    queue_scope: &FreeTextAdmissionScope,
    queue_start_required: bool,
    target: FreeTextAdmissionTarget<'_>,
    externally_reserved: &HashSet<String>,
) -> Result<Option<PreparedFreeTextAdmission>> {
    let prompts = collect_actionable_free_text_prompts(exchange_prompt, entries, queue_scope);
    if !prompts.has_work() {
        return Ok(None);
    }

    let mut current = if agent_doc_element::element::parse(content)?
        .iter()
        .any(|c| c.name == "backlog")
    {
        content.to_string()
    } else {
        append_empty_agent_component(content, "backlog")
    };
    let mut components = agent_doc_element::element::parse(&current)?;
    let backlog = components
        .iter()
        .find(|c| c.name == "backlog")
        .context("free-text admission: backlog component missing after ensure")?
        .clone();
    let original_backlog_body = backlog.content(&current).to_string();
    let mut backlog_body = original_backlog_body.clone();
    let (_, existing_items, _) = agent_doc_element_backlog::backlog::parse_items(&backlog_body);
    let actionable_keys = prompts
        .prompts
        .iter()
        .map(|prompt| {
            crate::queue_response::normalize_for_answer_match(&normalize_admitted_free_text(
                &prompt.text,
            ))
        })
        .collect::<HashSet<_>>();
    let extension_claims =
        adjacent_snapshot_extension_claims(entries, &existing_items, &actionable_keys);
    if !extension_claims.is_empty() {
        let edits = extension_claims
            .iter()
            .map(|(_, id, text, _)| (id.clone(), text.clone()))
            .collect::<Vec<_>>();
        backlog_body = agent_doc_element_backlog::backlog::op_edit_many(&backlog_body, &edits)
            .context("free-text admission: update continued queue draft in backlog")?;
    }
    let mut id_by_text = HashMap::new();
    for item in existing_items {
        if item.state != agent_doc_element_backlog::backlog::PendingState::Done {
            let key = crate::queue_response::normalize_for_answer_match(&item.text);
            if !key.is_empty() {
                id_by_text.entry(key).or_insert(item.id);
            }
        }
    }
    let superseded_by_key = extension_claims
        .iter()
        .map(|(key, _, _, entry_index)| (key.clone(), *entry_index))
        .collect::<HashMap<_, _>>();
    for (key, id, _, _) in extension_claims {
        id_by_text.insert(key, id);
    }

    let mut prompt_keys = Vec::new();
    let mut texts_to_add = Vec::new();
    for prompt in &prompts.prompts {
        let key = crate::queue_response::normalize_for_answer_match(&prompt.text);
        if !id_by_text.contains_key(&key) {
            texts_to_add.push(prompt.text.clone());
        }
        prompt_keys.push(key);
    }
    let mut warnings = Vec::new();
    if !texts_to_add.is_empty() {
        let mut reserved =
            agent_doc_element_backlog::backlog::document_reserved_identity_ids(&current);
        reserved.extend(externally_reserved.iter().cloned());
        let outcome = agent_doc_element_backlog::backlog::op_prepend_many_with_outcomes_reserved(
            &backlog_body,
            &texts_to_add,
            target.document_id,
            false,
            &reserved,
        )?;
        for item_outcome in outcome.outcomes {
            let key = crate::queue_response::normalize_for_answer_match(&item_outcome.text);
            id_by_text.insert(key, item_outcome.id.clone());
        }
        for failure in outcome.failures {
            warnings.push(format!(
                "skipped free-text queue item {:?}: {}",
                failure.text, failure.error
            ));
        }
        backlog_body = outcome.body;
    }
    if backlog_body != original_backlog_body {
        current = backlog.replace_content(&current, &backlog_body);
    }

    let mut unique_ids = Vec::new();
    let mut seen_ids = HashSet::new();
    for key in &prompt_keys {
        let Some(id) = id_by_text.get(key) else {
            continue;
        };
        let normalized = id.trim().to_ascii_lowercase();
        if !normalized.is_empty() && seen_ids.insert(normalized.clone()) {
            unique_ids.push(normalized);
        }
    }
    if unique_ids.is_empty() {
        return Ok(None);
    }

    components = agent_doc_element::element::parse(&current)?;
    components
        .iter()
        .find(|c| c.name == "queue")
        .context("free-text admission: queue component missing")?;
    let admitted_keys = prompt_keys
        .iter()
        .filter(|key| id_by_text.contains_key(*key))
        .cloned()
        .collect::<HashSet<_>>();
    let mut promotions = Vec::new();
    let queue_entries = entries
        .iter()
        .enumerate()
        .map(|entry| {
            let (entry_index, entry) = entry;
            let crate::document_queue::QueueEntry::Prompt(prompt) = entry else {
                return entry.clone();
            };
            let key = crate::queue_response::normalize_for_answer_match(
                &normalize_admitted_free_text(&prompt.text),
            );
            if key.is_empty() || !admitted_keys.contains(&key) {
                return entry.clone();
            }
            // `#replyasbacklog`: authored question/reply rows keep their words
            // even when the same text was admitted from another slot.
            if entry_must_keep_authored_text(entries, entry_index) {
                return entry.clone();
            }
            let nested = prompt.indent > 0;
            let in_scope = queue_scope.allows_prompt(&prompt.text);
            // A top-level row outside this pass stays authored text. A nested
            // leaf is the tree slot the id replaces, including when only the
            // exchange prompt was in scope (`#queuenest`, `#freetextqueue`).
            if !in_scope && !nested {
                return entry.clone();
            }
            let Some(id) = id_by_text.get(&key) else {
                return entry.clone();
            };
            let id = id.trim().to_ascii_lowercase();
            if id.is_empty() {
                return entry.clone();
            }
            promotions.push(FreeTextPromotion {
                source_text: prompt.text.clone(),
                id: id.clone(),
                entry_index,
                superseded_entry_index: superseded_by_key.get(&key).copied(),
            });
            entry.clone()
        })
        .collect();

    Ok(Some(PreparedFreeTextAdmission {
        content: current,
        unique_ids,
        admitted_count: admitted_keys.len(),
        warnings,
        promotions,
        queue_id: target.queue_id.to_string(),
        queue_entries,
        queue_start_required,
    }))
}

pub fn append_empty_agent_component(content: &str, name: &str) -> String {
    let mut out = content.trim_end_matches('\n').to_string();
    if !out.is_empty() {
        out.push_str("\n\n");
    }
    out.push_str("<!-- agent:");
    out.push_str(name);
    out.push_str(" -->\n<!-- /agent:");
    out.push_str(name);
    out.push_str(" -->\n");
    out
}

/// Replace each promoted free-text row with `do [#id]` at the exact same tree
/// slot.
///
/// The backlog mirror then sees the id and does not prepend a second row
/// (`#queuenest`, `#freetextqueue`, `#queue-tree-structure-invariant`).
fn replace_promoted_free_text_in_place(
    entries: &mut [crate::document_queue::QueueEntry],
    promotions: &[FreeTextPromotion],
) {
    for promotion in promotions {
        let matches_source = matches!(
            entries.get(promotion.entry_index),
            Some(crate::document_queue::QueueEntry::Prompt(prompt))
                if prompt.text == promotion.source_text
        );
        if matches_source {
            crate::document_queue::replace_prompt_text_in_place(
                entries,
                promotion.entry_index,
                format!("do [#{}]", promotion.id),
                false,
            );
        }
    }
}

/// A continued-draft promotion supersedes its adjacent, older mirror row. The
/// authored continued row remains the survivor; retiring the redundant mirror
/// must never be implemented by moving the survivor into the mirror's slot.
fn retire_superseded_promotion_rows(
    entries: &mut Vec<crate::document_queue::QueueEntry>,
    promotions: &[FreeTextPromotion],
) {
    let promoted_indices = promotions
        .iter()
        .map(|promotion| promotion.entry_index)
        .collect::<HashSet<_>>();
    let superseded_indices = promotions
        .iter()
        .filter_map(|promotion| promotion.superseded_entry_index)
        .filter(|entry_index| !promoted_indices.contains(entry_index))
        .collect::<HashSet<_>>();
    let mut index = 0;
    entries.retain(|_| {
        let keep = !superseded_indices.contains(&index);
        index += 1;
        keep
    });
}

/// Goal execution removes the exact promoted rows instead of leaving them
/// beside `/goal`.
fn drop_promoted_free_text(
    entries: &mut Vec<crate::document_queue::QueueEntry>,
    promotions: &[FreeTextPromotion],
) {
    let drop_indices = promotions
        .iter()
        .map(|promotion| promotion.entry_index)
        .collect::<HashSet<_>>();
    let mut index = 0;
    entries.retain(|_| {
        let keep = !drop_indices.contains(&index);
        index += 1;
        keep
    });
}

pub fn queue_entry_is_admitted_free_text(
    entry: &crate::document_queue::QueueEntry,
    queue_scope: &FreeTextAdmissionScope,
) -> bool {
    matches!(
        entry,
        crate::document_queue::QueueEntry::Prompt(prompt) if queue_scope.allows_prompt(&prompt.text)
    )
}

pub fn ensure_queue_priority_attr(content: &str) -> Result<String> {
    let queue_id = first_queue_id(content)?;
    ensure_queue_priority_attr_for_queue(content, &queue_id)
}

pub fn ensure_queue_priority_attr_for_queue(content: &str, queue_id: &str) -> Result<String> {
    let components = agent_doc_element::element::parse(content)?;
    let Some(queue) = crate::queue_set::component_for_id(content, &components, queue_id)? else {
        return Ok(content.to_string());
    };
    if queue.attrs.contains_key("priority") {
        return Ok(content.to_string());
    }
    let raw_tag = &content[queue.open_start..queue.open_end];
    let Some(close_idx) = raw_tag.rfind("-->") else {
        return Ok(content.to_string());
    };
    let (head, tail) = raw_tag.split_at(close_idx);
    let mut new_tag = head.trim_end().to_string();
    new_tag.push_str(" priority ");
    new_tag.push_str(tail);

    let mut rebuilt = String::with_capacity(content.len() + " priority".len());
    rebuilt.push_str(&content[..queue.open_start]);
    rebuilt.push_str(&new_tag);
    rebuilt.push_str(&content[queue.open_end..]);
    Ok(rebuilt)
}

pub fn goal_command_for_ids(ids: &[String]) -> String {
    let refs = ids
        .iter()
        .map(|id| format!("#{id}"))
        .collect::<Vec<_>>()
        .join(", ");
    format!("/goal Implement backlog item(s): {refs}")
}

pub fn goal_command_already_queued(
    entries: &[crate::document_queue::QueueEntry],
    ids: &[String],
) -> bool {
    entries.iter().any(|entry| {
        let crate::document_queue::QueueEntry::Prompt(prompt) = entry else {
            return false;
        };
        let text = prompt.text.trim();
        text.starts_with("/goal")
            && ids
                .iter()
                .all(|id| text.contains(&format!("#{id}")) || text.contains(&format!("[#{id}]")))
    })
}

/// Whether the document currently declares an active queue for free-text
/// admission purposes.
pub fn queue_currently_active_for_free_text_admission(
    content: &str,
    queue_attrs: &HashMap<String, String>,
) -> bool {
    let (fm, _) = agent_doc_frontmatter::frontmatter::parse(content).unwrap_or_default();
    let frontmatter_active = match fm
        .queue
        .as_deref()
        .and_then(agent_doc_frontmatter::frontmatter::QueueControl::parse)
    {
        Some(agent_doc_frontmatter::frontmatter::QueueControl::Start) => true,
        Some(agent_doc_frontmatter::frontmatter::QueueControl::Pause) => false,
        None => fm.queue_active.unwrap_or(false),
    };
    let marker_active = crate::document_queue::has_auto_attr(queue_attrs)
        || matches!(
            crate::document_queue::marker_control(queue_attrs),
            Some(agent_doc_frontmatter::frontmatter::QueueControl::Start)
        );
    frontmatter_active || marker_active
}

/// Compute which queue-origin free-text prompts may be admitted.
///
/// Inactive queues admit all actionable queue-origin free text. Active queues
/// only admit newly-added actionable free text compared to the caller-provided
/// snapshot content, so existing active queue prompts are not repeatedly
/// converted into backlog work.
pub fn queue_free_text_admission_scope(
    content: &str,
    queue_attrs: &HashMap<String, String>,
    entries: &[crate::document_queue::QueueEntry],
    snapshot_content: Option<&str>,
) -> FreeTextAdmissionScope {
    if !queue_currently_active_for_free_text_admission(content, queue_attrs) {
        return FreeTextAdmissionScope::All;
    }

    let Some(snapshot_content) = snapshot_content else {
        return FreeTextAdmissionScope::None;
    };
    let snapshot_keys = snapshot_queue_free_text_prompt_keys(snapshot_content);
    let mut new_keys = HashSet::new();
    for (index, entry) in entries.iter().enumerate() {
        let crate::document_queue::QueueEntry::Prompt(prompt) = entry else {
            continue;
        };
        if !free_text_prompt_is_backlog_task(&prompt.text)
            || entry_must_keep_authored_text(entries, index)
        {
            continue;
        }
        let key = crate::queue_response::normalize_for_answer_match(&normalize_admitted_free_text(
            &prompt.text,
        ));
        if !key.is_empty() && !snapshot_keys.contains(&key) {
            new_keys.insert(key);
        }
    }
    if new_keys.is_empty() {
        FreeTextAdmissionScope::None
    } else {
        FreeTextAdmissionScope::NormalizedKeys(new_keys)
    }
}

/// Return normalized keys for actionable queue free-text prompts in a snapshot.
pub fn snapshot_queue_free_text_prompt_keys(content: &str) -> HashSet<String> {
    let mut keys = HashSet::new();
    let Ok(components) = agent_doc_element::element::parse(content) else {
        return keys;
    };
    let Some(queue) = components
        .iter()
        .find(|component| component.name == "queue")
    else {
        return keys;
    };
    let body = &content[queue.open_end..queue.close_start];
    let Ok(entries) = crate::document_queue::parse(body) else {
        return keys;
    };
    for entry in entries {
        let crate::document_queue::QueueEntry::Prompt(prompt) = entry else {
            continue;
        };
        if free_text_prompt_is_backlog_task(&prompt.text) {
            let key = crate::queue_response::normalize_for_answer_match(
                &normalize_admitted_free_text(&prompt.text),
            );
            if !key.is_empty() {
                keys.insert(key);
            }
        }
    }
    keys
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admitted_text_drops_queue_projection_and_keeps_subprompt_rows() {
        let claimed = crate::document_queue::QueuePrompt::new(
            "☑️ [#subagent:jbsingleplugin#1] Have we moved to a single JB plugin?",
        );
        assert_eq!(
            admitted_prompt_text(&claimed),
            "Have we moved to a single JB plugin?"
        );
        let pinned = crate::document_queue::QueuePrompt::new("📌 🚧 Pinned work");
        assert_eq!(admitted_prompt_text(&pinned), "📌 Pinned work");
        let nested = crate::document_queue::QueuePrompt::new(
            "🚧 [#subagent:pmsync#1] Sync PR state\n  wrapped parent\n  - 🟡 [#subagent:pmsync#1] first child\n  - second child",
        );
        assert_eq!(
            admitted_prompt_text(&nested),
            "Sync PR state wrapped parent\n  - first child\n  - second child"
        );
    }

    #[test]
    fn free_text_prompt_is_backlog_task_rejects_commands_and_directives() {
        assert!(free_text_prompt_is_backlog_task("Implement checkout setup"));
        assert!(free_text_prompt_is_backlog_task(
            "❯ Implement checkout setup"
        ));
        assert!(!free_text_prompt_is_backlog_task(""));
        assert!(!free_text_prompt_is_backlog_task("/clear"));
        assert!(!free_text_prompt_is_backlog_task("#setup"));
        assert!(!free_text_prompt_is_backlog_task("do [#setup]"));
        assert!(free_text_prompt_is_backlog_task(
            "Is this tree still blocked? If not, update the head run item."
        ));
        assert!(!free_text_prompt_is_backlog_task(
            "The duplicate happened again as I was typing. Should we diff line by line? Do we still have race conditions?\n#spec-test-build-install-commit-push"
        ));
    }

    #[test]
    fn active_scope_only_allows_new_snapshot_prompts() {
        let content = concat!(
            "---\n",
            "queue_active: true\n",
            "---\n\n",
            "<!-- agent:queue -->\n",
            "- Implement existing work\n",
            "- Implement new work\n",
            "<!-- /agent:queue -->\n",
        );
        let snapshot = content.replace("- Implement new work\n", "");
        let queue_attrs = HashMap::new();
        let body = content
            .split("<!-- agent:queue -->")
            .nth(1)
            .unwrap()
            .split("<!-- /agent:queue -->")
            .next()
            .unwrap();
        let entries = crate::document_queue::parse(body).unwrap();
        let scope =
            queue_free_text_admission_scope(content, &queue_attrs, &entries, Some(&snapshot));

        assert!(!scope.allows_prompt("Implement existing work"));
        assert!(scope.allows_prompt("Implement new work"));
    }

    #[test]
    fn collect_actionable_free_text_prompts_dedupes_exchange_and_queue_prompts() {
        let entries = vec![crate::document_queue::QueueEntry::Prompt(
            crate::document_queue::QueuePrompt {
                note: None,
                text: "❯ Implement checkout setup".to_string(),
                multiline: false,
                indent: 0,
                ordered_marker: None,
            },
        )];

        let prompts = collect_actionable_free_text_prompts(
            Some("Implement checkout setup"),
            &entries,
            &FreeTextAdmissionScope::All,
        );

        assert_eq!(
            prompts,
            ActionableFreeTextPrompts {
                prompts: vec![FreeTextWorkPrompt {
                    text: "Implement checkout setup".to_string()
                }]
            }
        );
        assert!(prompts.has_work());
    }

    #[test]
    fn materialized_projection_identity_is_idempotent_for_both_crdt_orders() {
        let old = "Re: Cross-platform mise bootstrap: Can this be run remotely via uvx?";
        let revised = concat!(
            "Re: Cross-platform mise bootstrap: Can this be run remotely via uvx...",
            "cross platform?",
        );
        let baseline =
            crate::document_queue::parse(&format!("- {old}\n- do [#neighbor]\n")).unwrap();
        let projected =
            crate::document_queue::parse("- do [#crossplatformmise]\n- do [#neighbor]\n").unwrap();
        let backlog = HashMap::from([("crossplatformmise".to_string(), old.to_string())]);

        for observed_body in [
            format!("- do [#crossplatformmise]\n- {revised}\n- do [#neighbor]\n"),
            format!("- {revised}\n- do [#crossplatformmise]\n- do [#neighbor]\n"),
        ] {
            let observed = crate::document_queue::parse(&observed_body).unwrap();
            let reconciled = reconcile_materialized_free_text_projection(
                &baseline, &projected, &observed, &backlog,
            )
            .expect("projection order must not change source identity");
            assert_eq!(reconciled.backlog_edits.len(), 1);
            assert_eq!(reconciled.backlog_edits[0].id, "crossplatformmise");
            assert_eq!(reconciled.backlog_edits[0].text, revised);
            assert_eq!(
                crate::document_queue::render(&reconciled.queue_entries),
                "- ### do [#crossplatformmise]\n- ### do [#neighbor]\n"
            );
            assert!(
                reconcile_materialized_free_text_projection(
                    &baseline,
                    &projected,
                    &reconciled.queue_entries,
                    &backlog,
                )
                .is_none(),
                "the projection join must be idempotent"
            );
        }
    }

    #[test]
    fn materialized_projection_identity_fails_closed_on_extra_authored_work() {
        let old = "Can this be run remotely via uvx?";
        let baseline = crate::document_queue::parse(&format!("- {old}\n")).unwrap();
        let projected = crate::document_queue::parse("- do [#crossplatformmise]\n").unwrap();
        let observed = crate::document_queue::parse(concat!(
            "- do [#crossplatformmise]\n",
            "- Can this be run remotely via uvx on every platform?\n",
            "- Publish an independent portability report.\n",
        ))
        .unwrap();
        let backlog = HashMap::from([("crossplatformmise".to_string(), old.to_string())]);

        assert!(
            reconcile_materialized_free_text_projection(
                &baseline, &projected, &observed, &backlog,
            )
            .is_none(),
            "cardinality growth is independent authoring, never a revision proof"
        );
    }

    #[test]
    fn materialized_projection_identity_fails_closed_on_ambiguous_equal_text_sources() {
        let old = "Can this be run remotely via uvx?";
        let baseline = crate::document_queue::parse(&format!("- {old}\n- {old}\n")).unwrap();
        let projected =
            crate::document_queue::parse(&format!("- do [#crossplatformmise]\n- {old}\n")).unwrap();
        let observed = crate::document_queue::parse(concat!(
            "- do [#crossplatformmise]\n",
            "- Can this be run remotely via uvx on every platform?\n",
            "- Can this be run remotely via uvx?\n",
        ))
        .unwrap();
        let backlog = HashMap::from([("crossplatformmise".to_string(), old.to_string())]);

        assert!(
            reconcile_materialized_free_text_projection(
                &baseline, &projected, &observed, &backlog,
            )
            .is_none(),
            "equal-text source nodes do not prove which source the id materialized"
        );
    }

    #[test]
    fn materialized_projection_identity_fails_closed_on_unrelated_same_shape_edit() {
        let old = "Can this be run remotely via uvx?";
        let baseline =
            crate::document_queue::parse(&format!("- {old}\n- do [#neighbor]\n")).unwrap();
        let projected =
            crate::document_queue::parse("- do [#crossplatformmise]\n- do [#neighbor]\n").unwrap();
        let observed = crate::document_queue::parse(concat!(
            "- do [#crossplatformmise]\n",
            "- Can this be run remotely via uvx on every platform?\n",
            "- do [#different-neighbor]\n",
        ))
        .unwrap();
        let backlog = HashMap::from([("crossplatformmise".to_string(), old.to_string())]);

        assert!(
            reconcile_materialized_free_text_projection(
                &baseline, &projected, &observed, &backlog,
            )
            .is_none(),
            "matching cardinality does not permit edits outside the proven source slot"
        );
    }

    #[test]
    fn ensure_queue_priority_attr_adds_priority_to_queue_opener() {
        let content = concat!(
            "<!-- agent:queue go -->\n",
            "- do [#work]\n",
            "<!-- /agent:queue -->\n",
        );

        let updated = ensure_queue_priority_attr(content).unwrap();

        assert!(updated.contains("<!-- agent:queue go priority -->"));
    }

    #[test]
    fn goal_command_matching_accepts_plain_and_bracketed_refs() {
        let ids = vec!["abc123".to_string(), "def456".to_string()];
        let command = goal_command_for_ids(&ids);
        let entries = vec![crate::document_queue::QueueEntry::Prompt(
            crate::document_queue::QueuePrompt {
                note: None,
                text: command,
                multiline: false,
                indent: 0,
                ordered_marker: None,
            },
        )];

        assert!(goal_command_already_queued(&entries, &ids));

        let bracketed = vec![crate::document_queue::QueueEntry::Prompt(
            crate::document_queue::QueuePrompt {
                note: None,
                text: "/goal Implement [#abc123] and [#def456]".to_string(),
                multiline: false,
                indent: 0,
                ordered_marker: None,
            },
        )];
        assert!(goal_command_already_queued(&bracketed, &ids));
    }

    fn queue_entries_from_content(content: &str) -> Vec<crate::document_queue::QueueEntry> {
        let components = agent_doc_element::element::parse(content).unwrap();
        let queue = components
            .iter()
            .find(|component| component.name == "queue")
            .unwrap();
        crate::document_queue::parse(queue.content(content)).unwrap()
    }

    fn queue_entries_for_id(
        content: &str,
        queue_id: &str,
    ) -> Vec<crate::document_queue::QueueEntry> {
        let components = agent_doc_element::element::parse(content).unwrap();
        let queue = crate::queue_set::component_for_id(content, &components, queue_id)
            .unwrap()
            .unwrap();
        crate::document_queue::parse(queue.content(content)).unwrap()
    }

    #[test]
    fn prepare_and_finish_queue_execution_adds_backlog_and_synced_queue() {
        let content = concat!(
            "<!-- agent:queue -->\n",
            "- Implement checkout setup\n",
            "<!-- /agent:queue -->\n",
        );
        let entries = queue_entries_from_content(content);

        let prepared = prepare_free_text_admission(
            content,
            &entries,
            None,
            &FreeTextAdmissionScope::All,
            true,
            "doc-id",
        )
        .unwrap()
        .unwrap();

        assert_eq!(prepared.admitted_count, 1);
        assert_eq!(prepared.unique_ids.len(), 1);
        assert!(prepared.content.contains("<!-- agent:backlog -->"));

        let id = prepared.unique_ids[0].clone();
        let admission = prepared.finish(FreeTextAdmissionExecution::Queue).unwrap();
        let queue_entries = queue_entries_from_content(&admission.content);

        assert_eq!(admission.execution_label, "queue");
        assert_eq!(admission.queued_ids, vec![id.clone()]);
        assert!(admission.content.contains("<!-- agent:queue priority -->"));
        assert!(matches!(
            queue_entries.first(),
            Some(crate::document_queue::QueueEntry::StartFence(None))
        ));
        assert!(queue_entries.iter().any(|entry| matches!(
            entry,
            crate::document_queue::QueueEntry::Prompt(prompt)
                if prompt.text == format!("do [#{id}]")
        )));
        assert!(!queue_entries.iter().any(|entry| matches!(
            entry,
            crate::document_queue::QueueEntry::Prompt(prompt)
                if prompt.text == "Implement checkout setup"
        )));
    }

    /// `#strucknotekeep`: free-text admission re-renders the whole queue
    /// body; a struck row beside the admitted text keeps its auto-struck note.
    #[test]
    fn admission_keeps_the_note_of_a_struck_sibling_row() {
        const STRUCK: &str = "- ### ~~do [#acked]~~ — auto-struck: acknowledged; backlog #acked stays open: PR 421 is unmerged\n";
        let content = format!(
            "<!-- agent:queue -->\n{STRUCK}- Implement checkout setup\n<!-- /agent:queue -->\n"
        );
        let entries = queue_entries_from_content(&content);
        let prepared = prepare_free_text_admission(
            &content,
            &entries,
            None,
            &FreeTextAdmissionScope::All,
            true,
            "doc-id",
        )
        .unwrap()
        .unwrap();
        assert_eq!(prepared.admitted_count, 1);
        let id = prepared.unique_ids[0].clone();
        let admission = prepared.finish(FreeTextAdmissionExecution::Queue).unwrap();
        assert!(
            admission.content.contains(STRUCK),
            "the struck row keeps its note:\n{}",
            admission.content
        );
        assert!(
            admission.content.contains(&format!("do [#{id}]")),
            "{}",
            admission.content
        );
    }

    #[test]
    fn top_level_promotion_replaces_the_authored_sibling_slot_in_place() {
        let content = concat!(
            "<!-- agent:queue -->\n",
            "- do [#before]\n",
            "- Implement checkout setup\n",
            "- do [#after]\n",
            "<!-- /agent:queue -->\n",
        );
        let entries = queue_entries_from_content(content);
        let before_shape = crate::document_queue::queue_tree_shape(&entries);

        let prepared = prepare_free_text_admission(
            content,
            &entries,
            None,
            &FreeTextAdmissionScope::All,
            false,
            "doc-id",
        )
        .unwrap()
        .unwrap();
        let id = prepared.unique_ids[0].clone();
        let admission = prepared.finish(FreeTextAdmissionExecution::Queue).unwrap();
        let queue_entries = queue_entries_from_content(&admission.content);

        assert_eq!(
            crate::document_queue::queue_tree_shape(&queue_entries),
            before_shape,
            "minting a backlog id must not alter parent/sibling placement"
        );
        assert_eq!(
            crate::document_queue::render(&queue_entries),
            format!("- ### do [#before]\n- ### do [#{id}]\n- ### do [#after]\n")
        );
    }

    #[test]
    fn ordered_nested_promotion_preserves_parent_and_exact_list_marker() {
        let content = concat!(
            "<!-- agent:queue -->\n",
            "- release train\n",
            "  1. do [#before]\n",
            "  2. Implement checkout setup\n",
            "  3. do [#after]\n",
            "- unrelated sibling\n",
            "<!-- /agent:queue -->\n",
        );
        let entries = queue_entries_from_content(content);
        let before_shape = crate::document_queue::queue_tree_shape(&entries);

        let prepared = prepare_free_text_admission(
            content,
            &entries,
            None,
            &FreeTextAdmissionScope::All,
            false,
            "doc-id",
        )
        .unwrap()
        .unwrap();
        let id = prepared.unique_ids[0].clone();
        let admission = prepared.finish(FreeTextAdmissionExecution::Queue).unwrap();
        let queue_entries = queue_entries_from_content(&admission.content);

        assert_eq!(
            crate::document_queue::queue_tree_shape(&queue_entries),
            before_shape
        );
        assert!(
            crate::document_queue::render(&queue_entries).contains(&format!("  2. do [#{id}]\n"))
        );
    }

    #[test]
    fn nested_prose_under_tracked_do_stays_with_the_existing_task() {
        let content = concat!(
            "<!-- agent:run subagents priority go -->\n",
            "- do [#push]\n",
            "  - Is this tree still blocked? If not, update the head run item.\n",
            "<!-- /agent:run -->\n",
        );
        let entries = queue_entries_from_content(content);
        assert!(
            prepare_free_text_admission(
                content,
                &entries,
                None,
                &FreeTextAdmissionScope::All,
                false,
                "doc-id",
            )
            .unwrap()
            .is_none()
        );
        let [head] = crate::document_queue::prompts(&entries).try_into().unwrap();
        assert!(head.text.starts_with("do [#push]\n"));
        assert!(head.text.contains("update the head run item."));
    }

    /// The same child typed again as the exchange prompt must not mint a second
    /// top-level row while the nested copy stays live. An active queue admits
    /// no queue-origin row (`FreeTextAdmissionScope::None`); the exchange text
    /// is the admission.
    #[test]
    fn exchange_prompt_matching_nested_free_text_replaces_that_row() {
        const CHILD: &str = "Is this tree still blocked? If not, update the head run item.";
        let content = concat!(
            "<!-- agent:run subagents priority go -->\n",
            "- Push tree\n",
            "  - Is this tree still blocked? If not, update the head run item.\n",
            "<!-- /agent:run -->\n",
        );
        let entries = queue_entries_from_content(content);
        let prepared = prepare_free_text_admission(
            content,
            &entries,
            Some(CHILD),
            &FreeTextAdmissionScope::None,
            false,
            "doc-id",
        )
        .unwrap()
        .expect("exchange prompt admits the nested child");
        let id = prepared.unique_ids[0].clone();
        let admission = prepared.finish(FreeTextAdmissionExecution::Queue).unwrap();
        let queue_entries = queue_entries_from_content(&admission.content);
        let rendered = crate::document_queue::render(&queue_entries);
        let heads = crate::document_queue::prompts(&queue_entries);

        assert_eq!(
            rendered.matches(&format!("do [#{id}]")).count(),
            1,
            "{rendered}"
        );
        assert!(!rendered.contains(CHILD), "{rendered}");
        assert_eq!(heads.len(), 1, "{heads:?}\n{rendered}");
        assert_eq!(heads[0].text, format!("do [#{id}]"));
        assert!(heads[0].is_nested());
    }

    /// GH #310: admission is addressed by the selected queue id. A blocked or
    /// empty first queue must not receive the later queue's promoted entries.
    #[test]
    fn admission_writes_back_to_the_selected_queue_only() {
        let content = concat!(
            "<!-- agent:queue id=first priority -->\n",
            "- ~~preserve prior result~~\n",
            "<!-- /agent:queue -->\n\n",
            "<!-- agent:queue id=selected -->\n",
            "- Implement checkout setup\n",
            "<!-- /agent:queue -->\n",
        );
        let entries = queue_entries_for_id(content, "selected");
        let first_before = queue_entries_for_id(content, "first");

        let prepared = prepare_free_text_admission_for_queue_with_reserved(
            content,
            &entries,
            None,
            &FreeTextAdmissionScope::All,
            false,
            FreeTextAdmissionTarget {
                document_id: "doc-id",
                queue_id: "selected",
            },
            &HashSet::new(),
        )
        .unwrap()
        .unwrap();
        let admitted_id = prepared.unique_ids[0].clone();
        let admission = prepared.finish(FreeTextAdmissionExecution::Queue).unwrap();

        assert_eq!(
            queue_entries_for_id(&admission.content, "first"),
            first_before
        );
        let selected = queue_entries_for_id(&admission.content, "selected");
        assert!(selected.iter().any(|entry| matches!(
            entry,
            crate::document_queue::QueueEntry::Prompt(prompt)
                if prompt.text == format!("do [#{admitted_id}]")
        )));
        assert!(!admission.content.contains("id=first priority priority"));
        assert!(
            admission
                .content
                .contains("agent:queue id=selected priority -->")
        );
    }

    #[test]
    fn admission_keeps_fenced_backlog_examples_literal() {
        let content = concat!(
            "<!-- agent:queue -->\n",
            "~~~prompt\n",
            "Run Agent Doc on tools.md duplicated my queue item:\n",
            "```\n",
            "- do - do [#crossplatformmise]\n",
            "```\n",
            "```\n",
            "- [ ] [#crossplatformmise-txpw] Re: Cross-platform mise bootstrap\n",
            "- [ ] [#crossplatformmise] Re: Cross-platform mise bootstrap\n",
            "```\n",
            "~~~\n",
            "<!-- /agent:queue -->\n",
        );
        let entries = queue_entries_from_content(content);

        let prepared = prepare_free_text_admission(
            content,
            &entries,
            None,
            &FreeTextAdmissionScope::All,
            false,
            "tools-doc",
        )
        .unwrap()
        .unwrap();
        let components = agent_doc_element::element::parse(&prepared.content).unwrap();
        let backlog = components
            .iter()
            .find(|component| component.name == "backlog")
            .unwrap();
        let (_, items, _) =
            agent_doc_element_backlog::backlog::parse_items(backlog.content(&prepared.content));

        assert_eq!(prepared.admitted_count, 1);
        assert_eq!(items.len(), 1, "fenced examples became backlog siblings");
        assert_eq!(items[0].id, prepared.unique_ids[0]);
        assert!(items[0].continuation.contains("[#crossplatformmise-txpw]"));

        let admission = prepared.finish(FreeTextAdmissionExecution::Queue).unwrap();
        let queue_entries = queue_entries_from_content(&admission.content);
        let queue_prompts = crate::document_queue::prompts(&queue_entries);
        assert_eq!(queue_prompts.len(), 1);
        assert_eq!(queue_prompts[0].text, format!("do [#{}]", items[0].id));
    }

    #[test]
    fn midline_existing_id_mention_is_coined_as_fresh_free_text_work() {
        let content = concat!(
            "<!-- agent:backlog priority queue -->\n",
            "- [ ] [#existing] Existing work\n",
            "<!-- /agent:backlog -->\n\n",
            "<!-- agent:queue priority go -->\n",
            "- verify [#existing] yourself\n",
            "- Why is the sibling missing?\n",
            "<!-- /agent:queue -->\n",
        );
        let entries = queue_entries_from_content(content);

        let prepared = prepare_free_text_admission(
            content,
            &entries,
            None,
            &FreeTextAdmissionScope::All,
            false,
            "doc-id",
        )
        .unwrap()
        .unwrap();

        assert_eq!(prepared.admitted_count, 2);
        assert_eq!(prepared.unique_ids.len(), 2);
        assert!(prepared.warnings.is_empty(), "{:?}", prepared.warnings);
        assert!(!prepared.unique_ids.iter().any(|id| id == "existing"));
        assert!(prepared.content.contains("verify [#existing] yourself"));
        assert!(prepared.content.contains("Why is the sibling missing?"));

        let admission = prepared.finish(FreeTextAdmissionExecution::Queue).unwrap();
        let queue_entries = queue_entries_from_content(&admission.content);
        assert!(!queue_entries.iter().any(|entry| matches!(
            entry,
            crate::document_queue::QueueEntry::Prompt(prompt)
                if prompt.text == "verify [#existing] yourself"
                    || prompt.text == "Why is the sibling missing?"
        )));
        assert!(crate::queue_response::queue_prompt_text_is_free_text(
            content,
            "verify [#existing] yourself"
        ));
    }

    /// GH #306: queue admission must not steal an existing todo id from a
    /// mid-line citation or remove that citation from the promoted work text.
    #[test]
    fn midline_todo_id_mention_keeps_text_and_coins_a_fresh_id() {
        let content = concat!(
            "<!-- agent:todo -->\n",
            "- [ ] [#draftreview] Review the draft MR\n",
            "<!-- /agent:todo -->\n\n",
            "<!-- agent:queue priority go -->\n",
            "- Why is [#draftreview] still in the todo?\n",
            "<!-- /agent:queue -->\n",
        );
        let entries = queue_entries_from_content(content);

        let prepared = prepare_free_text_admission(
            content,
            &entries,
            None,
            &FreeTextAdmissionScope::All,
            false,
            "doc-id",
        )
        .unwrap()
        .unwrap();

        assert_eq!(prepared.admitted_count, 1);
        assert_eq!(prepared.unique_ids.len(), 1);
        assert_ne!(prepared.unique_ids[0], "draftreview");
        assert!(
            prepared
                .content
                .contains("Why is [#draftreview] still in the todo?")
        );

        let admitted_id = prepared.unique_ids[0].clone();
        let admission = prepared.finish(FreeTextAdmissionExecution::Queue).unwrap();
        assert!(
            admission
                .content
                .contains("- [ ] [#draftreview] Review the draft MR")
        );
        assert!(
            admission
                .content
                .contains(&format!("- ### do [#{admitted_id}]"))
        );
    }

    /// GH #289: the I/O boundary supplies identities from the configured done
    /// archive so free-text promotion cannot mint a historical id again.
    #[test]
    fn free_text_admission_dodges_externally_reserved_done_ids() {
        let content = concat!(
            "<!-- agent:queue -->\n",
            "- Implement checkout setup\n",
            "<!-- /agent:queue -->\n",
        );
        let entries = queue_entries_from_content(content);
        let externally_reserved = HashSet::from(["implementcheckoutsetup".to_string()]);

        let prepared = prepare_free_text_admission_with_reserved(
            content,
            &entries,
            None,
            &FreeTextAdmissionScope::All,
            true,
            "doc-id",
            &externally_reserved,
        )
        .unwrap()
        .unwrap();

        assert_eq!(prepared.unique_ids.len(), 1);
        assert_ne!(prepared.unique_ids[0], "implementcheckoutsetup");
        assert!(prepared.unique_ids[0].starts_with("implementcheckoutsetup-"));
    }

    #[test]
    fn queue_execution_discards_trailing_empty_editor_placeholder() {
        let prompt = "Can you run this on localhost so I can demo this?";
        let content = concat!(
            "<!-- agent:queue -->\n",
            "- Can you run this on localhost so I can demo this?\n",
            "- \n",
            "<!-- /agent:queue -->\n",
            "\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#neighbor] Preserve neighboring work\n",
            "<!-- /agent:backlog -->\n",
        );
        let entries = queue_entries_from_content(content);
        assert_eq!(entries.len(), 1, "the empty marker is not a queue node");

        let prepared = prepare_free_text_admission(
            content,
            &entries,
            None,
            &FreeTextAdmissionScope::All,
            false,
            "doc-id",
        )
        .unwrap()
        .unwrap();
        let id = prepared.unique_ids[0].clone();
        let admission = prepared.finish(FreeTextAdmissionExecution::Queue).unwrap();
        let components = agent_doc_element::element::parse(&admission.content).unwrap();
        let queue = components
            .iter()
            .find(|component| component.name == "queue")
            .unwrap();
        let queue_body = queue.content(&admission.content);

        assert_eq!(queue_body, format!("- ### do [#{id}]\n"));
        assert!(admission.content.contains(prompt));
        assert!(
            admission
                .content
                .contains("- [ ] [#neighbor] Preserve neighboring work")
        );
        assert!(
            !queue_body.lines().any(|line| line.trim() == "-"),
            "Run Agent Doc must not project the editor placeholder as a bare dash"
        );
    }

    #[test]
    fn prepare_and_finish_goal_execution_reuses_existing_backlog_id() {
        let content = concat!(
            "<!-- agent:backlog -->\n",
            "- [ ] [#existing] Implement checkout setup\n",
            "<!-- /agent:backlog -->\n\n",
            "<!-- agent:queue -->\n",
            "- Implement checkout setup\n",
            "<!-- /agent:queue -->\n",
        );
        let entries = queue_entries_from_content(content);

        let prepared = prepare_free_text_admission(
            content,
            &entries,
            None,
            &FreeTextAdmissionScope::All,
            true,
            "doc-id",
        )
        .unwrap()
        .unwrap();

        assert_eq!(prepared.unique_ids, vec!["existing".to_string()]);

        let admission = prepared.finish(FreeTextAdmissionExecution::Goal).unwrap();
        let queue_entries = queue_entries_from_content(&admission.content);

        assert_eq!(admission.execution_label, "goal");
        assert!(admission.queued_ids.is_empty());
        assert!(matches!(
            queue_entries.first(),
            Some(crate::document_queue::QueueEntry::StartFence(None))
        ));
        assert!(queue_entries.iter().any(|entry| matches!(
            entry,
            crate::document_queue::QueueEntry::Prompt(prompt)
                if prompt.text == "/goal Implement backlog item(s): #existing"
        )));
        assert!(!queue_entries.iter().any(|entry| matches!(
            entry,
            crate::document_queue::QueueEntry::Prompt(prompt)
            if prompt.text == "Implement checkout setup"
        )));
    }

    #[test]
    fn continued_queue_draft_updates_adjacent_snapshot_item_instead_of_duplicating_it() {
        let content = concat!(
            "<!-- agent:backlog priority queue -->\n",
            "- [ ] [#existing] Implement release and publish\n",
            "<!-- /agent:backlog -->\n\n",
            "<!-- agent:queue go -->\n",
            "- do [#before]\n",
            "- 🚧 do [#existing]\n",
            "- Implement release and publish and install\n",
            "- do [#after]\n",
            "<!-- /agent:queue -->\n",
        );
        let entries = queue_entries_from_content(content);

        let prepared = prepare_free_text_admission(
            content,
            &entries,
            None,
            &FreeTextAdmissionScope::All,
            false,
            "doc-id",
        )
        .unwrap()
        .unwrap();
        assert_eq!(prepared.unique_ids, vec!["existing".to_string()]);

        let admission = prepared.finish(FreeTextAdmissionExecution::Queue).unwrap();
        let components = agent_doc_element::element::parse(&admission.content).unwrap();
        let backlog = components
            .iter()
            .find(|component| component.name == "backlog")
            .unwrap();
        let (_, items, _) =
            agent_doc_element_backlog::backlog::parse_items(backlog.content(&admission.content));
        assert_eq!(items.len(), 1, "{:#?}", items);
        assert_eq!(items[0].id, "existing");
        assert_eq!(items[0].text, "Implement release and publish and install");

        let queue_entries = queue_entries_from_content(&admission.content);
        assert_eq!(
            queue_entries
                .iter()
                .filter_map(crate::queue_projection::queue_entry_do_id)
                .collect::<Vec<_>>(),
            vec!["before", "existing", "after"],
            "the continued draft must survive in its authored sibling slot"
        );
        assert_eq!(
            queue_entries
                .iter()
                .filter_map(crate::queue_projection::queue_entry_do_id)
                .filter(|id| id == "existing")
                .count(),
            1,
            "the partial snapshot and continued draft must converge to one queue head:\n{}",
            admission.content
        );
        assert!(
            !admission
                .content
                .contains("- Implement release and publish and install\n")
        );
    }

    #[test]
    fn non_adjacent_similar_queue_draft_remains_distinct_work() {
        let content = concat!(
            "<!-- agent:backlog priority queue -->\n",
            "- [ ] [#existing] Implement release and publish\n",
            "- [ ] [#other] Review release notes\n",
            "<!-- /agent:backlog -->\n\n",
            "<!-- agent:queue go -->\n",
            "- 🚧 do [#existing]\n",
            "- do [#other]\n",
            "- Implement release and publish and install\n",
            "<!-- /agent:queue -->\n",
        );
        let entries = queue_entries_from_content(content);

        let prepared = prepare_free_text_admission(
            content,
            &entries,
            None,
            &FreeTextAdmissionScope::All,
            false,
            "doc-id",
        )
        .unwrap()
        .unwrap();
        assert_eq!(prepared.unique_ids.len(), 1);
        assert_ne!(prepared.unique_ids[0], "existing");

        let admission = prepared.finish(FreeTextAdmissionExecution::Queue).unwrap();
        let components = agent_doc_element::element::parse(&admission.content).unwrap();
        let backlog = components
            .iter()
            .find(|component| component.name == "backlog")
            .unwrap();
        let (_, items, _) =
            agent_doc_element_backlog::backlog::parse_items(backlog.content(&admission.content));
        assert_eq!(items.len(), 3, "{:#?}", items);
        assert!(
            items.iter().any(|item| {
                item.id == "existing" && item.text == "Implement release and publish"
            })
        );
        assert!(items.iter().any(|item| {
            item.id != "existing" && item.text == "Implement release and publish and install"
        }));
    }

    fn backlog_items(content: &str) -> Vec<agent_doc_element_backlog::backlog::PendingItem> {
        let components = agent_doc_element::element::parse(content).unwrap();
        let backlog = components
            .iter()
            .find(|component| component.name == "backlog")
            .unwrap();
        agent_doc_element_backlog::backlog::parse_items(backlog.content(content)).1
    }

    const ABOUT_LINE: &str = "Add an `About Agent Doc` Editor action + menu item to show which version of Agent Doc + Plugin is running?";

    /// `#halftypedcoin` real case (tasks/agent-doc/agent-doc-bugs.md,
    /// 2026-10-04): the operator had just typed `- Add a ``` (the editor
    /// auto-paired the backticks) when queue maintenance coined it into a stub
    /// backlog id. The half-typed line must stay free text; the finished line
    /// beside it is still coined.
    #[test]
    fn half_typed_code_span_queue_line_is_not_coined() {
        assert!(!free_text_prompt_is_backlog_task("Add a ``"));
        assert!(free_text_prompt_is_backlog_task(ABOUT_LINE));

        let content =
            format!("<!-- agent:queue -->\n- {ABOUT_LINE}\n- Add a ``\n<!-- /agent:queue -->\n");
        let entries = queue_entries_from_content(&content);
        let prepared = prepare_free_text_admission(
            &content,
            &entries,
            None,
            &FreeTextAdmissionScope::All,
            false,
            "doc-id",
        )
        .unwrap()
        .unwrap();
        assert_eq!(prepared.admitted_count, 1);
        assert_eq!(prepared.unique_ids.len(), 1);

        let admission = prepared.finish(FreeTextAdmissionExecution::Queue).unwrap();
        let items = backlog_items(&admission.content);
        assert_eq!(items.len(), 1, "{items:#?}");
        assert_eq!(items[0].text, ABOUT_LINE);
        let queue_entries = queue_entries_from_content(&admission.content);
        assert!(
            queue_entries.iter().any(|entry| matches!(
                entry,
                crate::document_queue::QueueEntry::Prompt(prompt) if prompt.text == "Add a ``"
            )),
            "the half-typed line must stay as free text:\n{}",
            admission.content
        );
    }

    /// A finished line is still coined, with or without typing evidence, once
    /// it has been quiet for the window.
    #[test]
    fn complete_queue_line_is_still_coined() {
        let content = format!("<!-- agent:queue -->\n- {ABOUT_LINE}\n<!-- /agent:queue -->\n");
        let entries = queue_entries_from_content(&content);
        let settled = FreeTextCoinGate {
            observed: Some(FreeTextCoinObservation {
                settled_text: content.clone(),
                quiet_for_ms: 2_500,
            }),
            debounce_ms: 2_000,
            max_hold_ms: agent_doc_debounce::edit_settle::DEFAULT_MAX_HOLD_MS,
        };
        for gate in [FreeTextCoinGate::structural_only(), settled] {
            let (scope, held) =
                gate_free_text_admission_scope(FreeTextAdmissionScope::All, &entries, &gate);
            assert!(held.is_empty(), "{gate:?}: {held:?}");
            let prepared =
                prepare_free_text_admission(&content, &entries, None, &scope, false, "doc-id")
                    .unwrap()
                    .expect("a finished, settled line is coined");
            assert_eq!(prepared.unique_ids.len(), 1);
        }
    }

    /// The typing-gate hold defers coining: a line that changed after the
    /// quiescence wait settled (absent from the settled text) or that has not
    /// been quiet for the window is held as free text this pass. A plainly
    /// unfinished line is never coined, even past the max-hold.
    #[test]
    fn typing_gate_hold_defers_coining() {
        let line = "Add a `Dashboard` editor prompt + action to show the Agent Doc dashboard";
        let content = format!("<!-- agent:queue -->\n- {line}\n<!-- /agent:queue -->\n");
        let entries = queue_entries_from_content(&content);
        let gate = |settled_text: String, quiet_for_ms: u64| FreeTextCoinGate {
            observed: Some(FreeTextCoinObservation {
                settled_text,
                quiet_for_ms,
            }),
            debounce_ms: 2_000,
            max_hold_ms: agent_doc_debounce::edit_settle::DEFAULT_MAX_HOLD_MS,
        };

        // `#inboxdup`: a line absent from the settled observation is still being
        // typed, so maintenance must not prefix `📥`. A saved document with no
        // observation still may. A line present and quiet still may.
        let held_gate = gate(String::new(), 2_500);
        assert!(!held_gate.allows_cosmetic_pending(line));
        assert!(FreeTextCoinGate::structural_only().allows_cosmetic_pending(line));
        assert!(FreeTextCoinGate::structural_only().allows_cosmetic_pending("Add a ``"));
        let quiet_gate = gate(content.clone(), 2_500);
        assert!(quiet_gate.allows_cosmetic_pending(line));
        assert!(quiet_gate.allows_cosmetic_pending(&format!("### {line}")));
        assert!(quiet_gate.allows_cosmetic_pending(&format!("{line} [#q-513d940fcac2]")));
        assert!(!held_gate.allows_cosmetic_pending(&format!("{line} [#q-513d940fcac2]")));

        // The wait settled on the half-typed draft; the operator kept typing.
        let typed_after_settle = gate(
            "<!-- agent:queue -->\n- Add a ``\n<!-- /agent:queue -->\n".to_string(),
            2_400,
        );
        let (scope, held) = gate_free_text_admission_scope(
            FreeTextAdmissionScope::All,
            &entries,
            &typed_after_settle,
        );
        assert_eq!(held, vec![line.to_string()]);
        assert!(
            prepare_free_text_admission(&content, &entries, None, &scope, false, "doc-id")
                .unwrap()
                .is_none(),
            "a line still being typed must not be coined"
        );

        // Present in the settled text but inside the hold window.
        let recent = gate(content.clone(), 300);
        let (_, held) =
            gate_free_text_admission_scope(FreeTextAdmissionScope::All, &entries, &recent);
        assert_eq!(held.len(), 1);

        // Quiet past the window: coined.
        let quiet = gate(content.clone(), 2_100);
        let (scope, held) =
            gate_free_text_admission_scope(FreeTextAdmissionScope::All, &entries, &quiet);
        assert!(held.is_empty());
        assert!(
            prepare_free_text_admission(&content, &entries, None, &scope, false, "doc-id")
                .unwrap()
                .is_some()
        );

        // Unfinished text is never coined, even past the max-hold.
        let stale = gate("- Add a ``\n".to_string(), 600_000);
        assert!(!stale.allows_coining("Add a ``"));
        assert!(!FreeTextCoinGate::structural_only().allows_coining("Should we publish the"));
    }

    /// `#promptseen`: a settled line inside the hold window is seen. The prefix
    /// is `👀`. Prepare emits `📥` once the same line has been quiet long enough.
    /// An unfinished line and a line absent from the observation stay unmarked.
    #[test]
    fn seen_glyph_marks_a_prompt_before_prepare_emits_it() {
        let line = "Release the sample.";
        let content = format!("<!-- agent:queue -->\n- {line}\n<!-- /agent:queue -->\n");
        let gate = |settled_text: String, quiet_for_ms: u64| FreeTextCoinGate {
            observed: Some(FreeTextCoinObservation {
                settled_text,
                quiet_for_ms,
            }),
            debounce_ms: 2_000,
            max_hold_ms: agent_doc_debounce::edit_settle::DEFAULT_MAX_HOLD_MS,
        };
        assert_eq!(
            agent_doc_document::queue_projection::QueueLifecycleMarker::Seen.default_prefix(),
            "👀",
            "the seen glyph is `👀`"
        );

        let held = gate(content.clone(), 300);
        assert!(
            held.seen_prompt_awaiting_prepare_emit(line),
            "a settled prompt still inside the hold wears `👀`"
        );
        assert!(!held.allows_cosmetic_pending(line));
        assert!(held.seen_prompt_awaiting_prepare_emit(&format!("### {line}")));

        let quiet = gate(content, 2_500);
        assert!(
            quiet.allows_cosmetic_pending(line),
            "once quiet, prepare emits `📥` in place of `👀`"
        );

        let unfinished = gate("- Add a ``\n".to_string(), 2_500);
        assert!(!unfinished.seen_prompt_awaiting_prepare_emit("Add a ``"));
        assert!(!gate(String::new(), 2_500).seen_prompt_awaiting_prepare_emit(line));
        assert!(!FreeTextCoinGate::structural_only().seen_prompt_awaiting_prepare_emit(line));
    }

    /// A stub coined from a half-typed line before this fix (`[#gvqv] Add a
    /// ```) absorbs the operator's continued line beside its `do` head instead
    /// of leaving a meaningless stub plus a duplicate free-text head, even
    /// though the stub is below the strict-prefix length floor.
    #[test]
    fn half_typed_stub_absorbs_its_continued_line() {
        let continued = "Add a `Dashboard` editor prompt + action to show the Agent Doc dashboard. Can we also support a dashboard md file that live updates?";
        let content = format!(
            "<!-- agent:backlog priority queue -->\n- [ ] [#gvqv] Add a ``\n<!-- /agent:backlog -->\n\n<!-- agent:queue go -->\n- do [#gvqv]\n- {continued}\n<!-- /agent:queue -->\n"
        );
        let entries = queue_entries_from_content(&content);
        let prepared = prepare_free_text_admission(
            &content,
            &entries,
            None,
            &FreeTextAdmissionScope::All,
            false,
            "doc-id",
        )
        .unwrap()
        .unwrap();
        assert_eq!(prepared.unique_ids, vec!["gvqv".to_string()]);

        let admission = prepared.finish(FreeTextAdmissionExecution::Queue).unwrap();
        let items = backlog_items(&admission.content);
        assert_eq!(items.len(), 1, "{items:#?}");
        assert_eq!(items[0].id, "gvqv");
        assert_eq!(items[0].text, continued);
        let queue_entries = queue_entries_from_content(&admission.content);
        assert_eq!(
            queue_entries
                .iter()
                .filter_map(crate::queue_projection::queue_entry_do_id)
                .filter(|id| id == "gvqv")
                .count(),
            1,
            "{}",
            admission.content
        );
        assert!(!admission.content.contains(&format!("- {continued}\n")));
    }

    /// `#queuecruft`: the live `agent-doc-bugs.md` shape. A free-text queue item
    /// pasted across two lines (the second an indented continuation) is
    /// ONE item: the promoted backlog text carries both lines joined, and the
    /// queue replacement removes every line of it. Before the fix the second
    /// line stayed behind as orphaned `Freeform` residue, and the prepended
    /// `do [#id]` mirror then detached it from its parent.
    #[test]
    fn promotion_of_a_multiline_free_text_item_leaves_no_orphaned_continuation() {
        let first =
            "Run Agent Doc on frontend.md error: dispatch-only claude reopen refused to inject";
        let second = "the route-owned host supervisor (pid 1989646) serving this document is mapping a STALE agent-doc binary.";
        let content = format!(
            "<!-- agent:queue -->\n- do [#runctrlclaude]\n- {first}\n  {second}\n- do [#explicitrunqueue]\n<!-- /agent:queue -->\n\n<!-- agent:backlog -->\n- [ ] [#runctrlclaude] Ctrl-C wedge\n- [ ] [#explicitrunqueue] Explicit run on claimed head\n<!-- /agent:backlog -->\n"
        );
        let entries = queue_entries_from_content(&content);

        let prepared = prepare_free_text_admission(
            &content,
            &entries,
            None,
            &FreeTextAdmissionScope::All,
            false,
            "bugs-doc",
        )
        .unwrap()
        .unwrap();
        assert_eq!(prepared.admitted_count, 1);
        let new_id = prepared.unique_ids[0].clone();
        let components = agent_doc_element::element::parse(&prepared.content).unwrap();
        let backlog = components
            .iter()
            .find(|component| component.name == "backlog")
            .unwrap();
        let (_, items, _) =
            agent_doc_element_backlog::backlog::parse_items(backlog.content(&prepared.content));
        let promoted = items.iter().find(|item| item.id == new_id).unwrap();
        assert_eq!(promoted.text, format!("{first} {second}"));

        let admission = prepared.finish(FreeTextAdmissionExecution::Queue).unwrap();
        let queue = agent_doc_element::element::parse(&admission.content)
            .unwrap()
            .into_iter()
            .find(|component| component.name == "queue")
            .unwrap();
        let queue_body = queue.content(&admission.content);
        assert!(
            !queue_body.contains("route-owned host supervisor"),
            "continuation line orphaned in the queue: {queue_body}"
        );
        assert!(!queue_body.contains(first));
        let queue_entries = queue_entries_from_content(&admission.content);
        assert!(
            !queue_entries
                .iter()
                .any(|entry| matches!(entry, crate::document_queue::QueueEntry::Freeform(_))),
            "{queue_entries:?}"
        );
        assert!(queue_body.contains(&format!("do [#{new_id}]")));
    }

    /// Indented continuation is promoted the same way.
    #[test]
    fn promotion_joins_indented_continuation_lines() {
        let content = concat!(
            "<!-- agent:queue -->\n",
            "- Investigate the flaky route test\n",
            "  it fails only under nextest\n",
            "<!-- /agent:queue -->\n",
        );
        let entries = queue_entries_from_content(content);
        let actionable =
            collect_actionable_free_text_prompts(None, &entries, &FreeTextAdmissionScope::All);
        assert_eq!(
            actionable.prompts,
            vec![FreeTextWorkPrompt {
                text: "Investigate the flaky route test it fails only under nextest".to_string()
            }]
        );
    }

    /// `#replyasbacklog` (agent-doc-bugs.md, 2026-11-04): the operator typed
    /// "Why do we want this?" beneath the `#hookcreatedsubmodules` waiting
    /// item. Admission coined backlog `#want` from it and replaced the reply
    /// with `- do [#want]`, so the dispatch preamble quoted `do [#want]`
    /// instead of the operator's words. A reply inside a waiting packet is
    /// decision evidence for that item, never work of its own.
    #[test]
    fn reply_under_waiting_item_stays_a_verbatim_reply() {
        const REPLY: &str = "Why do we want this?";
        let content = concat!(
            "<!-- agent:queue priority -->\n",
            "- ### do [#before]\n",
            "  - ~~[#hookcreatedsubmodules] Keep or remove the .claude/settings.json files make install created at 16:20 in 18 submodules with only .agent-doc state; untracked in each repo <!-- agent-doc:waiting-item -->~~\n",
            "    - **Next:** you — reply under this item with the decision or result it asks for (evidence: no answer or attempt in its packet yet) ▫️\n",
            "    - **Response:** Keep or remove the .claude/settings.json files make install created at 16:20 in 18 submodules with only .agent-doc state; untracked in each repo ▫️\n",
            "      - **Timestamp:** 2026-11-04T21:30-05:00 ▫️\n",
            "      - **Question:** What decision or completion result should be recorded? ▫️\n",
            "      - **Next actions:** ▫️\n",
            "        - **Action:** Keep or remove the .claude/settings.json files make install created at 16:20 in 18 submodules with only .agent-doc state; untracked in each repo ▫️\n",
            "      - Why do we want this?\n",
            "- ### do [#after]\n",
            "<!-- /agent:queue -->\n",
        );
        let entries = queue_entries_from_content(content);
        assert!(
            free_text_prompt_is_backlog_task(REPLY),
            "the reply reads as a prompt target on its own; only its slot makes it a reply"
        );
        let actionable =
            collect_actionable_free_text_prompts(None, &entries, &FreeTextAdmissionScope::All);
        assert!(
            actionable.prompts.is_empty(),
            "a waiting-packet reply is not backlog work: {actionable:?}"
        );
        // The same words seen again as the exchange prompt are that reply,
        // not new work: nothing is coined and the row is untouched.
        for exchange in [None, Some(REPLY)] {
            let prepared = prepare_free_text_admission(
                content,
                &entries,
                exchange,
                &FreeTextAdmissionScope::All,
                false,
                "doc-id",
            )
            .unwrap();
            assert!(
                prepared.is_none(),
                "{exchange:?}: nothing to admit: {:?}",
                prepared.map(|prepared| prepared.content)
            );
        }
    }

    /// `#replyasbacklog` (haiven-dev sdk-dev.md, 2026-11-03): the operator's
    /// answer "Add Dillon + Eddie. ..." beneath an offered choice of a
    /// subagent operator request was replaced by `do [#q-c2010d98af04]`, the
    /// row's own stable handle coined into a backlog id. An answer under a
    /// request's offered choice stays the operator's words.
    #[test]
    fn answer_under_offered_choice_stays_verbatim() {
        let content = concat!(
            "<!-- agent:run subagents priority go -->\n",
            "- [#tdadr0046approvers] ADR 0046 approvers\n",
            "  - **Done as-is**: Dillon's approval on #88 counts as his review. Leave the ADR naming Luke and close `#tdadr0046approvers`. [#q-865c445b9b8a]\n",
            "    - **Closed by:** [#r-3b817c02c2e8]\n",
            "      - **Choices:**\n",
            "        - **Request**: [#subagent-operator-request-adr0046-sibling-pick]\n",
            "        - **Done as-is**: treat Dillon's approval on #88 as his review, leave the ADR naming Luke, and close `#tdadr0046approvers`.\n",
            "        - **Add Dillon by follow-up PR**: branch from `origin/main` in that worktree, name Luke Richey and Dillon Storm on line 76, then commit, push, open a haiven-docs pull request, and request Luke's review.\n",
            "          - ☑️ [#subagent:c238dillon#2] Add Dillon + Eddie. We usually have a consensus over the decision. Luke has the final say on the policy policy and we follow the policy. Dillon or Eddie will speak with Luke to grant a decision. [#q-c2010d98af04]\n",
            "        - **Something else**: say how to record his role, for example as a reviewer rather than an approver.\n",
            "<!-- /agent:run -->\n",
        );
        let entries = queue_entries_from_content(content);
        let actionable =
            collect_actionable_free_text_prompts(None, &entries, &FreeTextAdmissionScope::All);
        assert!(
            !actionable
                .prompts
                .iter()
                .any(|prompt| prompt.text.contains("Add Dillon + Eddie")),
            "an answer under an offered choice is not backlog work: {actionable:?}"
        );
        let prepared = prepare_free_text_admission(
            content,
            &entries,
            None,
            &FreeTextAdmissionScope::All,
            false,
            "doc-id",
        )
        .unwrap();
        assert!(
            prepared.is_none(),
            "the answer's handle must not become a backlog id: {:?}",
            prepared.map(|prepared| prepared.content)
        );
    }

    /// `#replyasbacklog`: a nested answer under a request-key row
    /// (`[#subagent-operator-request-x]`) or under a work row that carries a
    /// request annotation (`#subpromptanswer`) answers that request.
    #[test]
    fn answer_under_operator_request_row_stays_verbatim() {
        for parent in [
            "- [#subagent-operator-request-push-target]\n",
            "- do [#push] [#subagent-operator-request-push-target]\n",
        ] {
            let content = format!(
                "<!-- agent:run subagents priority go -->\n{parent}  - Should this push to main? Use origin/main.\n<!-- /agent:run -->\n"
            );
            let entries = queue_entries_from_content(&content);
            let actionable =
                collect_actionable_free_text_prompts(None, &entries, &FreeTextAdmissionScope::All);
            assert!(
                actionable.prompts.is_empty(),
                "{parent:?}: an answer under a request is not backlog work: {actionable:?}"
            );
            // Typed again as the exchange prompt it is the same answer: no
            // backlog id and no second top-level row beside it.
            let prepared = prepare_free_text_admission(
                &content,
                &entries,
                Some("Should this push to main? Use origin/main."),
                &FreeTextAdmissionScope::None,
                false,
                "doc-id",
            )
            .unwrap();
            assert!(prepared.is_none(), "{parent:?}");
        }
    }

    /// `#replyasbacklog` (agent-doc-bugs.md, 2026-12-20): `approved` typed as a
    /// child line under the `🙋` gate `[#q-8679cad2476f] follow-up: operator:
    /// … [operator-verify] [#q-ce77e58c72c4]` was coined into backlog
    /// `[#approved]` and replaced by `do [#approved]`. An answer under a row
    /// that waits on the operator belongs to that row and its generated id.
    /// Free text under the same row once it carries a verdict, or under
    /// ordinary work, still promotes (`#queuenest`).
    #[test]
    fn answer_under_operator_gate_is_never_coined() {
        let gate = "  - 🙋 [#q-8679cad2476f] follow-up: operator: Consider lowering `vm.swappiness` from 150. [operator-verify] [#q-ce77e58c72c4]\n";
        for (parent, answer) in [
            (gate, "approved"),
            (gate, "Keep 150 for now, revisit after the next build"),
            (
                "  - 🙋 Verify the explorer after install. [operator-verify]\n",
                "approved",
            ),
        ] {
            let content = format!(
                "<!-- agent:run id=\"main\" subagents priority go -->\n- ### Plan faster iteration. [#q-da4cecac6814]\n{parent}    - {answer}\n<!-- /agent:run -->\n"
            );
            let entries = queue_entries_from_content(&content);
            let index = entries
                .iter()
                .position(|entry| {
                    matches!(entry,
                    crate::document_queue::QueueEntry::Prompt(prompt) if prompt.text == answer)
                })
                .expect("answer row");
            assert!(entry_is_operator_reply_slot(&entries, index), "{parent:?}");
            let prepared = prepare_free_text_admission(
                &content,
                &entries,
                None,
                &FreeTextAdmissionScope::All,
                false,
                "doc-id",
            )
            .unwrap();
            assert!(
                prepared.is_none(),
                "{parent:?}/{answer:?}: an answer is not backlog work: {:?}",
                prepared.map(|prepared| prepared.content)
            );
        }

        // The gate is answered inline, so it no longer waits: a new child is
        // ordinary nested work and keeps its in-place promotion.
        let answered = "  - [#q-8679cad2476f] follow-up: operator: Consider lowering `vm.swappiness`. [operator-verify] [#q-ce77e58c72c4]: approved\n";
        let content = format!(
            "<!-- agent:run id=\"main\" subagents priority go -->\n- ### Plan faster iteration. [#q-da4cecac6814]\n{answered}    - Fix the flaky route test\n<!-- /agent:run -->\n"
        );
        let entries = queue_entries_from_content(&content);
        let prepared = prepare_free_text_admission(
            &content,
            &entries,
            None,
            &FreeTextAdmissionScope::All,
            false,
            "doc-id",
        )
        .unwrap();
        assert!(prepared.is_some(), "ordinary nested work still promotes");
    }

    /// Prose that merely contains the word "do" is neither a `do [#id]`
    /// directive nor an id-backed head.
    #[test]
    fn prose_containing_do_is_not_a_do_directive() {
        for prose in [
            "Why do we want this?",
            "What do you think? Do we still need it?",
            "Please do the rollout after review",
        ] {
            assert!(!crate::queue_heads::is_do_directive(prose), "{prose}");
            let entry = crate::document_queue::QueueEntry::Prompt(
                crate::document_queue::QueuePrompt::new(prose),
            );
            assert_eq!(
                crate::queue_projection::queue_entry_do_id(&entry),
                None,
                "{prose}"
            );
        }
    }

    #[test]
    fn nested_plain_question_and_reply_are_not_independent_backlog_work() {
        const QUESTION: &str = "Hub design: do you want one coordinator for this harness? This includes layout and closing finished panes.";
        let content = format!(
            "<!-- agent:queue id=main subagents go -->\n- {QUESTION}\n  - 📥 Yes\n- Implement an unrelated change\n<!-- /agent:queue -->\n"
        );
        let entries = queue_entries_from_content(&content);
        for exchange in [None, Some(QUESTION), Some("Yes")] {
            let prepared = prepare_free_text_admission(
                &content,
                &entries,
                exchange,
                &FreeTextAdmissionScope::All,
                false,
                "doc-id",
            )
            .unwrap()
            .unwrap();
            assert_eq!(prepared.admitted_count, 1);
            assert_eq!(
                backlog_items(&prepared.content)[0].text,
                "Implement an unrelated change"
            );
            let admitted = prepared.finish(FreeTextAdmissionExecution::Queue).unwrap();
            let head = format!("{QUESTION}: Yes");
            assert!(
                crate::queue_continuation::all_queue_head_texts(&admitted.content)
                    .unwrap()
                    .contains(&head)
            );
            assert!(
                crate::queue_response::submitted_queue_prompt(&admitted.content, &head)
                    .starts_with(&format!("{head}\n"))
            );
        }
    }

    #[test]
    fn generated_ids_do_not_make_a_question_and_answer_promotable() {
        let content = concat!(
            "<!-- agent:queue id=main subagents go -->\n",
            "- Use a single hub? [#q-111111111111]\n",
            "  - 🟡 [#subagent:test#2] No. [#q-222222222222]\n",
            "<!-- /agent:queue -->\n",
        );
        let entries = queue_entries_from_content(content);
        for exchange in [None, Some("Use a single hub?"), Some("No.")] {
            assert!(
                collect_actionable_free_text_prompts(
                    exchange,
                    &entries,
                    &FreeTextAdmissionScope::All
                )
                .prompts
                .is_empty()
            );
        }
        assert_eq!(
            crate::document_queue::executable_prompt_indexes(&entries),
            [1]
        );
    }

    /// Free text nested under a bare tracked group is promoted in its slot.
    #[test]
    fn free_text_under_plain_work_parent_is_still_promoted() {
        let content = concat!(
            "<!-- agent:run subagents priority go -->\n",
            "- [#push]\n",
            "  - Is this tree still blocked? If not, update the head run item.\n",
            "<!-- /agent:run -->\n",
        );
        let entries = queue_entries_from_content(content);
        let prepared = prepare_free_text_admission(
            content,
            &entries,
            None,
            &FreeTextAdmissionScope::All,
            false,
            "doc-id",
        )
        .unwrap()
        .expect("nested free text is admitted");
        assert_eq!(prepared.promotions.len(), 1);
    }
}
