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

use crate::document_queue::{QueueEntry, QueuePrompt, split_list_item};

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
