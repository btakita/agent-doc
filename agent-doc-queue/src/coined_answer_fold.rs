//! Fold an operator answer that free-text admission coined into a backlog id
//! back onto the gate it answers (`#replyasbacklog`).
//!
//! Before `#replyasbacklog`, a child line typed under a `🙋` gate whose row
//! carries a generated `[#q-…]` id was not a reply slot. Preflight free-text
//! admission coined the answer's own words into a backlog id and replaced the
//! row with `do [#id]` in the same write. On `tasks/agent-doc/agent-doc-bugs.md`
//! (2026-12-20) the one-word answer `approved` under
//! `🙋 [#q-8679cad2476f] follow-up: operator: … [operator-verify] [#q-ce77e58c72c4]`
//! became `📥 do [#approved]` plus `- [ ] [#approved] approved`, and the queue
//! offered `do [#approved]` as fresh work.
//!
//! The repair restores the operator's words to the row and removes the coined
//! item, so the answer is again the gate's child (its claim key is the gate's
//! nest vector, `… [#q-ce77e58c72c4]: approved`). It runs only when the pair is
//! provably one admission's output from a child line under that gate:
//!
//! - the row is exactly `do [#X]` (an inbox `📥` projection allowed, no claim
//!   or other lifecycle marker), nested, with no rows of its own;
//! - it sits in an operator-reply slot
//!   ([`crate::free_text_admission::entry_is_operator_reply_slot`]) directly
//!   beneath a row that carries a generated `[#q-…]` id;
//! - backlog item `X` is open, single-line, and its id is the id admission
//!   derives from its text (the representative id, or that id with a
//!   disambiguating suffix), and the text reads as free-text work;
//! - `#X` appears nowhere else in the document: no todo backlink, response,
//!   exchange note or other row names it.
//!
//! Anything else stays as it is. Operator text is never deleted: the item's
//! text is the operator's line, and it goes back to the row it came from.

use anyhow::{Context, Result};

use crate::document_queue::{self, QueueEntry};

/// One coined answer folded back onto its gate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoldedCoinedAnswer {
    /// The coined backlog id that was removed.
    pub id: String,
    /// The generated id of the gate the answer belongs to.
    pub gate_id: String,
    /// The operator's answer, restored to the row.
    pub answer: String,
}

/// Document after folding coined gate answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoinedAnswerFold {
    pub content: String,
    pub folded: Vec<FoldedCoinedAnswer>,
}

/// Fold every provably coined gate answer back onto its gate. `None` when
/// nothing qualifies, so a second call is a no-op.
pub fn fold_coined_gate_answers(content: &str) -> Result<Option<CoinedAnswerFold>> {
    let mut current = content.to_string();
    let mut folded = Vec::new();
    // One fold per pass: each fold rewrites two components, so offsets are
    // re-read before the next candidate.
    while let Some((next, answer)) = fold_one(&current)? {
        current = next;
        folded.push(answer);
    }
    Ok((!folded.is_empty()).then_some(CoinedAnswerFold {
        content: current,
        folded,
    }))
}

fn fold_one(content: &str) -> Result<Option<(String, FoldedCoinedAnswer)>> {
    let components = agent_doc_element::element::parse(content)?;
    let Some(backlog) = components
        .iter()
        .find(|component| component.name == "backlog")
    else {
        return Ok(None);
    };
    let backlog_body = backlog.content(content);
    let (_, items, _) = agent_doc_element_backlog::backlog::parse_items(backlog_body);
    let queues = crate::queue_set::QueueSet::parse(content, &components)?;
    for block in queues.blocks() {
        let entries = &block.entries;
        for index in 0..entries.len() {
            let Some(candidate) = coined_answer_at(content, entries, index, &items) else {
                continue;
            };
            let mut rewritten = entries.clone();
            if !document_queue::replace_prompt_text_in_place(
                &mut rewritten,
                index,
                candidate.answer.clone(),
                false,
            ) {
                continue;
            }
            let queue_body = document_queue::render(&rewritten);
            let with_queue = block.component.replace_content(content, &queue_body);
            let components = agent_doc_element::element::parse(&with_queue)?;
            let backlog = components
                .iter()
                .find(|component| component.name == "backlog")
                .context("coined answer fold: backlog component vanished")?;
            let (body, _) = agent_doc_element_backlog::backlog::op_take_item(
                backlog.content(&with_queue),
                &candidate.id,
            )?;
            let next = backlog.replace_content(&with_queue, &body);
            return Ok(Some((next, candidate)));
        }
    }
    Ok(None)
}

fn coined_answer_at(
    content: &str,
    entries: &[QueueEntry],
    index: usize,
    items: &[agent_doc_element_backlog::backlog::PendingItem],
) -> Option<FoldedCoinedAnswer> {
    use agent_doc_document::queue_projection::{QueueLifecycleMarker, lifecycle_marker};

    let QueueEntry::Prompt(prompt) = entries.get(index)? else {
        return None;
    };
    if prompt.indent == 0 || prompt.multiline || prompt.text.contains('\n') {
        return None;
    }
    if !matches!(
        lifecycle_marker(&prompt.text),
        None | Some(QueueLifecycleMarker::Pending)
    ) {
        return None;
    }
    let bare = agent_doc_document::queue_projection::strip_in_progress_marker(&prompt.text);
    let id = bare
        .trim()
        .strip_prefix("do [#")?
        .strip_suffix(']')?
        .to_ascii_lowercase();
    if id.is_empty() || !id.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '-') {
        return None;
    }
    // No rows of its own: a coined row is a leaf.
    if entries.get(index + 1).is_some_and(|next| {
        crate::waiting_packet::entry_list_indent(next).is_some_and(|indent| indent > prompt.indent)
    }) {
        return None;
    }
    if !crate::free_text_admission::entry_is_operator_reply_slot(entries, index) {
        return None;
    }
    let gate_id = parent_generated_id(entries, index)?;
    let item = items.iter().find(|item| item.id == id)?;
    if item.state != agent_doc_element_backlog::backlog::PendingState::Open
        || !item.continuation.trim().is_empty()
        || item.text.contains('\n')
    {
        return None;
    }
    let answer = item.text.trim().to_string();
    if !crate::free_text_admission::free_text_prompt_is_backlog_task(&answer)
        || !id_is_derived_from(&id, &answer)
        || id_mentions(content, &id) != 2
    {
        return None;
    }
    Some(FoldedCoinedAnswer {
        id,
        gate_id,
        answer,
    })
}

/// The generated `[#q-…]` id of the row directly above `index` in the tree.
fn parent_generated_id(entries: &[QueueEntry], index: usize) -> Option<String> {
    use crate::waiting_packet::entry_list_indent;
    let depth = entry_list_indent(&entries[index])?;
    let parent = entries[..index]
        .iter()
        .rev()
        .find(|entry| entry_list_indent(entry).is_some_and(|indent| indent < depth))?;
    let (QueueEntry::Prompt(row) | QueueEntry::Completed(row)) = parent else {
        return None;
    };
    let head = agent_doc_element_queue::subprompts::head_without_subprompts(&row.text);
    agent_doc_element_queue::generated_queue_prompt_id(head.trim_end())
}

/// Whether admission would have derived `id` from `text`: the representative
/// id itself, or that id with the `-xxxx` suffix it takes when taken.
fn id_is_derived_from(id: &str, text: &str) -> bool {
    let Some(representative) = agent_doc_element_backlog::backlog::derive_representative_id(text)
    else {
        return false;
    };
    id == representative
        || id
            .strip_prefix(representative.as_str())
            .and_then(|rest| rest.strip_prefix('-'))
            .is_some_and(|suffix| {
                suffix.len() == 4 && suffix.chars().all(|ch| ch.is_ascii_alphanumeric())
            })
}

/// How many times `#id` appears as a whole id token in `content`.
fn id_mentions(content: &str, id: &str) -> usize {
    let lower = content.to_ascii_lowercase();
    let needle = format!("#{id}");
    let is_id_char = |ch: char| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_');
    lower
        .match_indices(&needle)
        .filter(|(at, _)| {
            let after = lower[at + needle.len()..].chars().next();
            let before = lower[..*at].chars().next_back();
            !after.is_some_and(is_id_char) && !before.is_some_and(|ch| ch.is_ascii_alphanumeric())
        })
        .count()
}

#[cfg(test)]
#[path = "coined_answer_fold_tests.rs"]
mod tests;
