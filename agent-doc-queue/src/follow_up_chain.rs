//! One binary follow-up row per attempt (`#followupchain`).
//!
//! Actionable context settlement (`settle_inert_group_parents`,
//! `#queueactionablecontext`) moves a parent's unresolved lifecycle evidence
//! onto one synthesized child such as `☑️ [#owner#gen] Reconcile the reported
//! work, then complete the parent item.` The reported-row response projection
//! (`#reportedrowresponse`) then gives that child its own response tree. A
//! response child makes a row inert structure, so before the guard in
//! settlement the next pass read the follow-up itself as an inert parent: it
//! stripped the marker, minted a nested copy of the same sentence that carried
//! the marker, and the projection answered that copy too. The tree gained one
//! level and the marker hopped down one row on every maintenance cycle.
//!
//! [`collapse_follow_up_chains`] heals the chains older binaries left: the
//! outermost copy is the one follow-up row. It keeps its own id, effect stamp
//! and response, and takes the attempt projection (lifecycle marker, blockers,
//! owner) of the deepest copy that carries one. Every nested copy and the
//! response trees the binary wrote under them are removed. Any other row
//! inside a nested copy, such as an operator's note or answer, is kept and
//! re-indented under the surviving row.

use agent_doc_document::queue_projection::{
    apply_lifecycle_marker_with_blockers, apply_owner_projection, blocked_marker_ids,
    lifecycle_marker, owner_projection,
};

use agent_doc_document::queue_projection::QueueLifecycleMarker;
use agent_doc_element_queue::QueueItemIdentity;

use crate::document_queue::{QueueEntry, QueuePrompt, split_list_item};
use crate::waiting_packet::RECONCILE_REPORTED_SENTENCE;

/// The binary follow-up sentence a live single-line row is.
fn copy_sentence(entry: &QueueEntry) -> Option<&'static str> {
    match entry {
        QueueEntry::Prompt(prompt) if !prompt.multiline => {
            crate::waiting_packet::binary_follow_up_sentence(&prompt.text)
        }
        _ => None,
    }
}

/// Whether `prompt` is a binary follow-up row that still carries the
/// evidence settlement moved onto it: a lifecycle marker or an operator gate.
/// Settlement never re-nests such a row under its own response, so it stays
/// the live end of its lineage and keeps every ancestor open.
pub fn holds_follow_up_evidence(prompt: &QueuePrompt) -> bool {
    !prompt.multiline
        && crate::waiting_packet::binary_follow_up_sentence(&prompt.text).is_some()
        && (lifecycle_marker(&prompt.text).is_some()
            || !agent_doc_document::queue_projection::operator_action_ids(&prompt.text).is_empty())
}

/// `#reconcilerowverify`: whether `prompt` is the generated `Reconcile the
/// reported work, then complete the parent item.` row, live or struck, with no
/// worker attempt of its own (`🟡`, `🚧`, or their lost forms).
pub fn is_reconcile_view(prompt: &QueuePrompt) -> bool {
    !prompt.multiline
        && crate::waiting_packet::binary_follow_up_sentence(&prompt.text)
            == Some(RECONCILE_REPORTED_SENTENCE)
        && matches!(
            lifecycle_marker(&prompt.text),
            None | Some(
                QueueLifecycleMarker::Pending
                    | QueueLifecycleMarker::Reported
                    | QueueLifecycleMarker::LostReported
                    | QueueLifecycleMarker::Reconciling
            )
        )
}

/// `#reconcilerowverify`: index of the item whose reported attempt the row at
/// `index` stands for, when that row is the generated `Reconcile the reported
/// work, then complete the parent item.` child.
///
/// Settlement mints that child directly under the item and moves the item's
/// `☑️ [#owner#generation]` onto it, but the claim, its lineage, and any
/// `integrating` receipt stay keyed by the item. The child is a view of that
/// attempt, never work of its own. A nested copy an older binary minted
/// (`#followupchain`) resolves past the outer copies to the same item. A child
/// that a worker was itself claimed for (`🟡`, `🚧`, or their lost forms)
/// follows its own claim instead.
pub fn reconciled_parent(entries: &[QueueEntry], index: usize) -> Option<usize> {
    let QueueEntry::Prompt(prompt) = entries.get(index)? else {
        return None;
    };
    if !is_reconcile_view(prompt) {
        return None;
    }
    let mut below = prompt.indent;
    for (at, entry) in entries[..index].iter().enumerate().rev() {
        let Some(indent) = row_indent(entry).filter(|indent| *indent < below) else {
            continue;
        };
        below = indent;
        match entry {
            QueueEntry::Prompt(_) if copy_sentence(entry).is_some() => {}
            QueueEntry::Prompt(_) | QueueEntry::Completed(_) => return Some(at),
            // A waiting item nests the attempt inside its response structure.
            _ => {}
        }
    }
    None
}

/// `#reconcilerowverify`: whether the row at `index` is a generated reconcile
/// child whose item is already struck. The strike closed the attempt, so the
/// child names no work, owes no transition, and settlement strikes it too.
pub fn reconciled_parent_closed(entries: &[QueueEntry], index: usize) -> bool {
    reconciled_parent(entries, index)
        .is_some_and(|parent| matches!(entries[parent], QueueEntry::Completed(_)))
}

/// `#reconcilerowverify`: the claim identities the item of the generated
/// reconcile child at `index` may be recorded under; empty for any other row.
///
/// The claim was taken while the item was still a leaf. A nested item keys
/// differently once it has a work child (`#nestlistlineage`), so its identity
/// without this child is listed as well.
pub fn reconciled_parent_identities(
    entries: &[QueueEntry],
    index: usize,
) -> Vec<QueueItemIdentity> {
    let Some(parent) = reconciled_parent(entries, index) else {
        return Vec::new();
    };
    let mut identities = crate::queue_claim::claim_identity_at(entries, parent)
        .into_iter()
        .collect::<Vec<_>>();
    let mut leaf = entries.to_vec();
    leaf.drain(index..subtree_end(entries, index));
    if let Some(identity) = crate::queue_claim::claim_identity_at(&leaf, parent)
        && !identities.contains(&identity)
    {
        identities.push(identity);
    }
    identities
}

/// Strike every generated reconcile child whose item is already struck
/// (`#reconcilerowverify`). A child that still holds a live row, such as an
/// operator's note, stays open. Returns whether anything changed.
pub fn close_reconciled_children(entries: &mut [QueueEntry]) -> bool {
    let closed = (0..entries.len())
        .filter(|index| {
            reconciled_parent_closed(entries, *index)
                && !entries[index + 1..subtree_end(entries, *index)]
                    .iter()
                    .any(|entry| matches!(entry, QueueEntry::Prompt(_)))
        })
        .collect::<Vec<_>>();
    for index in &closed {
        if let QueueEntry::Prompt(prompt) = &entries[*index] {
            let mut completed = prompt.clone();
            completed.text = agent_doc_element_queue::struck_work_text(&prompt.text).to_string();
            entries[*index] = QueueEntry::Completed(completed);
        }
    }
    !closed.is_empty()
}

/// Apply `edit` to every queue body of `document`; `None` when nothing changed.
fn edit_queue_entries(
    document: &str,
    edit: &mut dyn FnMut(&mut Vec<QueueEntry>) -> bool,
) -> Option<String> {
    if !document.contains(RECONCILE_REPORTED_SENTENCE) {
        return None;
    }
    let components = agent_doc_element::element::parse(document).ok()?;
    let mut out = document.to_string();
    let mut changed = false;
    // Last first, so the earlier components' offsets stay valid.
    for queue in components
        .iter()
        .rev()
        .filter(|component| component.name == "queue")
    {
        let Ok(mut entries) = crate::document_queue::parse(queue.content(document)) else {
            continue;
        };
        if edit(&mut entries) {
            out.replace_range(
                queue.open_end..queue.close_start,
                &crate::document_queue::render(&entries),
            );
            changed = true;
        }
    }
    changed.then_some(out)
}

/// [`close_reconciled_children`] over every queue of `document`; `None` when
/// no child was open under a struck item.
pub fn close_reconciled_children_in_document(document: &str) -> Option<String> {
    edit_queue_entries(document, &mut |entries| close_reconciled_children(entries))
}

/// A reported item with its generated reconcile child folded back into it
/// ([`fold_reconciled_child`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoldedReconcile {
    pub document: String,
    /// The item's claim lineage in `document`.
    pub item: String,
}

/// `#reconcilerowverify`: compose the strike of one reported item, named by
/// its own text or by its generated reconcile child's.
///
/// The child carries the item's `☑️ [#owner#generation]` while the claim stays
/// keyed by the item, so a strike of either row alone was wrong: the item
/// refused because an open row sat under it, and the child closed without the
/// item's integration proof. Folding strikes the child and puts its projection
/// back on the item, so one acknowledgement of the item judges and closes the
/// whole attempt. `is_reported` says whether an identity holds a live reported
/// attempt. `None` when `expected` names no such item, or names several.
pub fn fold_reconciled_child(
    document: &str,
    expected: &str,
    owner: Option<&agent_doc_document::queue_projection::QueueOwnerProjection>,
    is_reported: &dyn Fn(&QueueItemIdentity) -> bool,
) -> Option<FoldedReconcile> {
    let wanted = crate::queue_claim::claim_identity(expected);
    let names_child = crate::waiting_packet::binary_follow_up_sentence(expected)
        == Some(RECONCILE_REPORTED_SENTENCE);
    let expected_owner = owner_projection(expected);
    let owner = owner.or(expected_owner.as_ref());
    let matches = |entries: &[QueueEntry], index: usize| {
        let Some(parent) = reconciled_parent(entries, index) else {
            return false;
        };
        let QueueEntry::Prompt(child) = &entries[index] else {
            return false;
        };
        let identities = reconciled_parent_identities(entries, index);
        matches!(entries[parent], QueueEntry::Prompt(_))
            && !entries[index + 1..subtree_end(entries, index)]
                .iter()
                .any(|entry| matches!(entry, QueueEntry::Prompt(_)))
            && identities.iter().any(is_reported)
            && owner
                .zip(owner_projection(&child.text).as_ref())
                .is_none_or(|(wanted, shown)| wanted == shown)
            && (names_child
                || identities.contains(&wanted)
                || crate::queue_claim::claim_identity_at(entries, index).as_ref() == Some(&wanted))
    };
    let mut found = 0;
    let mut item = None;
    let document = edit_queue_entries(document, &mut |entries| {
        let hits = (0..entries.len())
            .filter(|index| matches(entries, *index))
            .collect::<Vec<_>>();
        found += hits.len();
        let [index] = hits.as_slice() else {
            return false;
        };
        let Some(parent) = reconciled_parent(entries, *index) else {
            return false;
        };
        let (QueueEntry::Prompt(mut child), QueueEntry::Prompt(mut row)) =
            (entries[*index].clone(), entries[parent].clone())
        else {
            return false;
        };
        let marker = match lifecycle_marker(&child.text) {
            Some(QueueLifecycleMarker::LostReported) => QueueLifecycleMarker::LostReported,
            _ => QueueLifecycleMarker::Reported,
        };
        let shown = owner_projection(&child.text);
        let work = agent_doc_element_queue::strip_attempt_projection_prefix(&row.text)
            .trim()
            .to_string();
        row.text = apply_owner_projection(
            &apply_lifecycle_marker_with_blockers(&work, marker, &[]),
            shown.as_ref().or(owner),
        );
        child.text = agent_doc_element_queue::struck_work_text(&child.text).to_string();
        entries[*index] = QueueEntry::Completed(child);
        entries[parent] = QueueEntry::Prompt(row);
        item = crate::document_queue::lineage_claim_text(entries, parent);
        true
    })?;
    if found != 1 {
        return None;
    }
    Some(FoldedReconcile {
        document,
        item: item?,
    })
}

/// List indent of an entry, when it is a list row.
fn row_indent(entry: &QueueEntry) -> Option<usize> {
    match entry {
        QueueEntry::Prompt(prompt) | QueueEntry::Completed(prompt) => Some(prompt.indent),
        QueueEntry::Freeform(raw) => {
            split_list_item(raw.lines().next()?).map(|(indent, ..)| indent)
        }
        _ => None,
    }
}

/// End (exclusive) of the subtree of the row at `index`.
fn subtree_end(entries: &[QueueEntry], index: usize) -> usize {
    let Some(own) = row_indent(&entries[index]) else {
        return index + 1;
    };
    entries[index + 1..]
        .iter()
        .position(|entry| row_indent(entry).is_some_and(|indent| indent <= own))
        .map_or(entries.len(), |offset| index + 1 + offset)
}

/// List content of a row, without its marker and indent.
fn row_content(entry: &QueueEntry) -> Option<&str> {
    match entry {
        QueueEntry::Prompt(prompt) | QueueEntry::Completed(prompt) => Some(prompt.text.trim()),
        QueueEntry::Freeform(raw) => {
            split_list_item(raw.lines().next()?).map(|(_, _, content)| content.trim())
        }
        _ => None,
    }
}

/// A row the binary writes inside a response tree. Anything else is operator
/// text.
fn generated_row(entry: &QueueEntry) -> bool {
    if let QueueEntry::Freeform(raw) = entry
        && raw.trim().is_empty()
    {
        return true;
    }
    let Some(content) = row_content(entry) else {
        return false;
    };
    agent_doc_markdown_ast::overlay::canonical_response_row(content).is_some()
        || content == agent_doc_markdown_ast::reply_row::AGENT_DOC_REPLY_GLYPH
        || agent_doc_markdown_ast::overlay::is_generated_response_structure_row(content)
}

/// One top-level block beneath a copy.
enum Block {
    /// The next copy of the same sentence, at this index.
    Copy(usize),
    /// A response tree holding only rows the binary writes.
    Debris,
    /// Anything else: kept.
    Keep,
}

/// The blocks directly beneath the row at `index`, as `(start, end, kind)`.
/// `None` when the row holds more than one nested copy of `sentence`: that is
/// not a single chain, and it is left alone.
fn blocks(
    entries: &[QueueEntry],
    index: usize,
    sentence: &str,
) -> Option<Vec<(usize, usize, Block)>> {
    let end = subtree_end(entries, index);
    let mut out = Vec::new();
    let mut at = index + 1;
    let mut copies = 0;
    while at < end {
        if row_indent(&entries[at]).is_none() {
            // Blank or non-list lines between blocks belong to no row.
            let kind = if generated_row(&entries[at]) {
                Block::Debris
            } else {
                Block::Keep
            };
            out.push((at, at + 1, kind));
            at += 1;
            continue;
        }
        let block_end = subtree_end(entries, at).min(end);
        let kind = if copy_sentence(&entries[at]) == Some(sentence) {
            copies += 1;
            Block::Copy(at)
        } else if row_content(&entries[at]).is_some_and(|content| {
            agent_doc_markdown_ast::overlay::canonical_response_row(content).is_some()
        }) && entries[at..block_end].iter().all(generated_row)
        {
            Block::Debris
        } else {
            Block::Keep
        };
        out.push((at, block_end, kind));
        at = block_end;
    }
    (copies <= 1).then_some(out)
}

/// Shift a kept row left by `delta` columns.
fn outdent(entry: &QueueEntry, delta: usize) -> Option<QueueEntry> {
    match entry {
        QueueEntry::Prompt(prompt) | QueueEntry::Completed(prompt) => {
            if prompt.multiline {
                return None;
            }
            let moved = QueuePrompt {
                indent: prompt.indent.saturating_sub(delta),
                ..prompt.clone()
            };
            Some(match entry {
                QueueEntry::Prompt(_) => QueueEntry::Prompt(moved),
                _ => QueueEntry::Completed(moved),
            })
        }
        QueueEntry::Freeform(raw) => Some(QueueEntry::Freeform(
            raw.split_inclusive('\n')
                .map(|line| {
                    let spaces = line.len() - line.trim_start_matches(' ').len();
                    &line[spaces.min(delta)..]
                })
                .collect(),
        )),
        _ => None,
    }
}

/// The healed subtree of the copy at `top`, or `None` when it heads no chain
/// (no nested copy) or a kept row cannot be moved safely.
fn collapse_at(entries: &[QueueEntry], top: usize) -> Option<(usize, Vec<QueueEntry>)> {
    let sentence = copy_sentence(&entries[top])?;
    let top_indent = row_indent(&entries[top])?;
    let top_blocks = blocks(entries, top, sentence)?;
    let first_copy = top_blocks.iter().find_map(|(_, _, kind)| match kind {
        Block::Copy(index) => Some(*index),
        _ => None,
    })?;

    // Walk the chain, keeping the non-debris rows of every nested copy.
    let mut kept = Vec::new();
    let mut deepest_marked = lifecycle_marker(prompt_text(&entries[top])?).map(|_| top);
    let mut link = first_copy;
    loop {
        if lifecycle_marker(prompt_text(&entries[link])?).is_some() {
            deepest_marked = Some(link);
        }
        let delta = row_indent(&entries[link])? - top_indent;
        let mut next = None;
        for (start, end, kind) in blocks(entries, link, sentence)? {
            match kind {
                Block::Copy(index) => next = Some(index),
                Block::Debris => {}
                Block::Keep => {
                    for entry in &entries[start..end] {
                        kept.push(outdent(entry, delta)?);
                    }
                }
            }
        }
        match next {
            Some(index) => link = index,
            None => break,
        }
    }

    let mut survivor = match &entries[top] {
        QueueEntry::Prompt(prompt) => prompt.clone(),
        _ => return None,
    };
    if let Some(marked) = deepest_marked {
        let source = prompt_text(&entries[marked])?;
        let work = agent_doc_element_queue::strip_attempt_projection_prefix(&survivor.text)
            .trim()
            .to_string();
        let marker = lifecycle_marker(source)?;
        let projected =
            apply_lifecycle_marker_with_blockers(&work, marker, &blocked_marker_ids(source));
        survivor.text = apply_owner_projection(&projected, owner_projection(source).as_ref());
    }

    let top_end = subtree_end(entries, top);
    let mut healed = vec![QueueEntry::Prompt(survivor)];
    for (start, end, kind) in top_blocks {
        match kind {
            Block::Copy(_) => healed.append(&mut kept),
            _ => healed.extend_from_slice(&entries[start..end]),
        }
    }
    Some((top_end, healed))
}

fn prompt_text(entry: &QueueEntry) -> Option<&str> {
    match entry {
        QueueEntry::Prompt(prompt) => Some(&prompt.text),
        _ => None,
    }
}

/// Collapse every nested chain of one binary follow-up sentence to its
/// outermost row (`#followupchain`). Returns whether anything changed.
pub fn collapse_follow_up_chains(entries: &mut Vec<QueueEntry>) -> bool {
    let mut changed = false;
    let mut index = 0;
    while index < entries.len() {
        if let Some((end, healed)) = collapse_at(entries, index) {
            entries.splice(index..end, healed);
            changed = true;
            // The survivor heads no chain now; kept rows may head another.
            index += 1;
            continue;
        }
        index += 1;
    }
    changed
}

#[cfg(test)]
#[path = "follow_up_chain_tests.rs"]
mod tests;
