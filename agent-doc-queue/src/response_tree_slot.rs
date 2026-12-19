//! `#selfrepaircleanup`: a row's response tree sits one level below the row,
//! after the row's operator comment and child rows.
//!
//! Every writer that attaches a `**Response [#r-…]**` tree to a queue row
//! (the projection of a response, `queue consume --ack-text`'s summary tree,
//! a stopped row's explanation, a worker hand-back) renders it at the row's
//! indent plus 2 and inserts it after the row's existing descendants. The
//! bytes can still drift from that slot afterwards. Observed in a session
//! document on 2026-11-23 (anonymized in the tests): an `--ack-text` strike
//! put a summary tree under `  - ~~squash and merge~~`, a child of a column-0
//! PR row. Its editor delivery was deferred, and the retained replay that
//! later landed it merged with the operator's deletion of that row, of the
//! PR row's `%% … %%` comment and of the next PR row. The tree was left 4
//! spaces under the column-0 row (one level skipped), and the newline after
//! its `**Guidance:**` line was gone, so the following PR row was glued onto
//! it (`… Safe to delete this tree.- ### 🔒 https://…/pull/377`) and that
//! row's comment and child rows read as the first PR row's, after its
//! response.
//!
//! [`slot_response_trees`] repairs both, changing nothing but line breaks and
//! leading spaces:
//!
//! - **Glued rows** (`glued_guidance_row`). A generated `**Guidance:**`
//!   value that ends in a known indicator (`🗑️ Safe to delete this tree.`,
//!   `✅ Done.`, or the moved-action-items note) immediately followed by a
//!   list bullet (`- `, after any spaces) gets its line break back. The text
//!   after the indicator is the next line exactly as it was, its indentation
//!   included, so one inserted `\n` restores it. An operator's own Guidance,
//!   or a value whose end the binary cannot prove (`🔒 Keep: … — <row>.`),
//!   is never split.
//! - **Misplaced response trees** (`response_tree_slot`). A response tree
//!   more than one level below its parent row (its own row was deleted, or a
//!   writer put it there) moves to the end of the parent row's subtree, one
//!   level below the row, with its own lines shifted by the same amount. A
//!   response tree at the right depth that is followed by the row's
//!   `%% … %%` comment rows moves after them. Other child rows that follow a
//!   tree at the right depth stay where they are: they may be replies the
//!   operator added after the response.
//!
//! Fail closed like [`crate::child_row_renest`]: tabs, fenced code, a
//! response under generated response structure (that is
//! [`crate::queue_consume::retire_misplaced_queue_response_projections`]'s
//! case), and a tree directly after a column-0 row that may have been torn
//! off the tree above (`#e107moved`) are left alone. A second run changes
//! nothing.

use agent_doc_element::element;
use agent_doc_markdown_ast::overlay::{
    canonical_response_row, is_generated_response_structure_row,
};

use crate::child_row_renest::{
    Row, child_indent, may_be_torn_off_the_tree_above, parents, rows_of,
};
use crate::followup_moved_state::{FOLLOW_UP_LOST_GUIDANCE_NOTE, FOLLOW_UP_MOVED_GUIDANCE_NOTE};
use crate::queue_consume::{ROW_DONE_GUIDANCE, TREE_DELETE_GUIDANCE};
use crate::self_repair::{SelfRepair, SelfRepairKind};

const GUIDANCE_LEAD: &str = "- **Guidance:** ";

/// Generated Guidance endings whose last byte the binary can prove. `].`
/// ends a moved-action-items note that names its rows
/// (`#followupmovedrows`); the whole value before the split must still read
/// as generated guidance.
const PROVABLE_GUIDANCE_ENDINGS: [&str; 5] = [
    TREE_DELETE_GUIDANCE,
    ROW_DONE_GUIDANCE,
    FOLLOW_UP_MOVED_GUIDANCE_NOTE,
    FOLLOW_UP_LOST_GUIDANCE_NOTE,
    "].",
];

/// The absolute offset where a glued row starts inside the generated
/// Guidance line `line` (which starts at `line_start`), if one does.
fn glued_row_offset(line: &str, line_start: usize) -> Option<usize> {
    let text = line.trim_end_matches(['\n', '\r']);
    let trimmed = text.trim_start_matches(' ');
    let value = trimmed.strip_prefix(GUIDANCE_LEAD)?;
    let value_start = line_start + (text.len() - trimmed.len()) + GUIDANCE_LEAD.len();
    let mut best: Option<usize> = None;
    for ending in PROVABLE_GUIDANCE_ENDINGS {
        for (at, _) in value.match_indices(ending) {
            let split = at + ending.len();
            let rest = &value[split..];
            let bullet = rest.trim_start_matches(' ');
            let Some(row) = bullet.strip_prefix("- ") else {
                continue;
            };
            if row.trim().is_empty()
                || crate::response_tree_sync::generated_completed_guidance(&value[..split])
                    .is_none()
            {
                continue;
            }
            if best.is_none_or(|best| split < best) {
                best = Some(split);
            }
        }
    }
    best.map(|split| value_start + split)
}

fn split_glued_rows(body: &str, repairs: &mut Vec<SelfRepair>) -> String {
    let mut current = body.to_string();
    for _ in 0..256 {
        let rows = rows_of(&current);
        let mut found = None;
        let mut cursor = 0;
        for (row, line) in rows.iter().zip(current.split_inclusive('\n')) {
            cursor += line.len();
            if row.fenced || row.tabbed {
                continue;
            }
            if let Some(at) = glued_row_offset(line, row.start) {
                found = Some((at, cursor));
                break;
            }
        }
        let Some((at, line_end)) = found else {
            break;
        };
        let glued = current[at..line_end].trim_end_matches(['\n', '\r']);
        repairs.push(SelfRepair {
            kind: SelfRepairKind::GluedGuidanceRow,
            detail: glued
                .trim_start_matches(' ')
                .trim_start_matches("- ")
                .to_string(),
            rewritten: None,
        });
        current.insert(at, '\n');
    }
    current
}

fn is_response_row(item: &str) -> bool {
    let item = item.trim();
    item.starts_with("**Response [#r-") && item.ends_with("]**")
}

fn is_comment_row(item: &str) -> bool {
    let item = item.trim();
    (item.len() >= 4 && item.starts_with("%%") && item.ends_with("%%"))
        || agent_doc_element_queue::change_status::comment_is_title_marker(item)
}

/// One past the last line under the row at `index`: the following lines
/// indented deeper, up to the first blank or shallower-or-equal line.
fn subtree_end(rows: &[Row<'_>], index: usize) -> usize {
    let indent = rows[index].indent;
    (index + 1..rows.len())
        .find(|at| rows[*at].blank || rows[*at].indent <= indent)
        .unwrap_or(rows.len())
}

/// Keep a retained completion under its own row when a target leaves it
/// under a sibling the operator typed. The editor or merge base proves the
/// response owner and the sibling independently. Restoring the old tree slot
/// in the target lets the merge recognize an explicit deletion at that slot.
pub fn restore_retained_response_owners(target: &str, editor: &str, base: &str) -> Option<String> {
    if target == editor || !target.contains("**Response [#r-") {
        return None;
    }
    let target_bodies = agent_doc_element::component_scope::top_level_component_bodies(target)?;
    let editor_bodies = agent_doc_element::component_scope::top_level_component_bodies(editor)?;
    let base_bodies = agent_doc_element::component_scope::top_level_component_bodies(base)?;
    let mut repaired = target.to_string();
    for queue in target_bodies
        .iter()
        .rev()
        .filter(|entry| matches!(entry.component.name.as_str(), "queue" | "run" | "loop"))
    {
        let Some(source) = editor_bodies
            .iter()
            .find(|entry| entry.component == queue.component)
        else {
            continue;
        };
        let base_body = base_bodies
            .iter()
            .find(|entry| entry.component == queue.component)
            .map(|entry| &base[entry.body.clone()]);
        let editor_body = &editor[source.body.clone()];
        let original = &target[queue.body.clone()];
        let mut body = original.to_string();
        while let Some(next) = restore_response_owner(&body, editor_body, None)
            .or_else(|| restore_response_owner(&body, base_body?, Some(editor_body)))
        {
            body = next;
        }
        if body != original {
            repaired.replace_range(queue.body.clone(), &body);
        }
    }
    (repaired != target).then_some(repaired)
}

fn restore_response_owner(
    target: &str,
    editor: &str,
    deleted_from: Option<&str>,
) -> Option<String> {
    use crate::response_tree_rehome::{row_work_text, struck_inner};

    fn response_id<'a>(row: &Row<'a>) -> Option<&'a str> {
        row.item.and_then(canonical_response_row).map(|(id, _)| id)
    }

    let target_rows = rows_of(target);
    let editor_rows = rows_of(editor);
    let target_parents = parents(&target_rows);
    let editor_parents = parents(&editor_rows);
    let range_start = |rows: &[Row<'_>], index: usize, body: &str| {
        rows.get(index).map_or(body.len(), |row| row.start)
    };
    let ancestry = |rows: &[Row<'_>], parents: &[Option<usize>], mut index: usize| {
        let mut path = Vec::new();
        while let Some(parent) = parents[index] {
            path.push(rows[parent].item.map(row_work_text));
            index = parent;
        }
        path
    };

    for (response, row) in target_rows.iter().enumerate() {
        let Some((id, sibling)) = response_id(row).zip(target_parents[response]) else {
            continue;
        };
        // A base-only owner proves how to remove a stale copy after the
        // operator deleted the tree. If the editor still holds this response
        // under a different row, it governs where the response belongs.
        if deleted_from.is_some_and(|cut| cut.contains(id)) {
            continue;
        }
        let Some(sibling_text) = target_rows[sibling].item else {
            continue;
        };
        if struck_inner(sibling_text).is_some()
            || target_rows
                .iter()
                .filter(|r| response_id(r) == Some(id))
                .count()
                != 1
        {
            continue;
        }
        let mut matches = editor_rows
            .iter()
            .enumerate()
            .filter(|(_, r)| response_id(r) == Some(id));
        let Some((editor_response, editor_row)) = matches.next() else {
            continue;
        };
        let Some(owner) = editor_parents[editor_response] else {
            continue;
        };
        let Some(owner_text) = editor_rows[owner].item else {
            continue;
        };
        let sibling_work = row_work_text(sibling_text);
        let owner_work = row_work_text(owner_text);
        if matches.next().is_some()
            || owner_work == sibling_work
            || struck_inner(owner_text).is_none()
            || editor_rows[owner].indent != target_rows[sibling].indent
            || editor_rows[owner].marker != target_rows[sibling].marker
            || editor_row.indent != row.indent
            || ancestry(&editor_rows, &editor_parents, owner)
                != ancestry(&target_rows, &target_parents, sibling)
        {
            continue;
        }
        // The editor independently places this authored sibling after the
        // owner's subtree. A shared response id alone proves no move.
        let next_sibling = subtree_end(&editor_rows, owner);
        if !editor_rows.get(next_sibling).is_some_and(|candidate| {
            editor_parents[next_sibling] == editor_parents[owner]
                && candidate.indent == editor_rows[owner].indent
                && candidate
                    .item
                    .is_some_and(|item| row_work_text(item) == sibling_work)
        }) {
            continue;
        }
        let end = subtree_end(&target_rows, response);
        if target_rows[sibling..end]
            .iter()
            .any(|row| row.tabbed || row.fenced)
            || target_rows.get(end).is_some_and(|row| row.blank)
                && target_rows[end..]
                    .iter()
                    .find(|row| !row.blank)
                    .is_some_and(|child| child.indent > row.indent)
        {
            continue;
        }
        let mut current_owners = target_rows.iter().enumerate().filter(|(index, candidate)| {
            target_parents[*index] == target_parents[sibling]
                && candidate.indent == target_rows[sibling].indent
                && candidate
                    .item
                    .is_some_and(|item| row_work_text(item) == owner_work)
        });
        let reinstate_owner = match current_owners.next() {
            None => true,
            // If the original row survives, the repair only moves the response
            // before its new sibling when this is still the original tree slot.
            Some((index, current_owner))
                if current_owners.next().is_none()
                    && subtree_end(&target_rows, index) == sibling
                    && current_owner.item == Some(owner_text) =>
            {
                false
            }
            _ => continue,
        };
        let dest = target_rows[sibling].start;
        let from = row.start;
        let to = range_start(&target_rows, end, target);
        let mut repaired = target[..dest].to_string();
        if reinstate_owner {
            let owner_start = editor_rows[owner].start;
            repaired.push_str(&editor[owner_start..range_start(&editor_rows, owner + 1, editor)]);
        }
        repaired.push_str(&target[from..to]);
        if !repaired.ends_with('\n') {
            repaired.push('\n');
        }
        repaired.push_str(&target[dest..from]);
        repaired.push_str(&target[to..]);
        return Some(repaired);
    }
    None
}

/// One planned move: the response tree `[from, to)` goes before line `dest`,
/// each of its lines losing `cut` leading spaces.
struct Move {
    from: usize,
    to: usize,
    dest: usize,
    cut: usize,
}

fn plan_move(rows: &[Row<'_>], parents: &[Option<usize>], index: usize) -> Option<Move> {
    let row = &rows[index];
    if row.fenced || row.tabbed || !row.item.is_some_and(is_response_row) {
        return None;
    }
    let parent = parents[index]?;
    if rows[parent]
        .item
        .is_some_and(is_generated_response_structure_row)
    {
        return None;
    }
    let target = child_indent(rows, parents, parent);
    let to = subtree_end(rows, index);
    // A blank line inside the tree hides where it ends.
    if rows[to..]
        .iter()
        .find(|line| !line.blank)
        .is_some_and(|line| rows.get(to).is_some_and(|at| at.blank) && line.indent > row.indent)
    {
        return None;
    }
    let parent_end = subtree_end(rows, parent);
    if rows[parent..parent_end]
        .iter()
        .any(|line| line.tabbed || line.fenced)
    {
        return None;
    }
    if row.indent > target {
        if may_be_torn_off_the_tree_above(rows, parent, index) {
            return None;
        }
        return Some(Move {
            from: index,
            to,
            dest: parent_end,
            cut: row.indent - target,
        });
    }
    if row.indent != target {
        return None;
    }
    let mut dest = to;
    while dest < parent_end
        && rows[dest].indent == target
        && rows[dest].item.is_some_and(is_comment_row)
        && subtree_end(rows, dest) == dest + 1
    {
        dest += 1;
    }
    (dest > to).then_some(Move {
        from: index,
        to,
        dest,
        cut: 0,
    })
}

fn slot_in_body(body: &str, repairs: &mut Vec<SelfRepair>) -> String {
    let mut current = split_glued_rows(body, repairs);
    // One tree per pass keeps every offset valid; a moved tree lands in its
    // slot, so it is never planned again.
    for _ in 0..256 {
        let rows = rows_of(&current);
        let parents = parents(&rows);
        let Some(step) = (0..rows.len()).find_map(|index| plan_move(&rows, &parents, index)) else {
            break;
        };
        let offset = |line: usize| rows.get(line).map_or(current.len(), |row| row.start);
        let mut tree = String::new();
        for line in current[offset(step.from)..offset(step.to)].split_inclusive('\n') {
            let lead = line.len() - line.trim_start_matches(' ').len();
            tree.push_str(&line[step.cut.min(lead)..]);
        }
        let mut between = current[offset(step.to)..offset(step.dest)].to_string();
        if !between.is_empty() && !between.ends_with('\n') {
            between.push('\n');
            if tree.ends_with('\n') {
                tree.pop();
            }
        }
        repairs.push(SelfRepair {
            kind: SelfRepairKind::ResponseTreeSlot,
            detail: rows[step.from].item.unwrap_or_default().to_string(),
            rewritten: None,
        });
        let mut out = String::with_capacity(current.len());
        out.push_str(&current[..offset(step.from)]);
        out.push_str(&between);
        out.push_str(&tree);
        out.push_str(&current[offset(step.dest)..]);
        current = out;
    }
    current
}

/// Put every queue row's response tree in its slot: one level below the row,
/// after the row's comment and child rows, restoring a row glued onto its
/// generated `**Guidance:**` line first (see the module docs). A second run
/// changes nothing.
pub fn slot_response_trees(document: &str) -> (String, Vec<SelfRepair>) {
    if !document.contains("**Response [#r-") {
        return (document.to_string(), Vec::new());
    }
    let Ok(components) = element::parse(document) else {
        return (document.to_string(), Vec::new());
    };
    let mut repairs = Vec::new();
    let mut edits = Vec::new();
    for queue in components
        .iter()
        .filter(|component| component.name == "queue")
    {
        let body = queue.content(document);
        let repaired = slot_in_body(body, &mut repairs);
        if repaired != body {
            edits.push((queue.open_end, queue.close_start, repaired));
        }
    }
    let mut out = document.to_string();
    for (start, end, body) in edits.into_iter().rev() {
        out.replace_range(start..end, &body);
    }
    (out, repairs)
}

#[cfg(test)]
#[path = "response_tree_slot_tests.rs"]
mod tests;
