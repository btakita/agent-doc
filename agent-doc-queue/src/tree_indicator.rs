//! `#treetopglyph`: the row where the operator can cut a queue tree carries
//! the glyph, not only its response's Guidance.
//!
//! `#treefinish` put one keep/delete indicator in a struck root's
//! `**Guidance:**` line (`🗑️ Safe to delete this tree.`), several lines below
//! the row it is about. The operator asked for the glyph on the row itself:
//!
//! ```text
//! - ### 🙋 🔒 follow up …: operator: approve the release. [operator-verify] [#q-…]
//!   - ~~🗑️ agent: check CI run 45085206369 … [#q-…]~~
//!     - **Response [#r-…]**
//!   - 🚧 [#subagent:x#1] agent: publish the plugin [#q-…]
//! - ### ~~🗑️ Fix the parser. ⟦published⟧~~
//!   - **Response [#r-…]**
//! ```
//!
//! # Rules
//!
//! A subtree is **deletable** when every row in it, its top row included, is
//! struck and none still holds work for the tree's indicator
//! ([`crate::queue_tree::row_holds_tree_open`]: a struck waiting head whose
//! Todo is open, or a row whose own response says work remains), and none is a
//! waiting item or a row inside a waiting packet.
//!
//! - **🗑️** goes on the top-most row of each deletable subtree: the
//!   top-level row when its whole tree is deletable, otherwise every
//!   deletable subtree whose parent is not. A live top-level row whose own
//!   response says `**State:** Complete.` and `🗑️ Safe to delete this tree.`,
//!   and whose nested rows hold nothing open, carries it too (`🙋 🗑️ …`):
//!   the guidance already said the tree could go, and the heading was the
//!   only place the marker was missing. That guidance is the trigger even
//!   when a finished child is its own 🗑️ subtree. A lock stays only while
//!   open work remains, so the heading shows 🗑️ instead of 🔒.
//! - **🔒** goes on the top-level row of a tree that is not deletable but
//!   holds at least one 🗑️ subtree: keep this row, cut at the 🗑️ rows. A
//!   keep queue's (`#keepunstrike`) top-level row is kept that way, unless it
//!   is an operator gate ([`crate::gate_reply::is_gate_shaped`]), a struck
//!   agent verification follow-up, or a moot anchor. A moot anchor is a live
//!   heading whose work text is only `[#id]` (not a generated `[#q-…]`) and
//!   whose every nested row is safe to delete. It carries 🗑️, including in
//!   a keep queue, because 🔒 would lock a shell with nothing left under it.
//!   The same replacement applies when the heading's own guidance says the
//!   tree is safe to delete and nothing nested is open: the finished cut is
//!   not open work, so the heading shows 🗑️.
//! - A pull-request heading with a direct merged status and no open work
//!   on or under the heading also carries 🗑️, including in a keep queue.
//! - Nothing else carries a glyph, so a stale one is removed and a glyph
//!   flips as the tree changes. A loop queue, whose pass roster owns its
//!   strikes, and the binary-owned Waiting-on-you root's tree carry none.
//!
//! # Placement
//!
//! On a struck row the glyph is the first token inside the strike
//! (`~~🗑️ text~~`), so every struck-row parser still sees `~~…~~`. On a live
//! row it ends the attempt projection prefix (`🙋 🔒 text`,
//! `🚧 [#subagent:x#1] 🔒 text`). Either way it is projection: every parser
//! strips it with the rest of the prefix
//! ([`agent_doc_element_queue::tree_indicator_token`]), so a row's identity,
//! claim key, ack-text match, merge key and dedupe key never include it.
//!
//! Only the glyph is ever rewritten, and only when the row does not already
//! carry exactly the one it should, so a second pass is a no-op.

use std::collections::HashMap;

use agent_doc_element_queue::{
    TreeIndicator, prefix_without_tree_indicators, split_leading_tree_indicators,
    strip_attempt_projection_prefix,
};

use crate::queue_tree::{QueueNodeState, QueueTree, QueueTreeOptions, queue_tree};

/// `(loop queue, keeps its top-level row unstruck)` per queue id.
pub(crate) fn queue_policies(document: &str) -> HashMap<String, (bool, bool)> {
    let mut policies: HashMap<String, (bool, bool)> = HashMap::new();
    let Ok(components) = agent_doc_element::element::parse(document) else {
        return policies;
    };
    for component in components
        .into_iter()
        .filter(|component| component.name == "queue")
    {
        let queue = component
            .attrs
            .get("id")
            .cloned()
            .unwrap_or_else(|| component.name.clone());
        let looping = component
            .attrs
            .contains_key(crate::queue_schedule::QUEUE_LOOP_ATTR);
        let keep_root = crate::queue_schedule::queue_keeps_top_level_unstruck(&component.attrs);
        let policy = policies.entry(queue).or_insert((false, false));
        policy.0 |= looping;
        policy.1 |= keep_root;
    }
    policies
}

/// Whether the row at `index`, as a row, may be deleted with its subtree.
fn row_deletable(tree: &QueueTree, index: usize) -> bool {
    let node = &tree.nodes[index];
    node.closed
        && !node.waiting_item
        && !matches!(
            node.state,
            QueueNodeState::Group
                | QueueNodeState::Reply
                | QueueNodeState::Choice
                | QueueNodeState::FollowUp
        )
        && !crate::queue_tree::row_holds_tree_open(tree, index)
}

/// The glyph every node of an unfiltered tree should carry (see the module
/// docs), by node index.
pub fn desired_tree_indicators(
    document: &str,
    tree: &QueueTree,
    policies: &HashMap<String, (bool, bool)>,
) -> Vec<Option<TreeIndicator>> {
    let lines = document.lines().collect::<Vec<_>>();
    let nodes = &tree.nodes;
    let rows = (0..nodes.len())
        .map(|index| row_deletable(tree, index))
        .collect::<Vec<_>>();
    let subtree_deletable =
        |index: usize| crate::queue_tree::tree_indexes(tree, index).all(|i| rows[i]);
    let mut desired = vec![None; nodes.len()];
    for top in 0..nodes.len() {
        let root = &nodes[top];
        if root.depth != 0 || root.state == QueueNodeState::Group {
            continue;
        }
        let (looping, keep_root) = policies.get(&root.queue).copied().unwrap_or_default();
        if looping {
            continue;
        }
        // Operator gates and struck verification follow-ups can be cut even
        // in a keep queue.
        // A closed third-party wait (`#thirdpartynext`) is an ask too.
        let removable_gate = crate::gate_reply::is_gate_shaped(root)
            || (root.closed
                && (crate::gate_reply::is_agent_verification_followup(root)
                    || crate::gate_reply::third_party_wait_waiter(root).is_some()));
        let keep_top = keep_root && !removable_gate;
        if !keep_top && subtree_deletable(top) {
            desired[top] = Some(TreeIndicator::Delete);
            continue;
        }
        // A live `[#id]` heading is not itself deletable (it is unstruck, and
        // a keep queue leaves it that way). When every row under it is safe
        // to delete, the heading is the shell of finished work: 🗑️, not 🔒.
        if moot_anchor_shell(tree, top, &rows) {
            desired[top] = Some(TreeIndicator::Delete);
            continue;
        }
        if merged_pull_shell(&lines, tree, top) {
            desired[top] = Some(TreeIndicator::Delete);
            continue;
        }
        // Before assigning any nested cuts, prefer a whole-tree marker
        // when the heading and its descendants have no current work.
        // Preserve the old precedence for an existing cut under a live
        // seen or waiting heading or a bare pull-request heading.
        let nested = crate::queue_tree::nested_indexes(nodes, top);
        let standalone_guidance_applies = match root.state {
            QueueNodeState::Open => nested.is_empty(),
            QueueNodeState::Seen | QueueNodeState::WaitingOnYou => true,
            _ => false,
        };
        let preserves_nested_cut = || {
            (matches!(
                root.state,
                QueueNodeState::Seen | QueueNodeState::WaitingOnYou
            ) || crate::document_queue::is_bare_pull_request_url(&root.full_text))
                && nested.clone().any(subtree_deletable)
        };
        if !root.closed
            && !root.waiting_item
            && live_row_says_tree_delete(&lines, tree, top)
            && (!crate::queue_tree::row_holds_tree_open(tree, top) || standalone_guidance_applies)
            && !preserves_nested_cut()
            && nested
                .clone()
                .all(|index| !crate::queue_tree::row_holds_tree_open(tree, index))
        {
            desired[top] = Some(TreeIndicator::Delete);
            continue;
        }
        let tree_end = nested.end;
        let mut index = top + 1;
        let mut cut = false;
        while index < tree_end {
            if subtree_deletable(index) {
                desired[index] = Some(TreeIndicator::Delete);
                cut = true;
                index = crate::queue_tree::tree_indexes(tree, index).end;
            } else {
                index += 1;
            }
        }
        if cut {
            desired[top] = Some(TreeIndicator::Keep);
        }
    }
    desired
}

/// Whether the live row at `index` says, in its own response, that its tree
/// is safe to delete: `**State:** Complete.` and guidance that is the delete
/// sentence ([`crate::queue_consume::TREE_DELETE_GUIDANCE`]) itself.
///
/// A response tally that ends in that sentence (`✅ N/N done. 🗑️ Safe to
/// delete this tree.`) does not count. That tally can sit on a row a claim
/// or an open tracked item still holds live; only the bare tree indicator
/// means the heading should carry 🗑️.
fn live_row_says_tree_delete(lines: &[&str], tree: &QueueTree, index: usize) -> bool {
    let Some((state, guidance)) = own_state_and_guidance(lines, tree, index) else {
        return false;
    };
    state == crate::queue_consume::RESPONSE_STATE_COMPLETE && guidance_says_tree_delete(guidance)
}

/// A live heading whose text is only `[#id]` and whose nested rows are all
/// safe to delete. The id is operator-authored work, not a generated
/// `[#q-…]` correlation.
fn moot_anchor_shell(tree: &QueueTree, top: usize, deletable: &[bool]) -> bool {
    let root = &tree.nodes[top];
    if root.closed || root.waiting_item || !anchor_only_heading(&root.full_text) {
        return false;
    }
    if crate::queue_tree::row_holds_tree_open(tree, top) {
        return false;
    }
    let mut nested = crate::queue_tree::nested_indexes(&tree.nodes, top);
    nested.start < nested.end && nested.all(|index| deletable[index])
}

/// A pull-request heading whose direct child is `%% merged %%` and whose
/// root and nested rows hold no open work. The status comment is not itself a queue
/// row, so it is read from the lines under the heading.
fn merged_pull_shell(lines: &[&str], tree: &QueueTree, top: usize) -> bool {
    let root = &tree.nodes[top];
    if root.waiting_item
        || root.response_open
        || !matches!(root.state, QueueNodeState::Open | QueueNodeState::Done)
        || !crate::document_queue::bare_github_artifact_url(&root.full_text)
            .is_some_and(|url| url.rsplit('/').nth(1) == Some("pull"))
    {
        return false;
    }

    let mut nested = crate::queue_tree::nested_indexes(&tree.nodes, top);
    // A plain URL can be the shell even when it has no prompt children.
    // With children, the normal open-work check also catches a hidden 📥.
    if !nested.is_empty() && crate::queue_tree::row_holds_tree_open(tree, top) {
        return false;
    }
    nested.all(|index| !crate::queue_tree::row_holds_tree_open(tree, index))
        && direct_child_is_merged(lines, root.line, root.end_line)
}

/// Whether an unambiguous direct child status marks this pull merged.
fn direct_child_is_merged(lines: &[&str], line: usize, end_line: usize) -> bool {
    use agent_doc_element_queue::change_status::ChangeStatus;

    let Some(subtree) = lines.get(line.saturating_sub(1)..end_line) else {
        return false;
    };
    let subtree = subtree.join("\n");
    let Ok(entries) = crate::document_queue::parse_spans(&subtree) else {
        return false;
    };
    let literal = std::cell::OnceCell::new();
    let child_indent = entries
        .iter()
        .skip(1)
        .filter_map(|(entry, _)| crate::waiting_packet::entry_list_indent(entry))
        .min();
    let mut merged = false;
    for (entry, span) in entries.iter().skip(1) {
        if crate::waiting_packet::entry_list_indent(entry) != child_indent {
            continue;
        }
        let crate::document_queue::QueueEntry::Freeform(raw) = entry else {
            continue;
        };
        let Some(status) = list_body(raw).and_then(ChangeStatus::parse_comment) else {
            continue;
        };
        // The queue parser masks its own evidence blocks. Markdown literal
        // ranges also cover examples inside longer fences and HTML blocks.
        let marker = span.start + indent_of(raw);
        if literal
            .get_or_init(|| agent_doc_element::element::find_markdown_literal_ranges(&subtree))
            .iter()
            .any(|&(start, end)| (start..end).contains(&marker))
        {
            continue;
        }
        if status != ChangeStatus::Merged {
            return false;
        }
        merged = true;
    }
    merged
}

/// `### [#id]` or `[#id]`, with nothing after the id.
fn anchor_only_heading(text: &str) -> bool {
    let text = text.trim();
    let text = text
        .strip_prefix("###")
        .map(str::trim_start)
        .unwrap_or(text);
    let Some(rest) = text.strip_prefix("[#") else {
        return false;
    };
    let Some((id, tail)) = rest.split_once(']') else {
        return false;
    };
    !id.is_empty()
        && !id.to_ascii_lowercase().starts_with("q-")
        && id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
        && tail.trim().is_empty()
}

fn guidance_says_tree_delete(value: &str) -> bool {
    let delete = crate::queue_consume::TREE_DELETE_GUIDANCE;
    let value = value.trim();
    // The sentence itself, plus a note or a torn tail glued after it.
    value == delete
        || value
            .strip_prefix(delete)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(|ch: char| ch.is_whitespace()))
}

/// The row's own `**State:**` and `**Guidance:**` values: direct children, or
/// the children of its direct `**Response [#r-…]**` row.
fn own_state_and_guidance<'a>(
    lines: &[&'a str],
    tree: &QueueTree,
    index: usize,
) -> Option<(&'a str, &'a str)> {
    let node = tree.nodes.get(index)?;
    let row = lines.get(node.line.saturating_sub(1))?;
    let row_indent = indent_of(row);
    let last = node.end_line.max(node.line).min(lines.len());
    let mut child_indent = None;
    let mut state = None;
    let mut guidance = None;
    let mut response_at = None;
    for (offset, line) in lines.iter().enumerate().take(last).skip(node.line) {
        if line.trim().is_empty() {
            continue;
        }
        let indent = indent_of(line);
        if indent <= row_indent {
            break;
        }
        let child = *child_indent.get_or_insert(indent);
        if indent != child {
            continue;
        }
        let Some(body) = list_body(line) else {
            continue;
        };
        if let Some(value) = body.strip_prefix("**State:** ") {
            state = Some(value.trim());
        } else if let Some(value) = body.strip_prefix("**Guidance:** ") {
            guidance = Some(value.trim());
        } else if body.starts_with("**Response [#r-") {
            response_at = Some(offset);
        }
    }
    if let (Some(state), Some(guidance)) = (state, guidance) {
        return Some((state, guidance));
    }
    let response_at = response_at?;
    let response_indent = indent_of(lines[response_at]);
    let mut detail_indent = None;
    for line in lines.iter().take(last).skip(response_at + 1) {
        if line.trim().is_empty() {
            continue;
        }
        let indent = indent_of(line);
        if indent <= response_indent {
            break;
        }
        let detail = *detail_indent.get_or_insert(indent);
        if indent != detail {
            continue;
        }
        let Some(body) = list_body(line) else {
            continue;
        };
        if let Some(value) = body.strip_prefix("**State:** ") {
            state = Some(value.trim());
        } else if let Some(value) = body.strip_prefix("**Guidance:** ") {
            guidance = Some(value.trim());
        }
    }
    Some((state?, guidance?))
}

fn indent_of(line: &str) -> usize {
    line.len() - line.trim_start_matches([' ', '\t']).len()
}

fn list_body(line: &str) -> Option<&str> {
    let trimmed = line.trim_start_matches([' ', '\t']);
    ["- ", "* ", "+ "]
        .iter()
        .find_map(|marker| trimmed.strip_prefix(marker))
}

/// `line` (one queue row's first line, without its line ending) carrying
/// exactly `indicator` (none when `None`), or `None` when it already does or
/// is not a list row this pass may edit.
pub fn line_with_tree_indicator(line: &str, indicator: Option<TreeIndicator>) -> Option<String> {
    let indent = line.len() - line.trim_start().len();
    let after_indent = &line[indent..];
    // `#orderedsteps`: a numbered step carries its glyph after the number.
    let marker_len = ["- ", "* ", "+ "]
        .into_iter()
        .find(|marker| after_indent.starts_with(marker))
        .map(str::len)
        .or_else(|| {
            agent_doc_element_queue::ordered_list_marker_len(after_indent).map(|len| len + 1)
        })?;
    let body_start = indent + marker_len;
    let body = &line[body_start..];
    let heading = body
        .strip_prefix("###")
        .filter(|rest| rest.starts_with(char::is_whitespace))
        .map_or(0, |rest| body.len() - rest.trim_start().len());
    let lead = &line[..body_start + heading];
    let text = &body[heading..];
    let want = indicator.into_iter().collect::<Vec<_>>();
    if let Some(inner) = text.strip_prefix("~~") {
        // A struck row: the glyph is the first token inside the strike.
        let (present, rest) = split_leading_tree_indicators(inner);
        if present == want {
            return None;
        }
        // A column-0 legacy `~~### …~~` row stays untouched so
        // `normalize_top_level_navigation_headings` can move `###` in front
        // of the strike. A nested row is never healed that way, and a
        // `### ~~…~~` body would parse as live, so the glyph stays the first
        // token inside `~~` (`~~🗑️ ### …~~`). A strike with nothing left
        // inside, a doubled strike, or an older strike that still holds
        // lifecycle projection (`~~🚧 x~~`, which preflight normalizes
        // first) is never edited.
        let legacy_column_zero_heading = indent == 0 && rest.starts_with("###");
        if rest.is_empty()
            || rest.starts_with("~~")
            || legacy_column_zero_heading
            || strip_attempt_projection_prefix(rest).len() != rest.len()
        {
            return None;
        }
        let mut rendered = String::with_capacity(line.len() + 8);
        rendered.push_str(lead);
        rendered.push_str("~~");
        if let Some(indicator) = indicator {
            rendered.push_str(indicator.glyph());
            rendered.push(' ');
        }
        rendered.push_str(rest.trim_start());
        return (rendered != line).then_some(rendered);
    }
    let work = strip_attempt_projection_prefix(text);
    // A row struck some other way (`~text~`, a projection prefix outside the
    // strike) is never edited: a glyph in front would hide its strike.
    if work.trim().is_empty() || work.starts_with('~') {
        return None;
    }
    // Live and struck rows use the same glyph the tree asked for. A live
    // row's 🗑️ sits in the projection prefix (`🙋 🗑️ text`), the same slot
    // as 🔒; dropping it here is what left a row whose guidance said the
    // tree was safe to delete without `- ### 🙋 🗑️ [#q-…]`.
    let (prefix, present) = prefix_without_tree_indicators(&text[..text.len() - work.len()]);
    if present == want {
        return None;
    }
    // The glyph goes before a trailing open-work count token an earlier
    // binary rendered (`#looseends`), until preflight clears it
    // (`#looseends`): `🙋 🔒 (1 decision, 1 running) text`.
    let prefix = prefix.trim();
    let (before, count) = split_trailing_open_count(prefix);
    let mut rendered = String::with_capacity(line.len() + 8);
    rendered.push_str(lead);
    for part in [
        Some(before.trim_end()),
        indicator.map(TreeIndicator::glyph),
        count,
    ] {
        if let Some(part) = part.filter(|part| !part.is_empty()) {
            rendered.push_str(part);
            rendered.push(' ');
        }
    }
    rendered.push_str(work);
    (rendered != line).then_some(rendered)
}

/// `prefix` split before its trailing retired open-work count token, when
/// it ends with one (`🙋 (1 decision)` → `("🙋 ", Some("(1 decision)"))`).
fn split_trailing_open_count(prefix: &str) -> (&str, Option<&str>) {
    prefix
        .rfind('(')
        .filter(|&at| {
            agent_doc_element_queue::strip_open_count_token(&prefix[at..])
                .is_some_and(|after| after.trim().is_empty())
        })
        .map_or((prefix, None), |at| (&prefix[..at], Some(&prefix[at..])))
}

/// Re-render every queue row's tree glyph from the current queue tree (see
/// the module docs). Returns the document and how many rows changed, or
/// `None` when every row already carries the right glyph.
pub fn reconcile_tree_indicators(document: &str) -> Option<(String, usize)> {
    let tree = queue_tree(document, &QueueTreeOptions::default()).ok()?;
    if tree.nodes.is_empty() {
        return None;
    }
    let desired = desired_tree_indicators(document, &tree, &queue_policies(document));
    let by_line = tree
        .nodes
        .iter()
        .zip(desired)
        .map(|(node, indicator)| (node.line, indicator))
        .collect::<HashMap<_, _>>();
    let mut out = String::with_capacity(document.len() + 64);
    let mut changed = 0;
    for (number, line) in document.split_inclusive('\n').enumerate() {
        let Some(indicator) = by_line.get(&(number + 1)) else {
            out.push_str(line);
            continue;
        };
        let ending_len = line.len() - line.trim_end_matches(['\n', '\r']).len();
        let (content, ending) = line.split_at(line.len() - ending_len);
        match line_with_tree_indicator(content, *indicator) {
            Some(rendered) => {
                changed += 1;
                out.push_str(&rendered);
                out.push_str(ending);
            }
            None => out.push_str(line),
        }
    }
    (changed > 0).then_some((out, changed))
}

#[cfg(test)]
#[path = "tree_indicator_tests.rs"]
mod tests;
