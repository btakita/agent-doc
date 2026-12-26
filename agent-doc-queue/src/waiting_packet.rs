//! Waiting-on-you packet ownership (`#waitingpacketowner`).
//!
//! A row marked `<!-- agent-doc:waiting-item -->` is the binary-owned view of
//! one open `agent:todo` item. Every row beneath it, up to the next nested
//! waiting item, belongs to that item's packet: generated Response metadata,
//! offered Choices, the operator's replies, and any legacy worker attempt rows.
//! None of them is queue work of its own. They never receive a `📥`
//! projection, a stable `q-` id, a claim, or a dispatch; an operator reply is
//! decision evidence that selects the waiting item itself.
//!
//! This module is pure: it classifies parsed queue entries and source lines and
//! performs the closeout normalization of packets that older binaries polluted.

use std::collections::HashSet;
use std::ops::Range;

use agent_doc_document::queue_projection::{
    QueueLifecycleMarker, lifecycle_marker, owner_projection,
};

use agent_doc_markdown_ast::reply_row::{ReplyRow, ReplyRows};

use crate::document_queue::{QueueEntry, QueuePrompt};
use crate::queue_consume::WAITING_ON_YOU_ITEM_MARKER;

/// The child settlement mints for a reported attempt. It stands for that
/// attempt of its parent item (`#reconcilerowverify`,
/// [`crate::follow_up_chain::reconciled_parent`]).
pub const RECONCILE_REPORTED_SENTENCE: &str =
    "Reconcile the reported work, then complete the parent item.";

/// Follow-up rows that older lifecycle settling synthesized beneath a waiting
/// item's inert packet (`settle_inert_group_parents`). They are binary text,
/// never operator text, and the scheduler can no longer dispatch them.
const BINARY_FOLLOW_UP_TEXTS: [&str; 9] = [
    "Resolve the open operator action to complete the parent item.",
    "Resolve the operator decision needed to complete the parent item.",
    "Resolve the blockers and complete the remaining work for the parent item.",
    "Retry the lost work and complete the parent item.",
    "Complete the in-progress work for the parent item.",
    RECONCILE_REPORTED_SENTENCE,
    "Diagnose the conflicting work state, then complete the parent item.",
    "Resume or explicitly close the skipped work for the parent item.",
    "Complete the remaining work for the parent item.",
];

/// What one live row inside a waiting item's packet is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitingMember {
    /// Operator-authored text: a reply, answer, or note. Decision evidence.
    Operator,
    /// A worker attempt projected onto the row (`🟡`, `🚧`, `☑️`, `⚠️`, ...).
    Attempt(QueueLifecycleMarker),
    /// A legacy binary follow-up row (`Complete the remaining work ...`).
    BinaryFollowUp,
    /// An offered option (`**label**: effect`) that drifted out of its inert
    /// `**Choices:**` block. It is an option for the operator, not an answer.
    OfferedChoice,
}

fn entry_reply_row(entry: &QueueEntry) -> ReplyRow<'_> {
    match entry {
        QueueEntry::Prompt(prompt) | QueueEntry::Completed(prompt) => ReplyRow::Item {
            indent: prompt.indent,
            body: &prompt.text,
        },
        QueueEntry::Freeform(line) => agent_doc_markdown_ast::reply_row::reply_row_of_line(
            line.lines().next().unwrap_or_default(),
        ),
        _ => ReplyRow::Other { indent: 0 },
    }
}

/// Parsed queue entries viewed as list rows for the shared reply-row predicate.
struct EntryRows<'a>(&'a [QueueEntry]);

impl ReplyRows for EntryRows<'_> {
    fn row_count(&self) -> usize {
        self.0.len()
    }

    fn row(&self, index: usize) -> ReplyRow<'_> {
        self.0.get(index).map_or(ReplyRow::Blank, entry_reply_row)
    }
}

/// `parse_spans` output viewed as list rows.
struct SpannedEntryRows<'a, S>(&'a [(QueueEntry, S)]);

impl<S> ReplyRows for SpannedEntryRows<'_, S> {
    fn row_count(&self) -> usize {
        self.0.len()
    }

    fn row(&self, index: usize) -> ReplyRow<'_> {
        self.0
            .get(index)
            .map_or(ReplyRow::Blank, |(entry, _)| entry_reply_row(entry))
    }
}

/// Whether `entries[index]` is a binary-owned reply row (`#barereplymarker`):
/// the shared [`agent_doc_markdown_ast::reply_row::is_agent_doc_reply_row_in`]
/// predicate over parsed queue entries.
pub fn is_agent_doc_reply_entry(entries: &[QueueEntry], index: usize) -> bool {
    agent_doc_markdown_ast::reply_row::is_agent_doc_reply_row_in(&EntryRows(entries), index)
}

/// [`is_agent_doc_reply_entry`] over `parse_spans` output.
pub fn is_agent_doc_reply_spanned_entry<S>(entries: &[(QueueEntry, S)], index: usize) -> bool {
    agent_doc_markdown_ast::reply_row::is_agent_doc_reply_row_in(&SpannedEntryRows(entries), index)
}

/// The text of the short root heading an older binary rendered
/// (`- ### Waiting on you <!-- agent-doc:waiting-on-you -->`).
const LEGACY_SHORT_WAITING_ON_YOU_ROOT_TEXT: &str = "Waiting on you";

/// `#waitingheadingpending`: whether `text` is the binary-owned Waiting-on-you
/// group heading (`- ### Waiting on you — answer by adding a child line under
/// an item <!-- agent-doc:waiting-on-you -->`), whatever projection a stale
/// pass painted on it.
///
/// The heading is a container for the waiting items, never an executable
/// row: it owns no attempt, takes no lifecycle marker, and holds no closeout.
/// This is the one predicate every projection, head-selection, and closeout
/// path asks. It accepts a parsed queue row's text or a raw list line (`- `
/// bullet and `### ` heading are stripped), and it ignores any leading
/// lifecycle marker, owner annotation, `🙋`, or priority marker, a strike,
/// hidden HTML comments, and the generated `[#q-…]` id an older binary stamped
/// on it (`#answerack`). A quoted echo of the heading (`&gt; …`, `> …`, or a
/// `**Label:** …` metadata row) is not the heading.
pub fn is_waiting_on_you_root_text(text: &str) -> bool {
    let line = text.lines().next().unwrap_or_default().trim_start();
    let line = ["- ", "* ", "+ "]
        .iter()
        .find_map(|bullet| line.strip_prefix(bullet))
        .unwrap_or(line)
        .trim_start();
    let line = line.strip_prefix("### ").unwrap_or(line);
    let work = agent_doc_element_queue::struck_work_text(line);
    let work = work
        .strip_prefix("~~")
        .and_then(|inner| inner.strip_suffix("~~"))
        .unwrap_or(work)
        .trim();
    let work = agent_doc_element_queue::struck_work_text(work);
    let work = work.strip_prefix("### ").unwrap_or(work);
    let work = agent_doc_document::queue_projection::strip_priority_markers(work);
    let work = work.trim();
    if work.starts_with("&gt;") || work.starts_with('>') || work.starts_with("**") {
        return false;
    }
    let plain = strip_html_comments(work);
    let plain = match plain.rsplit_once(" [#q-") {
        Some((root, id))
            if id.strip_suffix(']').is_some_and(|hash| {
                !hash.is_empty() && hash.chars().all(|c| c.is_ascii_hexdigit())
            }) =>
        {
            root.trim_end()
        }
        _ => plain.as_str(),
    };
    plain == crate::queue_consume::WAITING_ON_YOU_ROOT_TEXT
        || (plain == LEGACY_SHORT_WAITING_ON_YOU_ROOT_TEXT
            && work.contains(crate::queue_consume::WAITING_ON_YOU_ROOT_MARKER))
}

/// [`is_waiting_on_you_root_text`] for one parsed queue entry, live, struck,
/// or inert.
pub fn is_waiting_on_you_root(entry: &QueueEntry) -> bool {
    match entry {
        QueueEntry::Prompt(prompt) | QueueEntry::Completed(prompt) => {
            is_waiting_on_you_root_text(&prompt.text)
        }
        QueueEntry::Freeform(line) => is_waiting_on_you_root_text(line),
        _ => false,
    }
}

/// `text` without HTML comments, whitespace collapsed.
fn strip_html_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("<!--") {
        out.push_str(&rest[..at]);
        match rest[at..].find("-->") {
            Some(end) => rest = &rest[at + end + 3..],
            None => rest = "",
        }
    }
    out.push_str(rest);
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Whether `entry` is a waiting-item head row, live or struck.
pub fn is_waiting_item_head(entry: &QueueEntry) -> bool {
    match entry {
        QueueEntry::Prompt(prompt) | QueueEntry::Completed(prompt) => {
            prompt.text.contains(WAITING_ON_YOU_ITEM_MARKER)
        }
        _ => false,
    }
}

/// List indentation of any entry, including an inert (`Freeform`) list row.
pub fn entry_list_indent(entry: &QueueEntry) -> Option<usize> {
    match entry {
        QueueEntry::Prompt(prompt) | QueueEntry::Completed(prompt) => Some(prompt.indent),
        QueueEntry::Freeform(line) => {
            let first = line.lines().next().unwrap_or_default();
            let trimmed = first.trim_start_matches([' ', '\t']);
            (trimmed.starts_with("- ") || trimmed.starts_with("* ") || trimmed.starts_with("+ "))
                .then(|| first.len() - trimmed.len())
        }
        _ => None,
    }
}

/// Exclusive end of the subtree rooted at `index` (every later entry indented
/// deeper than it, including inert rows).
pub fn subtree_end(entries: &[QueueEntry], index: usize) -> usize {
    let Some(own) = entries.get(index).and_then(entry_list_indent) else {
        return index + 1;
    };
    entries[index + 1..]
        .iter()
        .position(|entry| entry_list_indent(entry).is_some_and(|indent| indent <= own))
        .map_or(entries.len(), |offset| index + 1 + offset)
}

/// The waiting item that owns the entry at `index`: the nearest enclosing
/// waiting-item head, or the entry itself when it is a head.
pub fn waiting_owner(entries: &[QueueEntry], index: usize) -> Option<usize> {
    if entries.get(index).is_some_and(is_waiting_item_head) {
        return Some(index);
    }
    let mut depth = entries.get(index).and_then(entry_list_indent)?;
    for candidate in (0..index).rev() {
        let Some(indent) = entry_list_indent(&entries[candidate]) else {
            continue;
        };
        if indent >= depth {
            continue;
        }
        if is_waiting_item_head(&entries[candidate]) {
            return Some(candidate);
        }
        if indent == 0 {
            return None;
        }
        depth = indent;
    }
    None
}

/// Whether the entry at `index` is a packet row: owned by a waiting item
/// without being that item's head.
pub fn is_packet_row(entries: &[QueueEntry], index: usize) -> bool {
    waiting_owner(entries, index).is_some_and(|owner| owner != index)
}

/// Indexes of the rows the waiting item at `head` owns (not nested items, and
/// not the rows nested items own).
pub fn packet_member_indexes(entries: &[QueueEntry], head: usize) -> Vec<usize> {
    (head + 1..subtree_end(entries, head))
        .filter(|index| waiting_owner(entries, *index) == Some(head))
        .collect()
}

/// `entries` without the rows `drop` marks, and without each dropped waiting
/// item's packet (`#nestleafselect`).
///
/// A selection filter that removes an out-of-loop waiting-item head (a claim
/// or a pending subagent dispatch) must take the head's packet with it. With
/// the head gone, nothing marks the operator's replies as packet rows, so
/// they became top-level leaves of their own. The earliest reply was then
/// selected and submitted as the leaf, while the item itself was being
/// dispatched. Nested waiting items keep their own packets. `drop` shorter
/// than `entries` keeps the rows past its end.
pub fn without_rows_and_their_packets(entries: &[QueueEntry], drop: &[bool]) -> Vec<QueueEntry> {
    let mut dropped: Vec<bool> = (0..entries.len())
        .map(|index| drop.get(index).copied().unwrap_or(false))
        .collect();
    for head in 0..entries.len() {
        if dropped[head] && is_waiting_item_head(&entries[head]) {
            for member in packet_member_indexes(entries, head) {
                dropped[member] = true;
            }
        }
    }
    entries
        .iter()
        .zip(dropped)
        .filter(|(_, dropped)| !dropped)
        .map(|(entry, _)| entry.clone())
        .collect()
}

/// Classify one live packet row.
pub fn classify_member(prompt: &QueuePrompt) -> WaitingMember {
    if let Some(
        marker @ (QueueLifecycleMarker::Claimed
        | QueueLifecycleMarker::Running
        | QueueLifecycleMarker::Reported
        | QueueLifecycleMarker::Lost
        | QueueLifecycleMarker::LostClaimed
        | QueueLifecycleMarker::LostRunning
        | QueueLifecycleMarker::LostReported
        | QueueLifecycleMarker::Reconciling
        | QueueLifecycleMarker::Unknown),
    ) = lifecycle_marker(&prompt.text)
    {
        return WaitingMember::Attempt(marker);
    }
    if owner_projection(&prompt.text).is_some() {
        return WaitingMember::Attempt(QueueLifecycleMarker::Claimed);
    }
    if is_binary_follow_up(&prompt.text) || is_action_item_followup(&prompt.text) {
        return WaitingMember::BinaryFollowUp;
    }
    if is_offered_choice(&prompt.text) {
        return WaitingMember::OfferedChoice;
    }
    WaitingMember::Operator
}

/// Whether `text` has the generated offered-choice shape `**label**: effect`
/// (optionally followed by binary `[#id]` / `⟦...⟧` annotations).
pub fn is_offered_choice(text: &str) -> bool {
    let work = agent_doc_element_queue::strip_attempt_projection_prefix(text).trim();
    let Some(rest) = work.strip_prefix("**") else {
        return false;
    };
    let Some((label, effect)) = rest.split_once("**: ") else {
        return false;
    };
    !label.trim().is_empty() && !label.contains("**") && !effect.trim().is_empty()
}

/// An action-item follow-up (`[#<origin>] follow-up: …`, or the legacy
/// `follow up on an action item from …`) is work nested in the origin's tree.
/// Inside a Waiting-on-you packet it is not the operator's answer.
fn is_action_item_followup(text: &str) -> bool {
    let work = agent_doc_element_queue::strip_attempt_projection_prefix(text).trim();
    let work = crate::document_queue::strip_top_level_queue_heading(work).trim();
    let work = agent_doc_element_queue::strip_attempt_projection_prefix(work);
    crate::followup_owner::followup_row_action_item(work).is_some()
}

/// Whether `text` is exactly a legacy binary follow-up sentence plus only
/// binary annotations (`[#id]`, `⟦effect:N⟧`).
pub fn is_binary_follow_up(text: &str) -> bool {
    let work = agent_doc_element_queue::strip_attempt_projection_prefix(text).trim();
    work == "▫️" || binary_follow_up_sentence(work).is_some()
}

/// The binary follow-up sentence `text` is, when it is one: the sentence
/// alone or followed only by binary annotations (`[#q-…]`, `⟦effect:N⟧`),
/// after any attempt projection (`☑️ [#owner#gen]`). Settlement compares it
/// with the sentence it would mint, so a follow-up row never nests a copy of
/// itself (`#followupchain`).
pub fn binary_follow_up_sentence(text: &str) -> Option<&'static str> {
    let work = agent_doc_element_queue::strip_attempt_projection_prefix(text).trim();
    BINARY_FOLLOW_UP_TEXTS.iter().copied().find(|sentence| {
        work.strip_prefix(sentence)
            .is_some_and(only_binary_annotations)
    })
}

fn only_binary_annotations(mut rest: &str) -> bool {
    loop {
        rest = rest.trim_start();
        if rest.is_empty() {
            return true;
        }
        let close = if rest.starts_with("[#") {
            "]"
        } else if rest.starts_with('⟦') {
            "⟧"
        } else {
            return false;
        };
        let Some(end) = rest.find(close) else {
            return false;
        };
        let token = &rest[..end];
        if token.contains(char::is_whitespace) {
            return false;
        }
        rest = &rest[end + close.len()..];
    }
}

/// The operator's text when an inert (`Freeform`) packet row at
/// `entries[index]` is an operator answer: a live list row typed beneath
/// generated response metadata, which parses inert because of where it sits.
/// Generated rows are reply rows (trailing `▫️` in the rendered position, or a
/// legacy reply comment) or have a bold `**label**` shape; comments, quotes,
/// HTML and struck rows are never answers.
pub fn operator_freeform_text(entries: &[QueueEntry], index: usize) -> Option<&str> {
    let QueueEntry::Freeform(line) = entries.get(index)? else {
        return None;
    };
    let first = line.lines().next()?;
    let body = first.trim_start().strip_prefix("- ")?.trim();
    if body.is_empty()
        // A bare reply-marker glyph has no operator-authored payload. It can
        // be left behind by a partially regenerated generated row, but must
        // never select the waiting item as if the operator answered it.
        || body == "▫️"
        || is_agent_doc_reply_entry(entries, index)
        || body.starts_with("**")
        || body.starts_with("%%")
        || body.starts_with('<')
        || body.starts_with('>')
        || body.starts_with("~~")
        || body.starts_with("&gt;")
        || is_action_item_followup(body)
        // `#treestatusquery`: a status query is answered by the binary, never
        // an answer to the item.
        || agent_doc_markdown_ast::tree_status_row::status_query_kind(body).is_some()
    {
        return None;
    }
    Some(body)
}

/// Whether an inert (`Freeform`) packet row is a struck operator answer
/// (`- ~~answer~~`): a consumed answer, never generated metadata (a struck
/// `~~**Response:** …~~` row) or a reply row.
pub fn is_struck_operator_freeform(entries: &[QueueEntry], index: usize) -> bool {
    let Some(QueueEntry::Freeform(line)) = entries.get(index) else {
        return false;
    };
    let Some(body) = line
        .lines()
        .next()
        .and_then(|first| first.trim_start().strip_prefix("- "))
        .map(str::trim)
    else {
        return false;
    };
    let Some(inner) = body
        .strip_prefix("~~")
        .and_then(|rest| rest.strip_suffix("~~"))
        .map(str::trim)
    else {
        return false;
    };
    !inner.is_empty()
        && !is_agent_doc_reply_entry(entries, index)
        && !is_action_item_followup(inner)
        && !inner.contains("<!-- agent-doc:")
        && !inner.contains("auto-struck")
        && !["**", "%%", "<", ">", "&gt;"]
            .iter()
            .any(|prefix| inner.starts_with(prefix))
}

/// Whether the waiting item at `head` has live operator-authored evidence.
pub fn has_operator_reply(entries: &[QueueEntry], head: usize) -> bool {
    packet_member_indexes(entries, head)
        .into_iter()
        .any(|index| match &entries[index] {
            QueueEntry::Prompt(prompt) => {
                classify_member(prompt) == WaitingMember::Operator
                    && !is_agent_doc_reply_entry(entries, index)
                    && !agent_doc_element_queue::struck_work_text(&prompt.text)
                        .trim()
                        .is_empty()
            }
            QueueEntry::Freeform(_) => operator_freeform_text(entries, index).is_some(),
            _ => false,
        })
}

/// The newest live operator reply the waiting item at `head` owns, as
/// `(index, text)` (`#nestleafselect`).
///
/// Newest is last in document order, the same reply the item's `**Next:**`
/// row names (`#waitingitemnext`). A struck (consumed) reply, generated
/// metadata, an offered choice, and an attempt row are not replies.
pub fn latest_operator_reply(entries: &[QueueEntry], head: usize) -> Option<(usize, String)> {
    packet_member_indexes(entries, head)
        .into_iter()
        .rev()
        .filter_map(|index| match &entries[index] {
            QueueEntry::Prompt(prompt)
                if classify_member(prompt) == WaitingMember::Operator
                    && !is_agent_doc_reply_entry(entries, index) =>
            {
                let reply = agent_doc_element_queue::struck_work_text(&prompt.text)
                    .trim()
                    .to_string();
                (!reply.is_empty() && !reply.starts_with("**")).then_some((index, reply))
            }
            QueueEntry::Freeform(_) => {
                operator_freeform_text(entries, index).map(|reply| (index, reply.to_string()))
            }
            _ => None,
        })
        .next()
}

/// Whether `prompt` is the waiting item's own attempt projected onto a
/// synthesized child row (`☑️ [#subagent:x#1] Resolve the open operator action
/// to complete the parent item.`): the claim belongs to the item itself.
pub fn is_item_attempt_projection(prompt: &QueuePrompt) -> bool {
    matches!(classify_member(prompt), WaitingMember::Attempt(_))
        && is_binary_follow_up(&prompt.text)
}

/// Whether the waiting item at `head` is selected: an operator reply selects
/// it, and the item's own attempt projected onto a child keeps it selected so
/// that attempt's claim stays live.
pub fn is_selected(entries: &[QueueEntry], head: usize) -> bool {
    has_operator_reply(entries, head)
        || packet_member_indexes(entries, head)
            .into_iter()
            .any(|index| {
                matches!(&entries[index], QueueEntry::Prompt(prompt)
                if is_item_attempt_projection(prompt))
            })
}

/// Whether a row the waiting item owns carries a worker attempt of its own
/// (an older binary dispatched an offered choice or a reply as separate
/// work). Until those attempts are reconciled the item is not selected again:
/// a new attempt on the item would duplicate work already reported.
pub fn awaits_reconciliation(entries: &[QueueEntry], head: usize) -> bool {
    packet_member_indexes(entries, head)
        .into_iter()
        .any(|index| {
            matches!(&entries[index], QueueEntry::Prompt(prompt)
            if matches!(classify_member(prompt), WaitingMember::Attempt(_))
                && !is_item_attempt_projection(prompt))
        })
}

/// Byte ranges of every waiting-item head line and its descendant lines in a
/// whole document. Stable-id admission skips queue nodes inside them.
pub fn waiting_tree_byte_ranges(content: &str) -> Vec<Range<usize>> {
    let mut lines = Vec::new();
    let mut offset = 0usize;
    for line in content.split_inclusive('\n') {
        lines.push((offset, line));
        offset += line.len();
    }
    let list_indent = |line: &str| {
        let trimmed = line.trim_start_matches([' ', '\t']);
        (trimmed.starts_with("- ") || trimmed.starts_with("* ") || trimmed.starts_with("+ "))
            .then(|| line.len() - trimmed.len())
    };
    let mut ranges = Vec::new();
    let mut index = 0usize;
    while index < lines.len() {
        let (start, line) = lines[index];
        let Some(indent) = list_indent(line).filter(|_| line.contains(WAITING_ON_YOU_ITEM_MARKER))
        else {
            index += 1;
            continue;
        };
        let mut end_index = index + 1;
        while end_index < lines.len() {
            let candidate = lines[end_index].1;
            let trimmed = candidate.trim_start();
            if trimmed.starts_with("<!-- agent:") || trimmed.starts_with("<!-- /agent:") {
                break;
            }
            if list_indent(candidate).is_some_and(|other| other <= indent) {
                break;
            }
            end_index += 1;
        }
        let end = lines.get(end_index).map_or(content.len(), |(at, _)| *at);
        ranges.push(start..end);
        index += 1;
    }
    ranges
}

/// Normalize the packets of every waiting item in one queue body.
///
/// Older binaries treated packet rows as ordinary queue leaves. This removes
/// only binary projection from them: a `📥` pending prefix (no claim exists
/// behind it) and an unclaimed, childless legacy follow-up row. Operator text,
/// worker attempts, and every inert row are left byte-for-byte.
pub fn normalize_waiting_packets(entries: &[QueueEntry]) -> Option<Vec<QueueEntry>> {
    let mut out = Vec::with_capacity(entries.len());
    let mut changed = false;
    for (index, entry) in entries.iter().enumerate() {
        if !is_packet_row(entries, index) {
            out.push(entry.clone());
            continue;
        }
        let QueueEntry::Prompt(prompt) = entry else {
            out.push(entry.clone());
            continue;
        };
        let childless = subtree_end(entries, index) == index + 1;
        if childless
            && is_binary_follow_up(&prompt.text)
            && owner_projection(&prompt.text).is_none()
            && matches!(
                lifecycle_marker(&prompt.text),
                None | Some(QueueLifecycleMarker::Pending | QueueLifecycleMarker::Seen)
            )
        {
            changed = true;
            continue;
        }
        if matches!(
            lifecycle_marker(&prompt.text),
            Some(QueueLifecycleMarker::Pending | QueueLifecycleMarker::Seen)
        ) && owner_projection(&prompt.text).is_none()
            && let Some(stripped) =
                agent_doc_document::queue_projection::strip_in_progress_marker_for_display(
                    &prompt.text,
                )
        {
            let mut next = prompt.clone();
            next.text = stripped;
            out.push(QueueEntry::Prompt(next));
            changed = true;
            continue;
        }
        out.push(entry.clone());
    }
    changed.then_some(out)
}

/// Normalized text of one row for duplicate detection: the work text without
/// strike wrappers, attempt projection, `[#id]` references, or `⟦...⟧`
/// annotations.
fn graft_row_key(line: &str) -> Option<String> {
    let body = line.trim_start().strip_prefix("- ")?;
    let mut work = agent_doc_element_queue::struck_work_text(body).trim();
    work = work
        .strip_prefix("~~")
        .and_then(|inner| inner.strip_suffix("~~"))
        .unwrap_or(work);
    let work = agent_doc_element_queue::strip_attempt_projection_prefix(work);
    let mut out = String::with_capacity(work.len());
    let mut rest = work;
    loop {
        let next = [rest.find("[#"), rest.find('⟦')]
            .into_iter()
            .flatten()
            .min();
        let Some(at) = next else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..at]);
        let close = if rest[at..].starts_with("[#") {
            "]"
        } else {
            "⟧"
        };
        match rest[at..].find(close) {
            Some(end) => rest = &rest[at + end + close.len()..],
            None => {
                out.push_str(&rest[at..]);
                break;
            }
        }
    }
    let key = out.split_whitespace().collect::<Vec<_>>().join(" ");
    (!key.is_empty()).then_some(key)
}

fn line_list_indent(line: &str) -> Option<usize> {
    let trimmed = line.trim_start_matches([' ', '\t']);
    (trimmed.starts_with("- ") || trimmed.starts_with("* ") || trimmed.starts_with("+ "))
        .then(|| line.len() - trimmed.len())
}

fn line_body(line: &str) -> &str {
    line.trim_start()
        .strip_prefix("- ")
        .unwrap_or(line.trim_start())
        .trim_end()
}

/// A generated bold-label row (`**label**: effect`, `**Request**: [#id]`,
/// `**Closed by:** ...`, `**Choices:**`), never operator text.
fn is_generated_label_row(line: &str) -> bool {
    line_list_indent(line).is_some() && line_body(line).starts_with("**")
}

fn request_row_id(line: &str) -> Option<String> {
    let rest = line_body(line).strip_prefix("**Request**: [#")?;
    rest.split_once(']').map(|(id, _)| id.to_ascii_lowercase())
}

/// `#closedbygraft`: remove the verbatim re-copies an older binary grafted
/// into `**Closed by:**` back-references.
///
/// Before `#waitingpacketowner`, a back-reference under every row a response
/// closed carried a `**Choices:**` block, re-copying the options of whatever
/// decision the response recorded. A single answer therefore left the same
/// option list repeated under its siblings (the Craig access and ADR 0046
/// options under `tdsdkreleaseapp`). The generator no longer does this; this
/// pass removes what it left behind.
///
/// Within one waiting item, a child of such a Choices block is removed only
/// when its whole subtree is generated label rows and its text duplicates a
/// row the item shows elsewhere. A block left holding only `**Request**` rows
/// for requests that are no longer open (or nothing) goes too. Any row with
/// operator text beneath it (`~~pick~~`), any unique option, and an open
/// request's answer surface stay byte-for-byte.
pub fn strip_closed_by_choice_grafts(body: &str, open_ids: &HashSet<String>) -> Option<String> {
    let ranges = waiting_tree_byte_ranges(body);
    let outermost = ranges
        .iter()
        .filter(|range| {
            !ranges.iter().any(|other| {
                other != *range && other.start <= range.start && range.end <= other.end
            })
        })
        .cloned()
        .collect::<Vec<_>>();
    let mut out = body.to_string();
    let mut changed = false;
    for range in outermost.into_iter().rev() {
        if let Some(cleaned) = strip_grafts_in_item(&body[range.clone()], open_ids) {
            out.replace_range(range, &cleaned);
            changed = true;
        }
    }
    changed.then_some(out)
}

fn strip_grafts_in_item(item: &str, open_ids: &HashSet<String>) -> Option<String> {
    let lines = item.split_inclusive('\n').collect::<Vec<_>>();
    let subtree_end = |start: usize| {
        let Some(own) = line_list_indent(lines[start]) else {
            return start + 1;
        };
        (start + 1..lines.len())
            .find(|index| line_list_indent(lines[*index]).is_some_and(|indent| indent <= own))
            .unwrap_or(lines.len())
    };
    let mut drop = vec![false; lines.len()];
    let mut index = 0usize;
    while index < lines.len() {
        let line = lines[index];
        let is_closed_by =
            line_list_indent(line).is_some() && line_body(line).starts_with("**Closed by:** [#r-");
        if !is_closed_by {
            index += 1;
            continue;
        }
        let Some(choices) = (index + 1..subtree_end(index)).find(|candidate| {
            line_list_indent(lines[*candidate]).is_some()
                && line_body(lines[*candidate]) == "**Choices:**"
        }) else {
            index += 1;
            continue;
        };
        let block_end = subtree_end(choices);
        let outside_keys = lines
            .iter()
            .enumerate()
            .filter(|(at, _)| *at < choices || *at >= block_end)
            .filter_map(|(_, line)| graft_row_key(line))
            .collect::<HashSet<_>>();
        let mut children = Vec::new();
        let mut child = choices + 1;
        while child < block_end {
            if line_list_indent(lines[child]).is_none() {
                child += 1;
                continue;
            }
            let end = subtree_end(child).min(block_end);
            children.push(child..end);
            child = end;
        }
        let mut kept = Vec::new();
        for range in &children {
            let generated_only = lines[range.clone()]
                .iter()
                .all(|line| line.trim().is_empty() || is_generated_label_row(line));
            let head = lines[range.start];
            let duplicate = request_row_id(head).is_none()
                && graft_row_key(head).is_some_and(|key| outside_keys.contains(&key));
            if generated_only && duplicate {
                drop[range.clone()].fill(true);
            } else {
                kept.push(range.clone());
            }
        }
        let removed_any = kept.len() < children.len();
        let only_closed_requests = kept.iter().all(|range| {
            range.len() == 1
                && request_row_id(lines[range.start]).is_some_and(|id| !open_ids.contains(&id))
        });
        if removed_any && only_closed_requests {
            drop[choices..block_end].fill(true);
        }
        index = block_end.max(index + 1);
    }
    if !drop.iter().any(|dropped| *dropped) {
        return None;
    }
    Some(
        lines
            .iter()
            .zip(drop)
            .filter(|(_, dropped)| !dropped)
            .map(|(line, _)| *line)
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document_queue;

    fn entries(body: &str) -> Vec<QueueEntry> {
        document_queue::parse(body).unwrap()
    }

    const TREE: &str = concat!(
        "- ### Waiting on you — answer by adding a child line under an item <!-- agent-doc:waiting-on-you -->\n",
        "  - [#alpha] Choose the alpha owner. <!-- agent-doc:waiting-item -->\n",
        "    - **Response:** Choose the alpha owner. ▫️\n",
        "      - **Next actions:** ▫️\n",
        "        - **Action:** Choose the alpha owner. ▫️\n",
        "          - 📥 commit + integrate + push [#q-111111111111]\n",
        "    - 📥 Complete the remaining work for the parent item. ⟦effect:3⟧ [#q-222222222222]\n",
        "    - [#beta] Nested sibling item. <!-- agent-doc:waiting-item -->\n",
        "      - Is this moot?\n",
        "  - [#gamma] Approve the release. <!-- agent-doc:waiting-item -->\n",
        "    - ☑️ [#subagent:gamma#1] Resolve the open operator action to complete the parent item. [#gamma]\n",
    );

    #[test]
    fn packet_rows_belong_to_their_nearest_waiting_item() {
        let parsed = entries(TREE);
        let index_of = |needle: &str| {
            parsed
                .iter()
                .position(|entry| match entry {
                    QueueEntry::Prompt(prompt) | QueueEntry::Completed(prompt) => {
                        prompt.text.contains(needle)
                    }
                    QueueEntry::Freeform(line) => line.contains(needle),
                    _ => false,
                })
                .unwrap()
        };
        let alpha = index_of("[#alpha]");
        let beta = index_of("[#beta]");
        let reply = index_of("commit + integrate");
        let moot = index_of("Is this moot?");
        assert_eq!(waiting_owner(&parsed, reply), Some(alpha));
        assert_eq!(waiting_owner(&parsed, moot), Some(beta));
        assert_eq!(waiting_owner(&parsed, beta), Some(beta));
        assert!(is_packet_row(&parsed, reply));
        assert!(!is_packet_row(&parsed, alpha));
        assert!(
            !packet_member_indexes(&parsed, alpha).contains(&moot),
            "a nested item's packet is never grafted onto its parent"
        );
        assert!(has_operator_reply(&parsed, alpha));
        assert!(has_operator_reply(&parsed, beta));
        let gamma = index_of("[#gamma] Approve");
        assert!(
            !has_operator_reply(&parsed, gamma),
            "a worker attempt row is not an operator answer"
        );
        assert!(
            is_selected(&parsed, gamma),
            "the item's own projected attempt keeps its claim live"
        );
        assert!(!awaits_reconciliation(&parsed, gamma));
    }

    #[test]
    fn a_bare_reply_marker_is_not_an_operator_answer() {
        let parsed = entries(concat!(
            "- ### Waiting on you <!-- agent-doc:waiting-on-you -->\n",
            "  - [#pick] Pick a release channel. <!-- agent-doc:waiting-item -->\n",
            "    - **Choices:** ▫️\n",
            "      - **stable**: publish stable ▫️\n",
            "        - ▫️\n",
        ));
        let head = parsed
            .iter()
            .position(is_waiting_item_head)
            .expect("waiting item head");
        let marker = parsed
            .iter()
            .position(|entry| {
                matches!(entry, QueueEntry::Prompt(prompt) if prompt.text.trim() == "▫️")
                    || matches!(entry, QueueEntry::Freeform(line) if line.trim() == "- ▫️")
            })
            .expect("bare marker row");

        if matches!(parsed[marker], QueueEntry::Freeform(_)) {
            assert_eq!(operator_freeform_text(&parsed, marker), None);
        } else {
            let QueueEntry::Prompt(prompt) = &parsed[marker] else {
                unreachable!()
            };
            assert_eq!(classify_member(prompt), WaitingMember::BinaryFollowUp);
        }
        assert!(!has_operator_reply(&parsed, head));
        assert!(!is_selected(&parsed, head));
    }

    /// A follow-up nested under the waiting item that produced it stays in
    /// that tree and is not decision evidence.
    #[test]
    fn an_action_item_followup_inside_a_waiting_packet_is_not_an_operator_answer() {
        let parsed = entries(concat!(
            "- ### Waiting on you <!-- agent-doc:waiting-on-you -->\n",
            "  - [#pick] Pick a release channel. <!-- agent-doc:waiting-item -->\n",
            "    - ☑️ [#subagent:pick#1] pick: stable\n",
            "    - follow up on an action item from queue item “pick: stable”: publish the channel\n",
        ));
        let head = parsed
            .iter()
            .position(is_waiting_item_head)
            .expect("waiting item head");
        let follow = parsed
            .iter()
            .position(|entry| {
                matches!(entry, QueueEntry::Prompt(prompt) if prompt.text.contains("follow up on an action item"))
            })
            .expect("follow-up row");
        let QueueEntry::Prompt(prompt) = &parsed[follow] else {
            panic!("follow-up must parse as a prompt, not freeform operator text");
        };
        assert_eq!(classify_member(prompt), WaitingMember::BinaryFollowUp);
        assert!(!has_operator_reply(&parsed, head));
        assert!(!is_selected(&parsed, head));
    }

    #[test]
    fn normalization_strips_pending_projection_and_drops_phantom_follow_ups() {
        let parsed = entries(TREE);
        let normalized = normalize_waiting_packets(&parsed).expect("packet rows were polluted");
        let body = document_queue::render(&normalized);
        assert!(
            body.contains("          - commit + integrate + push [#q-111111111111]\n"),
            "{body}"
        );
        assert!(!body.contains("Complete the remaining work"), "{body}");
        assert!(
            body.contains("Resolve the open operator action to complete the parent item. [#gamma]"),
            "a claimed attempt row is never removed: {body}"
        );
        assert!(normalize_waiting_packets(&normalized).is_none());
    }

    #[test]
    fn byte_ranges_cover_waiting_heads_and_their_descendants() {
        let doc = format!("<!-- agent:queue -->\n{TREE}- ordinary work\n<!-- /agent:queue -->\n");
        let ranges = waiting_tree_byte_ranges(&doc);
        let covered = |needle: &str| {
            let at = doc.find(needle).unwrap();
            ranges.iter().any(|range| range.contains(&at))
        };
        assert!(covered("commit + integrate"));
        assert!(covered("[#alpha]"));
        assert!(covered("Is this moot?"));
        assert!(!covered("ordinary work"));
        assert!(!covered("Waiting on you"));
    }

    #[test]
    fn stable_id_admission_never_reaches_a_waiting_packet() {
        let doc = concat!(
            "<!-- agent:queue id=\"main\" -->\n",
            "- ### Waiting on you — answer by adding a child line under an item <!-- agent-doc:waiting-on-you -->\n",
            "  - [#alpha] Choose the alpha owner. <!-- agent-doc:waiting-item -->\n",
            "    - **Response:** Choose the alpha owner. ▫️\n",
            "      - commit + integrate + push\n",
            "- ordinary work\n",
            "<!-- /agent:queue -->\n",
        );
        let projected = crate::prompt_identity::project(doc, "fixture");
        let admitted = projected
            .assignments
            .iter()
            .map(|assignment| assignment.source_text.as_str())
            .collect::<Vec<_>>();
        assert_eq!(admitted, vec!["ordinary work"]);
        assert!(
            projected
                .content
                .contains("      - commit + integrate + push\n")
        );
    }

    #[test]
    fn settling_never_strikes_or_extends_a_waiting_item() {
        let parsed = entries(concat!(
            "- [#alpha] Choose the alpha owner. <!-- agent-doc:waiting-item -->\n",
            "  - ~~approved~~\n",
            "- 🙋 [#beta] Approve the release. <!-- agent-doc:waiting-item -->\n",
            "  - ~~looks good~~\n",
        ));
        let open = std::collections::HashSet::from(["alpha".to_string(), "beta".to_string()]);
        assert!(
            document_queue::settle_inert_group_parents(&parsed, &open).is_none(),
            "a waiting item is closed by its Todo, never by settling its packet"
        );
    }

    #[test]
    fn the_open_todo_gate_on_a_waiting_head_is_a_fixed_point_across_passes() {
        let body = concat!(
            "- [#yeja] Choose the project-root policy. <!-- agent-doc:waiting-item -->\n",
            "  - **Response:** Choose the project-root policy. ▫️\n",
        );
        let open = std::collections::HashSet::from(["yeja".to_string()]);
        let gate = |body: &str| {
            document_queue::project_prompt_operator_actions(body, &[], &open)
                .unwrap()
                .map_or_else(|| body.to_string(), |(projected, _)| projected)
        };
        let lifecycle = |body: &str| {
            let parsed = entries(body);
            let targets = parsed
                .iter()
                .filter_map(|entry| match entry {
                    QueueEntry::Prompt(prompt) => Some(document_queue::QueueRowProjection {
                        identity: None,
                        text: prompt.text.clone(),
                        marker: QueueLifecycleMarker::Pending,
                        owner: None,
                        blockers: Vec::new(),
                    }),
                    _ => None,
                })
                .collect::<Vec<_>>();
            document_queue::set_prompt_runtime_projections(&parsed, &targets).map_or_else(
                || body.to_string(),
                |marked| document_queue::render(&marked),
            )
        };
        let once = lifecycle(&gate(body));
        assert!(
            once.contains(
                "🙋 [#yeja] Choose the project-root policy. <!-- agent-doc:waiting-item -->\n"
            ),
            "{once}"
        );
        assert_eq!(
            lifecycle(&gate(&once)),
            once,
            "the Todo id never moves to the tail"
        );
    }

    /// `#waitingheadingpending`: the one heading predicate sees through every
    /// projection a stale pass can paint, and rejects a quoted echo.
    #[test]
    fn waiting_on_you_root_is_recognized_whatever_marker_it_carries() {
        let root = "Waiting on you \u{2014} answer by adding a child line under an item <!-- agent-doc:waiting-on-you -->";
        for text in [
            root.to_string(),
            format!("📥 {root}"),
            format!("🚧 [#subagent:waithead#1] {root}"),
            format!("🙋 📥 {root}"),
            format!("- ### 📥 {root}"),
            format!("- ### {root}"),
            format!("### 📥 {root}"),
            "Waiting on you \u{2014} answer by adding a child line under an item [#q-0123456789ab] <!-- agent-doc:waiting-on-you -->".to_string(),
            "Waiting on you \u{2014} answer by adding a child line under an item".to_string(),
            "📥 Waiting on you <!-- agent-doc:waiting-on-you -->".to_string(),
        ] {
            assert!(is_waiting_on_you_root_text(&text), "{text}");
        }
        for text in [
            format!("&gt; **Queue prompt:** {root}: echo"),
            format!("> {root}"),
            format!("**Queue prompt:** {root}"),
            "Waiting on you".to_string(),
            format!("do [#waitingheadingpending] '- ### {root}'"),
            "📥 fix the flaky test".to_string(),
        ] {
            assert!(!is_waiting_on_you_root_text(&text), "{text}");
        }
    }
}
