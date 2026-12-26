//! An answered question does not finish the row it was asked under
//! (`#answeredquestionparent`).
//!
//! The operator asks a question by typing a child row under work that is still
//! open: `What is the pairing grant?` under an `[operator-verify]` decision, or
//! `are the actions minutes free?` under a `#gh-fix` row. The answer strikes the
//! child. Every nested row was then struck, so the runtime projection, context
//! settlement and `#treefinish` each read the parent as a finished group label
//! and struck it too, and struck it again on the next pass after the operator
//! reopened it.
//!
//! A group label (`Release train`) has no work beyond its children, so it still
//! closes with them. A row that was work before the question was typed does not.
//! [`parent_work_open`] and [`node_work_open`] are the same rule over parsed
//! queue entries and over the queue tree. A live row's own work is open when:
//!
//! - a projected `**Next actions:**` row of an open prompt blocker sits
//!   directly under it; or
//! - it is work of its own ([`is_own_work`]), its own response is not
//!   `**State:** Complete.`, and at least one of its outermost struck rows is a
//!   question ([`crate::gate_reply::reply_is_question`]) while every other one
//!   is a follow-up row. A struck follow-up is its own unit of work.
//!
//! Any other struck child (a directive, a decision, the completion follow-up
//! settlement adds) is evidence about the parent's work, so the parent closes
//! as it did before. A struck row is never reopened by this rule.

use crate::document_queue::{QueueEntry, split_list_item};
use crate::queue_tree::QueueTreeNode;

fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or_default()
}

/// Whether the row waits on a person, by its own text: an `[operator-verify]`
/// row or a human-owned follow-up. Such a row is settled by its gate or
/// third-party rule, never by an agent follow-up.
pub(crate) fn waits_on_person(text: &str) -> bool {
    use crate::followup_owner::{
        ActionItemOwner, carries_operator_owned_tag, explicit_owner_label, followup_row_action_item,
    };
    carries_operator_owned_tag(text)
        || followup_row_action_item(&crate::response_remaining::plain_text(first_line(text)))
            .and_then(explicit_owner_label)
            == Some(ActionItemOwner::Human)
}

/// Whether the row carries a generated `[#q-…]` id. Only an executable leaf is
/// ever given one, so the row was work before anything was nested under it.
fn carries_generated_id(line: &str) -> bool {
    let line = agent_doc_element_queue::queue_report_state_annotation(line)
        .map_or(line, |(range, _)| &line[..range.start])
        .trim();
    agent_doc_element_queue::strip_generated_queue_prompt_id_annotation(line).trim() != line
}

/// Whether the row is work of its own rather than a label for its children: it
/// waits on a person, is a `do [#id]` directive, or carries a generated id. A
/// pull-request heading and a subject head are containers, and a row with an
/// inline operator verdict is answered.
pub(crate) fn is_own_work(text: &str) -> bool {
    let line = first_line(text);
    if crate::queue_continuation::head_carries_operator_verdict(line) {
        return false;
    }
    if waits_on_person(line) {
        return true;
    }
    if crate::queue_directive::explicit_do_directive_target_id(line).is_some() {
        return true;
    }
    carries_generated_id(line)
        && !crate::document_queue::is_bare_pull_request_url(line)
        && crate::followup_group::subject_slug(line).is_none()
}

/// Fold the outermost struck rows' texts: `true` when at least one is a
/// question and the rest are follow-up rows.
fn only_questions<'a>(children: impl IntoIterator<Item = &'a str>) -> bool {
    let mut asked = false;
    for text in children {
        let plain = crate::response_remaining::plain_text(first_line(text));
        if crate::followup_owner::followup_row_action_item(&plain).is_some() {
            continue;
        }
        if !crate::gate_reply::reply_is_question(&plain) {
            return false;
        }
        asked = true;
    }
    asked
}

/// The indent and body of an inert list row.
fn inert_row(entry: &QueueEntry) -> Option<(usize, &str)> {
    let QueueEntry::Freeform(raw) = entry else {
        return None;
    };
    let (indent, _, body) = raw.lines().next().and_then(split_list_item)?;
    Some((indent, body.trim()))
}

/// Whether an open prompt blocker projects its next action directly under the
/// row at `index`. The row is removed once the blocker resolves.
pub(crate) fn holds_blocker_next(entries: &[QueueEntry], index: usize) -> bool {
    direct_inert_rows(entries, index)
        .any(|(_, body)| crate::gate_reply::is_projected_blocker_next_body(body))
}

/// The inert rows directly under `index`: those no struck or live row and no
/// other inert row encloses.
fn direct_inert_rows(entries: &[QueueEntry], index: usize) -> impl Iterator<Item = (usize, &str)> {
    let end = crate::waiting_packet::subtree_end(entries, index);
    let mut enclosing: Option<usize> = None;
    (index + 1..end).filter_map(move |at| {
        let indent = crate::waiting_packet::entry_list_indent(&entries[at])?;
        if enclosing.is_some_and(|outer| indent > outer) {
            return None;
        }
        enclosing = Some(indent);
        inert_row(&entries[at]).map(|(_, body)| (at, body))
    })
}

/// Whether the row's own `**Response [#r-…]**` records `**State:** Complete.`.
fn own_response_complete(entries: &[QueueEntry], index: usize) -> bool {
    direct_inert_rows(entries, index)
        .find(|(_, body)| agent_doc_markdown_ast::overlay::canonical_response_row(body).is_some())
        .is_some_and(|(at, _)| {
            direct_inert_rows(entries, at).any(|(_, body)| {
                body.strip_prefix("**State:** ").is_some_and(|state| {
                    state.trim() == crate::queue_consume::RESPONSE_STATE_COMPLETE
                })
            })
        })
}

/// Whether the live row at `index`, whose nested rows are all struck, still has
/// work of its own (see the module docs).
pub fn parent_work_open(entries: &[QueueEntry], index: usize) -> bool {
    let Some(QueueEntry::Prompt(parent)) = entries.get(index) else {
        return false;
    };
    if holds_blocker_next(entries, index) {
        return true;
    }
    if !is_own_work(&parent.text) || own_response_complete(entries, index) {
        return false;
    }
    let end = crate::waiting_packet::subtree_end(entries, index);
    let mut enclosing: Option<usize> = None;
    let mut struck = Vec::new();
    for entry in &entries[index + 1..end] {
        let QueueEntry::Completed(child) = entry else {
            continue;
        };
        if enclosing.is_some_and(|outer| child.indent > outer) {
            continue;
        }
        enclosing = Some(child.indent);
        struck.push(child.text.as_str());
    }
    only_questions(struck)
}

/// [`parent_work_open`] for the node at `index` of a queue tree.
pub(crate) fn node_work_open(nodes: &[QueueTreeNode], index: usize) -> bool {
    let node = &nodes[index];
    if node.closed || node.waiting_item {
        return false;
    }
    if node.blocker_next.is_some() {
        return true;
    }
    if node.response_complete || !is_own_work(&node.full_text) {
        return false;
    }
    let nested = crate::queue_tree::nested_indexes(nodes, index);
    nodes[nested.clone()].iter().all(|child| child.closed)
        && only_questions(
            nodes[nested]
                .iter()
                .filter(|child| child.depth == node.depth + 1)
                .map(|child| child.full_text.as_str()),
        )
}

#[cfg(test)]
#[path = "answered_question_tests.rs"]
mod tests;
