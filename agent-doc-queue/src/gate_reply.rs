//! An operator gate closes when the operator's reply under it settles the ask,
//! and an open gate says what is left (`#gatereplyclose`, `#gatenext`).
//!
//! A `🙋` operator gate is a live row that waits on the operator: a follow-up
//! row whose action item is the operator's (`… follow-up: operator: decide …
//! [operator-verify]`), or any row carrying `[operator-verify]`. The operator
//! answers it by typing a child row under it. That reply is dispatched, gets
//! its own `**Response [#r-…]**`, and is struck. Before this rule nothing read
//! the struck reply back as the gate's answer, so the head stayed `🙋 🔒`
//! with only finished children and no next step, and the operator could not
//! tell whether to delete it:
//!
//! ```text
//! - ### 🙋 🔒 [#q-…] follow-up: operator: decide whether the rename ships. [operator-verify] [#q-…]
//!   - ~~🗑️ There are no external users yet.~~
//!     - **Response [#r-…]**
//!       - **Summary:** Decided: ship the rename as is.
//!       - **State:** Complete.
//! ```
//!
//! # Rules
//!
//! A row is an **operator gate** when it is live, waits on the operator
//! (`🙋`), is not a Waiting-on-you item, and is either a follow-up row whose
//! action item the operator owns or a row that is not a follow-up and carries
//! `[operator-verify]`. An agent-owned follow-up (`agent: … [operator-verify]`
//! asks the operator to check agent work) and a row that waits on a third
//! party (`#thirdpartywait`, `human (reviewer): …`) are not gates.
//! After the replies under an agent verification follow-up settle, its
//! `**Next:**` row tells the operator how to record verification with a
//! completion reply (`#opdonereply`).
//!
//! A gate is the operator's ask, not a container, so in a `keep` queue
//! (`#keepunstrike`) a finished gate tree is still struck from its top-level
//! row and may be deleted whole.
//!
//! The gate's **replies** are its direct child rows that are not follow-up
//! rows, including a reply written under the projected `**Next:**` row (that
//! row says to reply under it). That projection is not a queue node, so its
//! children attach to the gate rather than to the previous sibling.
//! [`resolve_gate_replies`] reads replies only when every row nested under
//! the gate is struck and every settled reply carries its own response with
//! `**State:** Complete.`. A struck row with no response of its own is not a
//! settled reply and does not freeze the gate. A live row under the gate (a
//! reply still being worked) or a reply whose response says work remains
//! leaves the gate as it is.
//!
//! - **Answered (`#gatereplyclose`).** A reply that is not a question is the
//!   operator's verdict on the ask, exactly like an inline verdict after
//!   `[operator-verify]` (`#hourglasslifetime`): a decision, an
//!   authorization, a choice. The gate is resolved
//!   ([`crate::queue_tree::RowResolution::GateAnswered`]), so it no longer
//!   holds its tree open, and `#treefinish` strikes the whole tree on the
//!   next sync. The tree is then `🗑️` and `queue delete-tree` removes it.
//! - **Still open (`#gatenext`).** When every reply is a question, the
//!   questions are answered but the ask is not. The gate stays `🙋 🔒` and
//!   [`reconcile_gate_next_rows`] keeps one binary-owned
//!   `- **Next:** you — <the ask>. Reply under this row with your answer
//!   (evidence: …) ▫️ <!-- agent-doc:reply -->` under the gate, refreshing it
//!   in place when a finished next action is already there, so a kept `🙋 🔒`
//!   gate always shows the action that remains. The row is projection: it is
//!   not a queue row, it is re-derived on every sync, and it is removed once
//!   the gate is answered. The answered gate is struck and its `🔒` becomes
//!   `🗑️`. A live reply still being worked removes the projection until that
//!   reply settles. Removing it keeps the replies the operator wrote under
//!   it and lifts them to the gate's child indent, and
//!   a first child left deeper than its siblings by an older pass is lifted
//!   the same way, so the gate's children always share one indent.
//!
//! A reply is a **question** when it has a sentence-final `?` outside inline
//! code (a `?` inside a URL query is not one). The reply's form is the
//! operator's own; no agent prose is read.
//!
//! # Third-party waits (`#thirdpartynext`, `#taskcomplete`)
//!
//! A row that waits on a third party (`human (Product): … [operator-verify]`)
//! is not a gate: an operator reply under it (`Pinged them.`) is not a verdict
//! on what the named person owes, so the reply alone is not read as the
//! answer the way a gate's reply is. When every row nested under such a live
//! row is struck and holds nothing open, and the wait's own response does not
//! say work remains, the row's own work is finished.
//! [`resolve_settled_third_party_waits`] records
//! [`RowResolution::ThirdPartySettled`], and the next sync strikes the row
//! (`🗑️`), including in a `keep` queue and when the row sits under a tree
//! that is still open. The same sync inserts one agent follow-up immediately
//! after that row's tree, before the 🗑️/🔒 glyphs are painted, so the first
//! pass's cut already includes that live row:
//!
//! ```text
//! - [#<id>] follow-up: agent: the task is complete. Check whether the queue tree is complete. If it is not, add child nodes with the next tasks.
//! ```
//!
//! `<id>` is the row's stable id. A follow-up that only names its origin
//! (`[#work] follow-up: …`) and has no trailing `[#q-…]` still gets the
//! prompt, in the legacy quoted form, so the handoff is not dropped. That
//! row notifies the agent and is the prompt. A second sync does not add
//! another. A bare wait with no nested rows stays open. A wait whose own
//! response says work remains stays eligible and is not struck. When the
//! strike cannot
//! land (a live claim, or an open tracked id), the row stays and this pass
//! still projects `- **Next:** <who> — <the ask>. This row waits on them, not
//! on the finished rows below: once their part is settled, add a `- done`
//! child …`, whose `- done` is the completion reply (`#opdonereply`). A struck
//! third-party wait in a `keep` queue is deletable whole like a struck gate.

use crate::queue_tree::{
    QueueNodeState, QueueTree, QueueTreeNode, QueueTreeOptions, RowResolution,
};

/// What the struck operator replies under a live gate settled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateReplies {
    /// Line of the first reply that answers the ask (not a question).
    pub answer_line: Option<usize>,
    /// How many replies are questions.
    pub questions: usize,
}

impl GateReplies {
    /// Whether a reply settled the ask.
    pub fn answered(&self) -> bool {
        self.answer_line.is_some()
    }
}

/// The label a gate's projected next-step row starts with.
pub const GATE_NEXT_LABEL: &str = "**Next:**";

const PROMPT_BLOCKER_NEXT_LABEL: &str = "**Next actions:**";
const PROMPT_BLOCKER_NEXT_MARKER: &str = "<!-- agent-doc:prompt-blocker-next -->";

/// `#taskcomplete`: the agent follow-up inserted after a struck third-party
/// wait. It is the notice that the task is complete and the prompt to extend
/// the queue tree. The origin id is the row's stable id, not this text.
pub const TASK_COMPLETE_PROMPT: &str = "agent: the task is complete. Check whether the queue tree is complete. If it is not, add child nodes with the next tasks.";

/// Whether `text` (an operator reply) asks a question: a `?` outside inline
/// code that ends a sentence (followed by whitespace, closing punctuation or
/// the end of the text). A `?` inside a URL query is not one.
pub fn reply_is_question(text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    let mut in_code = false;
    for (at, ch) in chars.iter().enumerate() {
        if *ch == '`' {
            in_code = !in_code;
            continue;
        }
        if in_code || *ch != '?' {
            continue;
        }
        let ends_sentence = chars.get(at + 1).is_none_or(|next| {
            next.is_whitespace()
                || matches!(
                    next,
                    ')' | ']' | '"' | '\'' | '*' | '_' | '~' | '?' | '!' | '”' | '’'
                )
        });
        if ends_sentence {
            return true;
        }
    }
    false
}

/// The row's work text with binary projection, the strike and the
/// `[operator-verify]` tag removed.
fn plain(node: &QueueTreeNode) -> String {
    crate::response_remaining::plain_text(&node.full_text)
}

/// Whether the row's own text asks the operator (see the module docs): a
/// follow-up row whose action item the operator owns, or a row that is not a
/// follow-up and carries `[operator-verify]`. An agent-owned follow-up (its
/// `[operator-verify]` asks the operator to check agent work) and a row that
/// waits on a third party (`#thirdpartywait`) are not gates. Reads the text
/// only, so a struck row that was a gate still reads as one.
pub fn is_gate_shaped(node: &QueueTreeNode) -> bool {
    if node.waiting_item
        || crate::third_party_wait::row_third_party_waiter(&node.full_text).is_some()
    {
        return false;
    }
    let plain = plain(node);
    match crate::followup_owner::followup_row_action_item(&plain) {
        Some(item) => {
            crate::followup_owner::explicit_owner_label(item)
                == Some(crate::followup_owner::ActionItemOwner::Human)
        }
        None => crate::followup_owner::carries_operator_owned_tag(&node.full_text),
    }
}

/// The person a third-party wait row (`#thirdpartywait`) waits on: a row
/// carrying `[operator-verify]` whose `human (<who>)` owner label names
/// someone other than the operator. Reads the text only, so a struck row
/// that was a third-party wait still reads as one (`#thirdpartynext`).
pub(crate) fn third_party_wait_waiter(node: &QueueTreeNode) -> Option<String> {
    if node.waiting_item || !crate::followup_owner::carries_operator_owned_tag(&node.full_text) {
        return None;
    }
    crate::third_party_wait::third_party_waiter(crate::third_party_wait::row_action_body(&plain(
        node,
    )))
}

/// Whether the node is a live operator gate (see the module docs).
pub fn is_operator_gate(node: &QueueTreeNode) -> bool {
    !node.closed && node.state == QueueNodeState::WaitingOnYou && is_gate_shaped(node)
}

/// What the replies under the gate at `index` settled, or `None` when the
/// gate is not one this rule reads (see the module docs).
fn gate_replies(nodes: &[QueueTreeNode], index: usize) -> Option<GateReplies> {
    if !is_operator_gate(&nodes[index]) {
        return None;
    }
    settled_replies(nodes, index)
}

fn settled_replies(nodes: &[QueueTreeNode], index: usize) -> Option<GateReplies> {
    let parent = &nodes[index];
    let nested = crate::queue_tree::nested_indexes(nodes, index);
    if nested.is_empty() || nodes[nested.clone()].iter().any(|node| !node.closed) {
        return None;
    }
    let mut replies = GateReplies {
        answer_line: None,
        questions: 0,
    };
    let mut seen = 0usize;
    for child in &nodes[nested] {
        if child.depth != parent.depth + 1 {
            continue;
        }
        let text = plain(child);
        if crate::followup_owner::followup_row_action_item(&text).is_some() {
            continue;
        }
        if child.response_open {
            return None;
        }
        // A struck row with no response of its own is not a settled reply.
        // Counting it as unfinished froze the gate on `🙋 🔒` after the
        // operator had already answered under `**Next:**`.
        if !child.response_complete {
            continue;
        }
        seen += 1;
        if reply_is_question(&text) {
            replies.questions += 1;
        } else if replies.answer_line.is_none() {
            replies.answer_line = Some(child.line);
        }
    }
    (seen > 0).then_some(replies)
}

/// `#gatereplyclose`: record each live gate's replies on its node and resolve
/// a gate a reply answered. Runs inside the queue tree build, after the other
/// resolutions; a resolved row is left alone.
pub(crate) fn resolve_gate_replies(nodes: &mut [QueueTreeNode]) {
    for index in 0..nodes.len() {
        if nodes[index].resolution.is_some() {
            continue;
        }
        let Some(replies) = gate_replies(nodes, index) else {
            continue;
        };
        if replies.answered() {
            nodes[index].resolution = Some(RowResolution::GateAnswered);
        }
        nodes[index].gate_replies = Some(replies);
    }
}

/// `#taskcomplete`: a live third-party wait whose nested rows are all
/// finished no longer holds its tree. Runs bottom-up so a parent sees a
/// child settled in this same pass. A bare wait (no nested rows) is left
/// open: nothing under it has finished.
pub(crate) fn resolve_settled_third_party_waits(nodes: &mut [QueueTreeNode]) {
    for index in (0..nodes.len()).rev() {
        if nodes[index].closed || nodes[index].resolution.is_some() {
            continue;
        }
        if !third_party_wait_is_settled(nodes, index) {
            continue;
        }
        nodes[index].resolution = Some(RowResolution::ThirdPartySettled);
    }
}

fn third_party_wait_is_settled(nodes: &[QueueTreeNode], index: usize) -> bool {
    let node = &nodes[index];
    // The wait's own `**State:**` is work that is still open. Nested rows
    // being finished does not close it (`#taskcomplete`).
    if node.response_open
        || third_party_wait_waiter(node).is_none()
        || !matches!(
            node.state,
            QueueNodeState::Open | QueueNodeState::WaitingOnYou
        )
        || crate::queue_continuation::head_carries_operator_verdict(&node.full_text)
    {
        return false;
    }
    let nested = crate::queue_tree::nested_indexes(nodes, index);
    !nested.is_empty() && nested.clone().all(|row| !nested_row_holds(nodes, row))
}

/// Whether the nested row still holds its tree open. A settled-but-unstruck
/// child does not: this pass resolves children first.
fn nested_row_holds(nodes: &[QueueTreeNode], index: usize) -> bool {
    let node = &nodes[index];
    if node.response_open {
        return true;
    }
    if node.closed {
        return node.waiting_item && node.todo_open;
    }
    node.resolution.is_none()
}

/// A live third-party wait this sync will strike (`#taskcomplete`).
///
/// `id` is the row's stable id when it has one. A follow-up that only names
/// its origin has none; `work_key` still finds that row after the strike.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SettledThirdPartyWait {
    id: Option<String>,
    work_key: String,
}

/// Stable ids of live third-party waits this sync will strike
/// (`#taskcomplete`). The caller inserts the agent prompt only for the ids
/// that the strike actually closed. Waits with no stable id are omitted
/// here; [`settled_third_party_waits`] carries those.
pub fn settled_third_party_ids(document: &str) -> Vec<String> {
    settled_third_party_waits(document)
        .into_iter()
        .filter_map(|wait| wait.id)
        .collect()
}

pub(crate) fn settled_third_party_waits(document: &str) -> Vec<SettledThirdPartyWait> {
    let Ok(tree) = crate::queue_tree::queue_tree(document, &QueueTreeOptions::default()) else {
        return Vec::new();
    };
    let mut waits = Vec::new();
    for node in &tree.nodes {
        if node.closed || node.resolution != Some(RowResolution::ThirdPartySettled) {
            continue;
        }
        let wait = SettledThirdPartyWait {
            id: node.id.clone(),
            work_key: third_party_wait_work_key(node),
        };
        if wait.id.is_none() && wait.work_key.is_empty() {
            continue;
        }
        let seen = waits.iter().any(
            |other: &SettledThirdPartyWait| match (&wait.id, &other.id) {
                (Some(id), Some(other_id)) => id == other_id,
                (None, None) => wait.work_key == other.work_key,
                _ => false,
            },
        );
        if !seen {
            waits.push(wait);
        }
    }
    waits
}

/// Work text that still matches after the strike wraps the row and a glyph
/// or a `### ` heading moves. Whitespace is collapsed and case is folded.
fn third_party_wait_work_key(node: &QueueTreeNode) -> String {
    let plain = plain(node);
    let (_, without_glyph) = agent_doc_element_queue::split_leading_tree_indicators(plain.trim());
    let rest = without_glyph
        .trim()
        .strip_prefix("### ")
        .unwrap_or(without_glyph.trim());
    agent_doc_element_queue::normalize_multiline_dedup_text(rest)
}

/// Insert one `#taskcomplete` agent follow-up after each struck third-party
/// wait in `ids` that does not already have one. Returns the document and
/// how many rows were inserted, or `None` when nothing changed.
pub fn insert_task_complete_prompts(document: &str, ids: &[String]) -> Option<(String, usize)> {
    let waits = ids
        .iter()
        .map(|id| SettledThirdPartyWait {
            id: Some(id.clone()),
            work_key: String::new(),
        })
        .collect::<Vec<_>>();
    insert_task_complete_waits(document, &waits)
}

pub(crate) fn insert_task_complete_waits(
    document: &str,
    waits: &[SettledThirdPartyWait],
) -> Option<(String, usize)> {
    if waits.is_empty() {
        return None;
    }
    let tree = crate::queue_tree::queue_tree(document, &QueueTreeOptions::default()).ok()?;
    let lines: Vec<&str> = document.split_inclusive('\n').collect();
    // (1-based end line, new row text). Written while walking the document,
    // so earlier ends stay valid.
    let mut inserts: Vec<(usize, String)> = Vec::new();
    for wait in waits {
        let mut found = None;
        let mut ambiguous = false;
        for node in &tree.nodes {
            let matches = match &wait.id {
                Some(id) => node.id.as_deref() == Some(id.as_str()),
                None => {
                    !wait.work_key.is_empty()
                        && node.id.is_none()
                        && third_party_wait_work_key(node) == wait.work_key
                }
            };
            if !matches || !node.closed || third_party_wait_waiter(node).is_none() {
                continue;
            }
            if found.is_some() {
                ambiguous = true;
                break;
            }
            found = Some(node);
        }
        if ambiguous {
            continue;
        }
        let Some(node) = found else {
            continue;
        };
        if lines.iter().any(|line| {
            crate::handback_followups::followup_row_held(
                line,
                &node.full_text,
                TASK_COMPLETE_PROMPT,
            )
        }) {
            continue;
        }
        let row = crate::handback_followups::action_item_followup_text(
            &node.full_text,
            TASK_COMPLETE_PROMPT,
        );
        let indent = lines
            .get(node.line.saturating_sub(1))
            .map(|line| indent_of(line))
            .unwrap_or(0);
        inserts.push((node.end_line, format!("{}- {row}\n", " ".repeat(indent))));
    }
    if inserts.is_empty() {
        return None;
    }
    let mut pending: std::collections::HashMap<usize, Vec<String>> =
        std::collections::HashMap::new();
    for (end_line, row) in inserts {
        pending.entry(end_line).or_default().push(row);
    }
    let added = pending.values().map(Vec::len).sum();
    let mut out = String::new();
    for (offset, line) in lines.iter().enumerate() {
        out.push_str(line);
        if let Some(rows) = pending.remove(&(offset + 1)) {
            for row in rows.into_iter().rev() {
                out.push_str(&row);
            }
        }
    }
    (out != document).then_some((out, added))
}

/// The gate's ask as one short sentence: the action item without its owner
/// label, ids, or the `[operator-verify]` tag, cut at its first sentence.
fn gate_ask(node: &QueueTreeNode) -> String {
    let plain = plain(node);
    let item = crate::followup_owner::followup_row_action_item(&plain).unwrap_or(&plain);
    let item = strip_owner_label(item);
    let mut words = Vec::new();
    for word in item.split_whitespace() {
        let id = word
            .trim_matches(|c: char| matches!(c, '(' | ')' | ',' | '.' | ';'))
            .strip_prefix("[#")
            .is_some_and(|rest| rest.ends_with(']'));
        if !id {
            words.push(word);
        }
    }
    let item = words.join(" ");
    let first = first_sentence(&item);
    let first = first.trim().trim_end_matches(['.', ':', ';', ',']).trim();
    let mut ask = first.to_string();
    const LIMIT: usize = 200;
    if ask.chars().count() > LIMIT {
        let cut = ask
            .char_indices()
            .nth(LIMIT)
            .map_or(ask.len(), |(at, _)| at);
        let space = ask[..cut].rfind(' ').unwrap_or(cut);
        ask.truncate(space);
        ask.push('…');
    }
    ask
}

fn strip_owner_label(item: &str) -> &str {
    let trimmed = item.trim_start().trim_start_matches(['*', '_']);
    let word_end = trimmed
        .find(|c: char| !c.is_ascii_alphabetic())
        .unwrap_or(trimmed.len());
    if !matches!(
        trimmed[..word_end].to_ascii_lowercase().as_str(),
        "operator" | "human"
    ) {
        return item.trim();
    }
    let mut rest = trimmed[word_end..]
        .trim_start_matches(['*', '_'])
        .trim_start();
    if let Some(inner) = rest.strip_prefix('(')
        && let Some(close) = inner.find(')')
    {
        rest = inner[close + 1..]
            .trim_start_matches(['*', '_'])
            .trim_start();
    }
    rest.strip_prefix(':').map_or(item.trim(), str::trim_start)
}

/// `text` up to its first `. ` outside inline code.
fn first_sentence(text: &str) -> &str {
    let mut in_code = false;
    let bytes = text.as_bytes();
    for (at, ch) in text.char_indices() {
        if ch == '`' {
            in_code = !in_code;
            continue;
        }
        if !in_code && ch == '.' && bytes.get(at + 1) == Some(&b' ') {
            return &text[..at];
        }
    }
    text
}

/// The content of the projected next-step row for an open gate.
pub fn gate_next_row_content(node: &QueueTreeNode, replies: &GateReplies) -> String {
    let ask = gate_ask(node);
    let ask = if ask.is_empty() {
        "answer the ask above".to_string()
    } else {
        ask
    };
    let evidence = match replies.questions {
        1 => "your question below is answered; delete it when read".to_string(),
        n => format!("your {n} questions below are answered; delete them when read"),
    };
    format!(
        "{GATE_NEXT_LABEL} you — {ask}. Reply under this row with your answer (evidence: {evidence}) {} {}",
        agent_doc_markdown_ast::reply_row::AGENT_DOC_REPLY_GLYPH,
        agent_doc_markdown_ast::reply_row::LEGACY_REPLY_MARKER,
    )
}

/// Whether a list line's body is a projected gate next-step row.
pub(crate) fn is_projected_gate_next_body(body: &str) -> bool {
    body.starts_with(GATE_NEXT_LABEL)
        && agent_doc_markdown_ast::reply_row::has_legacy_reply_marker(body)
}

pub(crate) fn is_projected_blocker_next_body(body: &str) -> bool {
    body.starts_with(PROMPT_BLOCKER_NEXT_LABEL)
        && body.trim_end().ends_with(PROMPT_BLOCKER_NEXT_MARKER)
}

fn indent_of(line: &str) -> usize {
    line.len() - line.trim_start_matches([' ', '\t']).len()
}

fn list_body(line: &str) -> Option<&str> {
    let trimmed = line.trim_start_matches([' ', '\t']);
    ["- ", "* ", "+ "]
        .iter()
        .find_map(|bullet| trimmed.strip_prefix(bullet))
}

/// The exclusive end of the block nested under the line at `at`: the lines
/// after it up to the next non-blank line at `indent` or shallower, without
/// trailing blank lines.
fn nested_block_end(lines: &[&str], at: usize, indent: usize, scan_end: usize) -> usize {
    let mut end = at + 1;
    for (offset, line) in lines[at + 1..scan_end].iter().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        if indent_of(line) <= indent {
            break;
        }
        end = at + 2 + offset;
    }
    end
}

/// `block` shifted left so its shallowest line sits at `indent`. Only
/// leading spaces are removed.
fn dedented(block: &[&str], indent: usize) -> String {
    let shallowest = block
        .iter()
        .filter(|line| !line.trim().is_empty())
        .map(|line| indent_of(line))
        .min()
        .unwrap_or(indent);
    let shift = shallowest.saturating_sub(indent);
    block
        .iter()
        .map(|line| {
            let spaces = line.len() - line.trim_start_matches(' ').len();
            &line[spaces.min(shift)..]
        })
        .collect()
}

pub(crate) fn is_agent_verification_followup(node: &QueueTreeNode) -> bool {
    use crate::followup_owner::{
        ActionItemOwner, carries_operator_owned_tag, explicit_owner_label, followup_row_action_item,
    };
    !node.waiting_item
        && carries_operator_owned_tag(&node.full_text)
        && followup_row_action_item(&plain(node)).and_then(explicit_owner_label)
            == Some(ActionItemOwner::Agent)
}

/// Live gates and verification follow-ups own their projected next step.
/// A struck row still owns the old projection so this pass can remove it.
fn manages_next_row(node: &QueueTreeNode) -> bool {
    is_agent_verification_followup(node)
        || third_party_wait_waiter(node).is_some()
        || ((node.closed || node.state == QueueNodeState::WaitingOnYou) && is_gate_shaped(node))
}

fn next_row_content(tree: &QueueTree, index: usize) -> Option<String> {
    let node = &tree.nodes[index];
    if node.closed {
        return None;
    }
    if let Some(action) = &node.blocker_next {
        return Some(format!(
            "{PROMPT_BLOCKER_NEXT_LABEL} {action} {PROMPT_BLOCKER_NEXT_MARKER}"
        ));
    }
    if let Some(who) = third_party_wait_waiter(node) {
        return third_party_next_row_content(tree, index, &who);
    }
    if node.state != QueueNodeState::WaitingOnYou {
        return None;
    }
    if let Some(replies) = &node.gate_replies {
        return (!replies.answered()).then(|| gate_next_row_content(node, replies));
    }
    if node.resolution.is_some()
        || !is_agent_verification_followup(node)
        || crate::queue_continuation::head_carries_operator_verdict(&node.full_text)
        || settled_replies(&tree.nodes, index).is_none()
    {
        return None;
    }
    Some(format!(
        "{GATE_NEXT_LABEL} you — verify the agent's work above. When verified, add a `- done` child at this indentation. {} {}",
        agent_doc_markdown_ast::reply_row::AGENT_DOC_REPLY_GLYPH,
        agent_doc_markdown_ast::reply_row::LEGACY_REPLY_MARKER,
    ))
}

/// `#thirdpartynext`: the projected next step of a live third-party wait
/// whose nested rows are all finished, when this sync could not strike the
/// row. It tells the operator to close it with `- done`. `None` while a
/// nested row is still open, once another resolution has landed, or once
/// the row carries an inline verdict. A closed row never reaches here.
fn third_party_next_row_content(tree: &QueueTree, index: usize, who: &str) -> Option<String> {
    let node = &tree.nodes[index];
    if !matches!(
        node.state,
        QueueNodeState::Open | QueueNodeState::WaitingOnYou
    ) || node
        .resolution
        .is_some_and(|resolution| resolution != RowResolution::ThirdPartySettled)
        || crate::queue_continuation::head_carries_operator_verdict(&node.full_text)
    {
        return None;
    }
    let nested = crate::queue_tree::nested_indexes(&tree.nodes, index);
    if nested.is_empty()
        || nested
            .clone()
            .any(|row| !tree.nodes[row].closed || crate::queue_tree::row_holds_tree_open(tree, row))
    {
        return None;
    }
    let finished = tree.nodes[nested]
        .iter()
        .filter(|row| row.depth == node.depth + 1)
        .count();
    let ask = gate_ask(node);
    let ask = if ask.is_empty() {
        "act on the ask above".to_string()
    } else {
        ask
    };
    let rows = if finished == 1 { "row" } else { "rows" };
    Some(format!(
        "{GATE_NEXT_LABEL} {who} — {ask}. This row waits on them, not on the finished rows below: once their part is settled, add a `- done` child at this indentation (evidence: {finished} finished {rows} below) {} {}",
        agent_doc_markdown_ast::reply_row::AGENT_DOC_REPLY_GLYPH,
        agent_doc_markdown_ast::reply_row::LEGACY_REPLY_MARKER,
    ))
}

/// Render, refresh, or remove the projected next step under operator gates
/// and live prompt blockers. Returns the document and how many rows changed,
/// or `None` when nothing did; a second pass changes nothing.
pub fn reconcile_gate_next_rows(document: &str) -> Option<(String, usize)> {
    let tree = crate::queue_tree::queue_tree(document, &QueueTreeOptions::default()).ok()?;
    reconcile_gate_next_rows_in(document, &tree)
}

fn reconcile_gate_next_rows_in(document: &str, tree: &QueueTree) -> Option<(String, usize)> {
    let has_blocker_projection = document.contains(PROMPT_BLOCKER_NEXT_MARKER);
    let is_managed = |node: &QueueTreeNode| manages_next_row(node) || node.blocker_next.is_some();
    let has_existing = document.contains(agent_doc_markdown_ast::reply_row::LEGACY_REPLY_MARKER)
        || has_blocker_projection;
    if !has_existing && !tree.nodes.iter().any(is_managed) {
        return None;
    }
    let lines: Vec<&str> = document.split_inclusive('\n').collect();
    // (0-based line to replace or insert before, lines removed, new text).
    let mut edits: Vec<(usize, usize, Option<String>)> = Vec::new();
    for (index, node) in tree.nodes.iter().enumerate() {
        let managed = is_managed(node);
        if !managed && !has_blocker_projection {
            continue;
        }
        let head = node.line.saturating_sub(1);
        let Some(head_line) = lines.get(head) else {
            continue;
        };
        // The head's own lines end at its first nested row, or its subtree.
        let nested = crate::queue_tree::nested_indexes(&tree.nodes, index);
        let own_end = tree.nodes[nested]
            .first()
            .map_or(node.end_line, |child| child.line.saturating_sub(1))
            .min(lines.len());
        // Continuation lines of the head (not list items) come first.
        let mut insert_at = if node.blocker_next.is_some() {
            node.prompt_end_line
        } else {
            head + 1
        };
        while insert_at < own_end
            && !lines[insert_at].trim().is_empty()
            && list_body(lines[insert_at]).is_none()
            && indent_of(lines[insert_at]) > indent_of(head_line)
        {
            insert_at += 1;
        }
        // The projection may already sit below an earlier child (the operator
        // answered under it). Search the whole gate, but only at the direct
        // child indent, so a nested gate keeps its own row.
        let scan_end = node.end_line.min(lines.len());
        let head_indent = indent_of(head_line);
        let child_indent = (head + 1..scan_end)
            .filter(|&at| list_body(lines[at]).is_some())
            .map(|at| indent_of(lines[at]))
            .filter(|indent| *indent > head_indent)
            .min()
            .unwrap_or(head_indent + 2);
        let existing = (head + 1..scan_end)
            .filter(|&at| {
                indent_of(lines[at]) == child_indent
                    && list_body(lines[at]).is_some_and(|body| {
                        is_projected_blocker_next_body(body)
                            || (managed && is_projected_gate_next_body(body))
                    })
            })
            .collect::<Vec<_>>();
        if !managed && existing.is_empty() {
            continue;
        }
        let desired = next_row_content(tree, index)
            .map(|content| format!("{}- {content}\n", " ".repeat(child_indent)));
        // A first child deeper than its siblings has no parent row. Removing
        // a projection the operator answered under left exactly that block
        // behind; lift it back to the child indent.
        if insert_at < scan_end
            && list_body(lines[insert_at]).is_some()
            && indent_of(lines[insert_at]) > child_indent
        {
            let end = nested_block_end(&lines, insert_at - 1, child_indent, scan_end);
            edits.push((
                insert_at,
                end - insert_at,
                Some(dedented(&lines[insert_at..end], child_indent)),
            ));
        }
        match (existing.as_slice(), desired) {
            ([], None) => {}
            ([], Some(row)) => edits.push((insert_at, 0, Some(row))),
            ([only], Some(row)) => {
                // Keep the row where the operator answered under it. Moving it
                // back to the first child would split that reply from the action.
                let current = lines[*only];
                let current = if current.ends_with('\n') {
                    current.to_string()
                } else {
                    format!("{current}\n")
                };
                if current != row {
                    edits.push((*only, 1, Some(row)));
                }
            }
            (rows, desired) => {
                for &at in rows {
                    // The operator's replies under the removed projection
                    // stay, as direct children of the gate.
                    let end = nested_block_end(&lines, at, child_indent, scan_end);
                    let kept = (end > at + 1).then(|| dedented(&lines[at + 1..end], child_indent));
                    edits.push((at, end - at, kept));
                }
                if let Some(row) = desired {
                    edits.push((insert_at, 0, Some(row)));
                }
            }
        }
    }
    if edits.is_empty() {
        return None;
    }
    let changed = edits.len();
    // Apply from the bottom so earlier line numbers stay valid; at one line, a
    // removal goes before an insertion.
    edits.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
    let mut out: Vec<String> = lines.iter().map(|line| (*line).to_string()).collect();
    for (at, remove, insert) in edits {
        if remove > 0 {
            out.drain(at..at + remove);
        }
        if let Some(row) = insert {
            if at > 0 && at == out.len() && !out[at - 1].ends_with('\n') {
                out[at - 1].push('\n');
            }
            out.insert(at, row);
        }
    }
    let rendered = out.concat();
    (rendered != document).then_some((rendered, changed))
}

#[cfg(test)]
#[path = "gate_reply_tests.rs"]
mod tests;
