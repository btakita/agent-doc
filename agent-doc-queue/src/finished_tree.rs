//! `#treefinish`: a finished queue tree is struck from the root down, and
//! its root says whether it may be deleted.
//!
//! A struck row's response used to read the tree around it and say, in one
//! long sentence, which part of it could go ("This row is done, but its root
//! item … is still open: 2 rows in its tree are open, first …. Safe to delete
//! this completed row …; keep the rest of the tree."). A finished tree was
//! struck only sometimes: the runtime projection closes a plain group parent
//! once every leaf is struck, but a root with work of its own, or a tree
//! whose last open rows were delegated to top-level follow-up rows, stayed
//! live, and its sub-rows never were struck.
//!
//! There is now one rule. A top-level row's tree is **finished** when no row
//! in it holds work ([`crate::queue_tree::row_holds_tree_open`]):
//!
//! - every row is struck, or only a label (a plain group parent), or
//!   resolved: a nested follow-up row whose action item a top-level row
//!   elsewhere in the queue carries (delegated), or an operator follow-up row
//!   asking to clean up an agent-doc artifact that self-repair already
//!   removed, or a row whose Remaining entry carries the operator's struck,
//!   finished answer (`#answeredentry`) ([`crate::queue_tree::RowResolution`]);
//! - no row's own response says work remains (its `**State:**` is
//!   `Complete.`). A response's action items are resolved by the rules of
//!   [`crate::response_remaining`], where an item whose follow-up row lives
//!   in another top-level tree counts as delegated.
//!
//! [`strike_finished_trees`] strikes the root and every unstruck descendant
//! row of each finished tree, on every sync (preflight and `queue sync`).
//! The strike is the canonical one (`~~…~~` around the row's work text; the
//! binary-owned `🙋` projection prefix is dropped), so operator text is kept
//! byte-for-byte. It never strikes:
//!
//! - a tree with any row that holds work, an operator row that is still
//!   open included;
//! - a tree holding a Waiting-on-you item or packet rows;
//! - a row a live worker claims (`is_claimed`), or a row whose tracked id is
//!   still open (its strike would read as that item's completion), and then
//!   none of its tree;
//! - the top-level row of a `keep` queue (`#keepunstrike`) that is not an
//!   operator gate ([`crate::gate_reply::is_gate_shaped`]) and not a settled
//!   third-party wait (`#taskcomplete`), or anything in a
//!   `loop` queue, whose pass roster owns its strikes.
//!
//! An operator gate its own struck reply answered (`#gatereplyclose`,
//! [`crate::gate_reply`]) is finished on its own: nested under a row that is
//! still open, such as a pull-request heading that holds its follow-ups, the
//! gate row is struck without its parent.
//!
//! A struck tree is finished and fully struck, so a second pass changes
//! nothing.

use std::collections::HashMap;

use crate::queue_tree::{QueueNodeState, QueueTree, QueueTreeOptions, RowResolution};

/// Whether the tree rooted at top-level node `top` of an unfiltered
/// [`crate::queue_tree::queue_tree`] is finished (see the module docs).
pub fn tree_finished(tree: &QueueTree, top: usize) -> bool {
    let Some(root) = tree.nodes.get(top) else {
        return false;
    };
    if root.depth != 0 || root.state == QueueNodeState::Group {
        return false;
    }
    crate::queue_tree::tree_indexes(tree, top).all(|index| {
        let node = &tree.nodes[index];
        !node.waiting_item
            && !matches!(
                node.state,
                QueueNodeState::Group
                    | QueueNodeState::Reply
                    | QueueNodeState::Choice
                    | QueueNodeState::FollowUp
            )
            && !crate::queue_tree::row_holds_tree_open(tree, index)
    })
}

/// Strike every finished tree from the root down (see the module docs).
/// `is_claimed(row_text)` says whether a live worker claims the row.
/// Returns the document and how many trees were struck, or `None` when no
/// finished tree has an unstruck row.
pub fn strike_finished_trees(
    document: &str,
    is_claimed: &dyn Fn(&str) -> bool,
) -> Option<(String, usize)> {
    let tree = crate::queue_tree::queue_tree(document, &QueueTreeOptions::default()).ok()?;
    if !tree.nodes.iter().any(|node| !node.closed) {
        return None;
    }
    let policies = crate::tree_indicator::queue_policies(document);
    // The shared per-revision items (`#incrementalreconcile`); node keys are
    // read from the whole-document overlay only once a tree is struck.
    let items = crate::derived_memo::queue_items(document)?;
    let mut by_line: HashMap<usize, Vec<(usize, &agent_doc_markdown_ast::overlay::Item)>> =
        HashMap::new();
    let lines = crate::queue_tree::LineIndex::new(document);
    for (index, item) in items.iter().enumerate() {
        by_line
            .entry(lines.line_of(item.start_byte))
            .or_default()
            .push((index, item));
    }
    // A row whose tracked id is still open (`agent:todo`, backlog, icebox,
    // pending) is not struck: its strike would read as the item's completion
    // (`#todolink`).
    let mut open_ids: Option<std::collections::HashSet<String>> = None;
    let mut tracked_open = |text: &str| {
        let work = agent_doc_element_queue::strip_attempt_projection_prefix(
            text.trim().trim_start_matches("### "),
        );
        let Some(id) = crate::linked_todo_queue::linked_queue_todo_id(work) else {
            return false;
        };
        open_ids
            .get_or_insert_with(|| {
                agent_doc_element::todo::open_todo_ids(document)
                    .into_iter()
                    .map(|id| id.to_ascii_lowercase())
                    .chain(crate::queue_continuation::active_tracked_ids(document))
                    .collect()
            })
            .contains(&id.to_ascii_lowercase())
    };
    // Each strike unit: the live rows of one finished top-level tree, or of
    // one answered operator gate nested under a tree that is still open.
    let mut units: Vec<Vec<usize>> = Vec::new();
    let mut finished_tops = Vec::new();
    for top in 0..tree.nodes.len() {
        if tree.nodes[top].depth != 0 || !tree_finished(&tree, top) {
            continue;
        }
        let (looping, keep_root) = policies
            .get(&tree.nodes[top].queue)
            .copied()
            .unwrap_or_default();
        if looping {
            continue;
        }
        finished_tops.push(top);
        // `#gatereplyclose`: an operator gate is an ask, not the container a
        // `keep` queue leaves in place. `#taskcomplete`: a settled third-party
        // wait is an ask too, so a `keep` queue does not leave it unstruck.
        let settled_third_party =
            tree.nodes[top].resolution == Some(RowResolution::ThirdPartySettled);
        let keep_top = keep_root
            && !crate::gate_reply::is_gate_shaped(&tree.nodes[top])
            && !settled_third_party;
        units.push(
            crate::queue_tree::tree_indexes(&tree, top)
                .filter(|&index| !tree.nodes[index].closed && !(keep_top && index == top))
                .collect(),
        );
    }
    // `#gatereplyclose`: an answered gate nested under a row that is still
    // open (a pull-request heading holding its follow-ups) is struck on its
    // own; every row under it is already struck.
    for index in 0..tree.nodes.len() {
        let node = &tree.nodes[index];
        // `#taskcomplete`: a settled third-party wait nested under a tree that
        // is still open is struck on its own, the same way an answered gate is.
        if node.depth == 0
            || node.closed
            || !matches!(
                node.resolution,
                Some(RowResolution::GateAnswered | RowResolution::ThirdPartySettled)
            )
            // A settled classification must not outrank the wait's own open
            // response. The top-level path already refuses that tree.
            || (node.response_open
                && node.resolution == Some(RowResolution::ThirdPartySettled))
            || policies
                .get(&node.queue)
                .is_some_and(|(looping, _)| *looping)
            || finished_tops
                .iter()
                .any(|&top| crate::queue_tree::tree_indexes(&tree, top).contains(&index))
        {
            continue;
        }
        units.push(
            crate::queue_tree::tree_indexes(&tree, index)
                .filter(|&row| !tree.nodes[row].closed)
                .collect(),
        );
    }
    let mut keys: Vec<usize> = Vec::new();
    let mut trees = 0;
    for targets in units {
        if targets.is_empty() {
            continue;
        }
        let mut tree_keys = Vec::new();
        let mut safe = true;
        for index in targets {
            // Exactly one live item on the row's line, or the tree is left
            // alone: a strike never guesses which row it means.
            let live = by_line
                .get(&tree.nodes[index].line)
                .map(|items| {
                    items
                        .iter()
                        .filter(|(_, item)| !item.struck)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            match live.as_slice() {
                [(index, item)] if !is_claimed(&item.text) && !tracked_open(&item.text) => {
                    tree_keys.push(*index)
                }
                _ => {
                    safe = false;
                    break;
                }
            }
        }
        if safe {
            keys.extend(tree_keys);
            trees += 1;
        }
    }
    if keys.is_empty() {
        return None;
    }
    // The node key of each struck item: the whole-document overlay holds the
    // same items in the same order, each with its key.
    let nodes = agent_doc_markdown_ast::mutations::item_nodes_all(document, "queue")
        .ok()
        .filter(|nodes| {
            nodes.len() == items.len()
                && keys
                    .iter()
                    .all(|&index| nodes.get(index).map(|node| &node.item) == items.get(index))
        });
    let Some(nodes) = nodes else {
        // Only the component layer can disagree with the overlay: answer
        // from the whole-document derivation instead.
        return crate::derived_memo::in_component_scope()
            .then(|| {
                crate::derived_memo::outside_component_scope(|| {
                    strike_finished_trees(document, is_claimed)
                })
            })
            .flatten();
    };
    let keys = keys
        .into_iter()
        .map(|index| nodes[index].node_key.clone())
        .collect::<Vec<_>>();
    let refs = keys.iter().map(String::as_str).collect::<Vec<_>>();
    let struck =
        agent_doc_markdown_ast::mutations::consume_nodes_all(document, "queue", &refs).ok()?;
    (struck != document).then_some((struck, trees))
}

#[cfg(test)]
#[path = "finished_tree_tests.rs"]
mod tests;
