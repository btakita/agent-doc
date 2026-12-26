//! Read-only queue tree view (`#queuetreeview`).
//!
//! `agent-doc queue tree FILE` and the editor plugins' gutter icons read one
//! projection of every queue component: one node per queue row (and per live
//! operator answer typed inside a waiting item's packet), each with one derived
//! state, plus a summary that counts the states.
//!
//! The states come from the same binary-owned projections the closeout renders
//! into the document: a struck row is done, a lifecycle prefix names the attempt
//! phase, and a Waiting-on-you head carries the state and roll-up that
//! [`crate::waiting_status`] derives from its packet. Generated packet metadata
//! (Response, Next, Choices labels) is not a node; it is folded under its item.
//!
//! This module is pure: it reads a document string and never writes one.

use std::collections::HashSet;

use agent_doc_document::queue_projection::{QueueLifecycleMarker, lifecycle_marker};
use agent_doc_element::element;
/// Re-exported so editor surfaces share the parser's queue pre-check
/// (`#treestatusquery`).
pub use agent_doc_element::element::may_contain_queue_component;
use serde::Serialize;

use crate::document_queue::{self, QueueEntry};
use crate::waiting_packet::{self, WaitingMember};
use crate::waiting_status::{self, WaitingState};

/// The derived state of one queue tree node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum QueueNodeState {
    /// The operator owes the next step (an open ask, a `🙋` gate, or a
    /// waiting item whose packet is fully closed and only its Todo is open).
    WaitingOnYou,
    /// The operator answered a waiting item; no attempt picked it up yet.
    Answered,
    /// A worker attempt is claimed or running.
    Running,
    /// A worker reported; the coordinator still has to integrate and close it.
    NeedsIntegration,
    /// The attempt was lost before it reported.
    Lost,
    /// Completion evidence exists but is not yet reconciled to an attempt.
    Reconciling,
    /// Held behind open prerequisite work.
    Blocked,
    /// Seen glyph `👀`: the prompt is seen and prepare has not emitted it.
    Seen,
    /// Queued for pickup (`📥`).
    Pending,
    /// A live row with no projected state yet.
    Open,
    Skipped,
    Unknown,
    /// An operator answer typed inside a waiting item's packet.
    Reply,
    /// An offered choice that drifted out of its inert Choices block.
    Choice,
    /// A legacy binary follow-up row inside a waiting packet.
    FollowUp,
    /// Struck: closed.
    Done,
    /// The binary-owned Waiting-on-you root. Not counted as an item.
    Group,
}

/// Summary order: what the operator acts on first.
const SUMMARY_ORDER: [QueueNodeState; 16] = [
    QueueNodeState::Done,
    QueueNodeState::WaitingOnYou,
    QueueNodeState::Answered,
    QueueNodeState::Running,
    QueueNodeState::NeedsIntegration,
    QueueNodeState::Lost,
    QueueNodeState::Reconciling,
    QueueNodeState::Blocked,
    QueueNodeState::Seen,
    QueueNodeState::Pending,
    QueueNodeState::Open,
    QueueNodeState::Skipped,
    QueueNodeState::Unknown,
    QueueNodeState::Reply,
    QueueNodeState::Choice,
    QueueNodeState::FollowUp,
];

impl QueueNodeState {
    /// Node label (`needs integration`).
    pub fn label(self) -> &'static str {
        match self {
            Self::WaitingOnYou => "waiting on you",
            Self::Answered => "answered",
            Self::Running => "running",
            Self::NeedsIntegration => "needs integration",
            Self::Lost => "lost",
            Self::Reconciling => "reconciling",
            Self::Blocked => "blocked",
            Self::Seen => "seen",
            Self::Pending => "pending",
            Self::Open => "open",
            Self::Skipped => "skipped",
            Self::Unknown => "unknown",
            Self::Reply => "reply",
            Self::Choice => "choice",
            Self::FollowUp => "follow-up",
            Self::Done => "done",
            Self::Group => "group",
        }
    }

    /// Summary label for a count (`4 need integration`, `2 replies`).
    pub fn summary_label(self, count: usize) -> &'static str {
        let plural = count != 1;
        match self {
            Self::NeedsIntegration if plural => "need integration",
            Self::Reply if plural => "replies",
            Self::Choice if plural => "choices",
            Self::FollowUp if plural => "follow-ups",
            other => other.label(),
        }
    }

    /// Whether the node is closed (its subtree folds in an editor).
    pub fn is_closed(self) -> bool {
        self == Self::Done
    }

    fn of_marker(marker: QueueLifecycleMarker) -> Self {
        match marker {
            QueueLifecycleMarker::Seen => Self::Seen,
            QueueLifecycleMarker::Pending => Self::Pending,
            QueueLifecycleMarker::Blocked => Self::Blocked,
            QueueLifecycleMarker::Claimed | QueueLifecycleMarker::Running => Self::Running,
            QueueLifecycleMarker::Reported | QueueLifecycleMarker::LostReported => {
                Self::NeedsIntegration
            }
            QueueLifecycleMarker::Lost
            | QueueLifecycleMarker::LostClaimed
            | QueueLifecycleMarker::LostRunning => Self::Lost,
            QueueLifecycleMarker::Reconciling => Self::Reconciling,
            QueueLifecycleMarker::Unknown => Self::Unknown,
            QueueLifecycleMarker::Skipped => Self::Skipped,
            QueueLifecycleMarker::AwaitingOperator => Self::WaitingOnYou,
        }
    }
}

/// A waiting item's roll-up (`you · agent · done`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct WaitingRollup {
    pub you: usize,
    pub agent: usize,
    pub done: usize,
}

/// One node of the read-only queue tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QueueTreeNode {
    /// 1-based document line of the row.
    pub line: usize,
    /// 1-based last document line of the row's subtree (inclusive). An editor
    /// folds `line + 1 ..= end_line` for a closed node.
    pub end_line: usize,
    /// Nesting depth among nodes (0 for a top-level queue row).
    pub depth: usize,
    /// The queue component's `id` attribute, or its marker name.
    pub queue: String,
    pub state: QueueNodeState,
    /// The glyph an editor gutter shows for the state.
    pub glyph: String,
    /// One line of work text, with binary projection stripped.
    pub text: String,
    /// The same first line, not truncated: what guidance quotes as the row's
    /// short readable text ([`RowRef::label`]).
    #[serde(skip)]
    pub full_text: String,
    /// The row's own `[#id]`, when it has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Claim join key (`#servequeuetree`): the same string
    /// [`agent_doc_element_queue::QueueItemIdentity::join_key`] produces for
    /// this row's prompt. `queue-id:q-…`, `id:…`, or `text:…`. Absent when
    /// the row has no prompt text. A reader joins a claim on this key and
    /// does not compare `id` (the first tag) or the truncated `text`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queue_id: Option<String>,
    /// Whether the node is closed (`state == done`).
    pub closed: bool,
    /// Whether the node is a Waiting-on-you item head.
    pub waiting_item: bool,
    /// The waiting item's roll-up, for a live waiting head.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rollup: Option<WaitingRollup>,
    /// `#answerack`: a waiting head whose own `agent:todo` item is still open.
    /// A struck copy of it is not deletable: the Todo it projects is open.
    #[serde(skip)]
    pub todo_open: bool,
    /// Prose list rows owned by a tracked command's folded span.
    #[serde(skip)]
    context_rows: usize,
    /// `#treefinish`: why this live row no longer keeps its tree alive, when
    /// its work is carried elsewhere or already done by agent-doc itself.
    #[serde(skip)]
    pub resolution: Option<RowResolution>,
    /// `#treefinish`: the row's own `**Response [#r-…]**` child says work
    /// remains (its `**State:**` is not `Complete.`). A struck row whose
    /// response still lists open action items is not finished.
    #[serde(skip)]
    pub response_open: bool,
    /// `#gatereplyclose`: the row's own `**Response [#r-…]**` child records
    /// `**State:** Complete.`.
    #[serde(skip)]
    pub response_complete: bool,
    /// `#gatereplyclose` / `#gatenext`: for a live operator gate whose nested
    /// rows are all struck operator replies with complete responses, what
    /// those replies settled ([`crate::gate_reply`]).
    #[serde(skip)]
    pub gate_replies: Option<crate::gate_reply::GateReplies>,
    /// `#answeredentry`: the row's Remaining entry carries a live answer the
    /// agent is still working (`#answeredentry`). The next step is the
    /// agent's, so the row is not the operator's loose end, though it still
    /// keeps its tree alive.
    #[serde(skip)]
    pub answer_pending: bool,
    /// The row's own `📥` is hidden because this parent is context, not a
    /// leaf inbox. The tree view shows open context; the marker still holds
    /// the tree open, so hiding the icon does not strike the row.
    #[serde(skip)]
    projected_inbox: bool,
    /// The gutter icon's tooltip: the state label, then the roll-up of a live
    /// waiting head (`waiting on you · you 1 · agent 0 · done 2`). Editors show
    /// it verbatim so every plugin words a node the same way.
    pub tooltip: String,
    /// Why a row is held, including the next action on an open prompt blocker.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hold: Option<String>,
    /// The live review's exact next action, detached from the prompt text.
    #[serde(skip)]
    pub(crate) blocker_next: Option<String>,
    /// Last line of the prompt itself, before any child metadata.
    #[serde(skip)]
    pub(crate) prompt_end_line: usize,
}

/// One state and how many nodes carry it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QueueTreeCount {
    pub state: QueueNodeState,
    pub count: usize,
}

/// Why a live queue row no longer keeps its tree alive (`#treefinish`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowResolution {
    /// A nested follow-up row whose action item a top-level row elsewhere in
    /// the same queue carries: the work was delegated to that row.
    Delegated,
    /// An operator follow-up row asking to clean up one of agent-doc's own
    /// document artifacts that self-repair already removed
    /// (`#selfrepaircleanup`).
    SelfRepaired,
    /// `#answeredentry`: a row a response's Remaining entry stands for, whose
    /// entry the operator answered with a row that is now struck and finished
    /// (`#answeredentry`): the response's tally already counts it done.
    Answered,
    /// `#gatereplyclose`: an operator gate (`🙋` / `[operator-verify]`) whose
    /// operator reply under it is struck with a `Complete.` response and is
    /// itself an answer, not a question ([`crate::gate_reply`]): the ask is
    /// settled, so the gate closes with its tree.
    GateAnswered,
    /// `#taskcomplete`: a third-party wait whose nested rows are all finished.
    /// The named person is not asked again here. The next sync strikes the
    /// row (`🗑️`) and prompts an agent to check the queue tree
    /// ([`crate::gate_reply`]).
    ThirdPartySettled,
}

/// Counts over the listed nodes (group nodes excluded).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QueueTreeSummary {
    pub items: usize,
    pub counts: Vec<QueueTreeCount>,
}

impl QueueTreeSummary {
    pub(crate) fn of(nodes: &[QueueTreeNode]) -> Self {
        let counted = nodes
            .iter()
            .filter(|node| node.state != QueueNodeState::Group)
            .collect::<Vec<_>>();
        let counts = SUMMARY_ORDER
            .iter()
            .filter_map(|state| {
                let count = counted.iter().filter(|node| node.state == *state).count();
                (count > 0).then_some(QueueTreeCount {
                    state: *state,
                    count,
                })
            })
            .collect();
        Self {
            items: counted.len(),
            counts,
        }
    }

    /// `24 items: 9 done · 6 waiting on you · 3 running · 4 need integration`.
    pub fn line(&self) -> String {
        let noun = if self.items == 1 { "item" } else { "items" };
        if self.counts.is_empty() {
            return format!("{} {noun}", self.items);
        }
        let parts = self
            .counts
            .iter()
            .map(|count| format!("{} {}", count.count, count.state.summary_label(count.count)))
            .collect::<Vec<_>>();
        format!("{} {noun}: {}", self.items, parts.join(" · "))
    }
}

/// The read-only queue tree of one document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QueueTree {
    pub summary: QueueTreeSummary,
    pub nodes: Vec<QueueTreeNode>,
}

/// What to include.
#[derive(Debug, Clone, Default)]
pub struct QueueTreeOptions {
    /// Only the node matching this item (`#id`, `do [#id]`, `id`, or text) and
    /// its subtree.
    pub item: Option<String>,
    /// Drop closed nodes together with their subtrees.
    pub open_only: bool,
}

const DONE_GLYPH: &str = "✓";
const OPEN_GLYPH: &str = "·";
const REPLY_GLYPH: &str = "↳";
const CHOICE_GLYPH: &str = "◇";
const GROUP_GLYPH: &str = "▾";
const TEXT_LIMIT: usize = 100;

fn glyph(state: QueueNodeState, marker: Option<QueueLifecycleMarker>) -> String {
    if let Some(marker) = marker {
        return marker.prefix().to_string();
    }
    match state {
        QueueNodeState::Done => DONE_GLYPH.to_string(),
        QueueNodeState::WaitingOnYou => {
            agent_doc_document::queue_projection::operator_action_marker().to_string()
        }
        QueueNodeState::Reply | QueueNodeState::FollowUp => REPLY_GLYPH.to_string(),
        QueueNodeState::Choice => CHOICE_GLYPH.to_string(),
        QueueNodeState::Group => GROUP_GLYPH.to_string(),
        QueueNodeState::Answered => QueueLifecycleMarker::Pending.prefix().to_string(),
        _ => OPEN_GLYPH.to_string(),
    }
}

/// One line of display text: the work text without projection prefixes, the
/// waiting status token, hidden markers, or trailing effect annotations.
fn display_text(raw: &str) -> String {
    truncate(&full_display_text(raw), TEXT_LIMIT)
}

/// [`display_text`] without the length bound.
fn full_display_text(raw: &str) -> String {
    let first = raw.lines().next().unwrap_or_default();
    let work = agent_doc_element_queue::struck_work_text(first);
    let work = waiting_status::without_status_token(work);
    let mut text = strip_html_comments(&work);
    text = strip_effect_annotations(&text);
    let text = text.trim();
    let text = text
        .strip_prefix("~~")
        .and_then(|inner| inner.strip_suffix("~~"))
        .unwrap_or(text)
        .trim();
    // `#treetopglyph`: a struck row's tree glyph sits inside its strike.
    agent_doc_element_queue::split_leading_tree_indicators(text)
        .1
        .to_string()
}

fn strip_html_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("<!--") {
        out.push_str(&rest[..at]);
        match rest[at..].find("-->") {
            Some(end) => rest = &rest[at + end + 3..],
            None => {
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn strip_effect_annotations(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("⟦effect:") {
        out.push_str(&rest[..at]);
        match rest[at..].find('⟧') {
            Some(end) => rest = &rest[at + end + '⟧'.len_utf8()..],
            None => {
                out.push_str(&rest[at..]);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let mut out = text.chars().take(limit - 1).collect::<String>();
    out.push('…');
    out
}

/// The claim join key of one queue row, from the prompt text the claim
/// ledger keys on. Empty rows have none.
fn queue_row_join_key(raw: &str) -> Option<String> {
    if raw.trim().is_empty() {
        return None;
    }
    Some(agent_doc_element_queue::queue_prompt_stable_identity(raw).join_key())
}

fn own_id(text: &str) -> Option<String> {
    let work = waiting_status::without_status_token(agent_doc_element_queue::struck_work_text(
        text.lines().next().unwrap_or_default(),
    ));
    let work = work.trim().trim_start_matches("~~");
    // `#treetopglyph`: a struck row's tree glyph sits inside its strike.
    let work = agent_doc_element_queue::split_leading_tree_indicators(work).1;
    // `#followupshorttitle`: a follow-up row leads with its origin's id. The
    // row's own id is its binary-admitted `[#q-…]`, not the origin's.
    if agent_doc_element_queue::followup_origin_reference(work).is_some() {
        return agent_doc_element_queue::queue_prompt_stable_id(work);
    }
    document_queue::queue_prompt_reference_ids(work)
        .into_iter()
        .next()
        .map(|id| id.to_ascii_lowercase())
}

/// The tooltip an editor gutter icon shows for a node.
fn node_tooltip(state: QueueNodeState, rollup: Option<WaitingRollup>) -> String {
    match rollup {
        Some(rollup) => format!(
            "{} · you {} · agent {} · done {}",
            state.label(),
            rollup.you,
            rollup.agent,
            rollup.done
        ),
        None => state.label().to_string(),
    }
}

/// The 1-based line of every byte offset of one document, by binary search
/// over its newlines: [`line_of`] without rescanning the document per call
/// (`#incrementalreconcile`).
pub(crate) struct LineIndex {
    newlines: Vec<usize>,
}

impl LineIndex {
    pub(crate) fn new(document: &str) -> Self {
        Self {
            newlines: document
                .bytes()
                .enumerate()
                .filter_map(|(at, byte)| (byte == b'\n').then_some(at))
                .collect(),
        }
    }

    /// [`line_of`] of `offset` in the indexed document.
    pub(crate) fn line_of(&self, offset: usize) -> usize {
        self.newlines.partition_point(|&at| at < offset) + 1
    }
}

pub(crate) fn line_of(document: &str, offset: usize) -> usize {
    document[..offset.min(document.len())]
        .bytes()
        .filter(|byte| *byte == b'\n')
        .count()
        + 1
}

/// State of one live (unstruck) row outside any waiting packet.
fn live_row_state(text: &str) -> (QueueNodeState, Option<QueueLifecycleMarker>) {
    if let Some(marker) = lifecycle_marker(text) {
        return (QueueNodeState::of_marker(marker), Some(marker));
    }
    if agent_doc_document::queue_projection::owner_projection(text).is_some() {
        return (QueueNodeState::Running, None);
    }
    let operator_action = agent_doc_document::queue_projection::operator_action_marker();
    if !operator_action.is_empty() && text.trim_start().starts_with(operator_action) {
        return (QueueNodeState::WaitingOnYou, None);
    }
    (QueueNodeState::Open, None)
}

fn waiting_head_state(state: &WaitingState) -> (QueueNodeState, Option<QueueLifecycleMarker>) {
    match state {
        WaitingState::Attempt(marker) => (QueueNodeState::of_marker(*marker), Some(*marker)),
        WaitingState::Operator | WaitingState::Complete | WaitingState::Done => {
            (QueueNodeState::WaitingOnYou, None)
        }
        WaitingState::Answered => (QueueNodeState::Answered, None),
    }
}

/// Generated `**Label:** value` metadata, or a quoted `> ...` echo, inside
/// a waiting packet: neither is an operator answer.
fn is_generated_packet_text(text: &str) -> bool {
    let text = text.trim_start();
    text.starts_with("**") || text.starts_with("&gt;") || text.starts_with('>')
}

/// The binary-owned root row (`#waitingheadingpending`): the shared
/// [`waiting_packet::is_waiting_on_you_root_text`] predicate, so a stale
/// marker on the heading never makes it a live row here either.
fn is_waiting_root_line(line: &str) -> bool {
    waiting_packet::is_waiting_on_you_root_text(line)
}

/// Build the queue tree of `document`.
pub fn queue_tree(document: &str, options: &QueueTreeOptions) -> anyhow::Result<QueueTree> {
    // Every pass of a chain reads the same revision's tree
    // (`#incrementalreconcile`): build it once per document revision.
    let nodes = crate::derived_memo::queue_tree_nodes(document, queue_tree_nodes)?;
    let nodes = select(nodes, options);
    Ok(QueueTree {
        summary: QueueTreeSummary::of(&nodes),
        nodes,
    })
}

/// Every node of `document`'s queue tree, before [`QueueTreeOptions`]
/// selection.
fn queue_tree_nodes(document: &str) -> anyhow::Result<Vec<QueueTreeNode>> {
    let lines = LineIndex::new(document);
    let open_todo_ids = crate::queue_consume::open_waiting_todo_ids(document);
    let review_blockers = crate::prompt_pressure::review_blocked_prompts(document);
    let mut nodes = Vec::new();
    // The first raw line of each node, for `#treefinish` resolution.
    let mut raws: Vec<String> = Vec::new();
    for component in element::parse(document)?
        .into_iter()
        .filter(|component| component.name == "queue")
    {
        let queue = component
            .attrs
            .get("id")
            .cloned()
            .unwrap_or_else(|| component.name.clone());
        let body = component.content(document);
        let spanned = document_queue::parse_spans(body)?;
        let entries = spanned
            .iter()
            .map(|(entry, _)| entry.clone())
            .collect::<Vec<_>>();
        let step_waits = document_queue::ordered_step_waits(&entries);
        let mut stack: Vec<usize> = Vec::new();
        for (index, (entry, span)) in spanned.iter().enumerate() {
            let Some(indent) = waiting_packet::entry_list_indent(entry) else {
                continue;
            };
            let Some(node) = node_for_entry(&entries, index, entry, &open_todo_ids) else {
                // `#gatenext`: the projected `**Next:**` row is not a node. Drop
                // sibling anchors so a reply written under it (the row says to
                // reply there) attaches to the gate, not to the previous sibling.
                if entry_is_projected_gate_next(entry) {
                    while stack.last().is_some_and(|open| *open >= indent) {
                        stack.pop();
                    }
                }
                continue;
            };
            let (mut state, mut marker, text, rollup) = node;
            // `#orderedsteps`: a numbered step after an open earlier step is
            // held whatever stale projection its row still shows.
            let hold = match (entry, step_waits[index].as_ref()) {
                (QueueEntry::Prompt(_), Some(wait))
                    if matches!(
                        state,
                        QueueNodeState::Open
                            | QueueNodeState::Pending
                            | QueueNodeState::Seen
                            | QueueNodeState::Blocked
                    ) =>
                {
                    state = QueueNodeState::Blocked;
                    marker = Some(QueueLifecycleMarker::Blocked);
                    Some(wait.reason())
                }
                _ => None,
            };
            let blocker_next = match entry {
                QueueEntry::Prompt(prompt)
                    if !review_blockers.is_empty()
                        && matches!(
                            state,
                            QueueNodeState::Open
                                | QueueNodeState::Pending
                                | QueueNodeState::Seen
                                | QueueNodeState::Blocked
                        ) =>
                {
                    let identity = crate::queue_claim::claim_identity_at(&entries, index)
                        .unwrap_or_else(|| crate::queue_claim::claim_identity(&prompt.text));
                    review_blockers.holding_review(&prompt.text, &identity)
                }
                _ => None,
            }
            .map(|blocker| blocker.complete_by.clone());
            let hold = if let Some(action) = &blocker_next {
                state = QueueNodeState::Blocked;
                marker = Some(QueueLifecycleMarker::Blocked);
                Some(format!("Complete by: {action}"))
            } else {
                hold
            };
            let end_index = waiting_packet::subtree_end(&entries, index).max(index + 1);
            let end_offset = spanned[end_index - 1].1.end;
            let start = component.open_end + span.start;
            // The last byte of the subtree, not the start of the next row.
            let end = (component.open_end + end_offset)
                .saturating_sub(1)
                .max(start);
            while stack.last().is_some_and(|open| *open >= indent) {
                stack.pop();
            }
            let depth = stack.len();
            stack.push(indent);
            let (raw, context_rows) = match entry {
                QueueEntry::Prompt(prompt) | QueueEntry::Completed(prompt) if !prompt.multiline => {
                    (
                        prompt.text.as_str(),
                        agent_doc_element_queue::subprompts::subprompt_rows(&prompt.text).len(),
                    )
                }
                QueueEntry::Prompt(prompt) | QueueEntry::Completed(prompt) => {
                    (prompt.text.as_str(), 0)
                }
                QueueEntry::Freeform(line) => (line.as_str(), 0),
                _ => ("", 0),
            };
            nodes.push(QueueTreeNode {
                line: lines.line_of(start),
                end_line: lines.line_of(end),
                depth,
                queue: queue.clone(),
                state,
                glyph: glyph(state, marker),
                full_text: match full_display_text(raw) {
                    full if text.ends_with('…') && !full.is_empty() => full,
                    _ => text.clone(),
                },
                text,
                id: own_id(raw),
                queue_id: queue_row_join_key(raw),
                closed: state.is_closed(),
                waiting_item: waiting_packet::is_waiting_item_head(entry),
                todo_open: waiting_packet::is_waiting_item_head(entry)
                    && own_id(raw).is_some_and(|id| open_todo_ids.contains(&id)),
                context_rows,
                resolution: None,
                response_open: false,
                response_complete: false,
                gate_replies: None,
                answer_pending: false,
                projected_inbox: false,
                rollup,
                tooltip: match &hold {
                    Some(reason) => format!("{} · {reason}", state.label()),
                    None => node_tooltip(state, rollup),
                },
                hold,
                blocker_next,
                prompt_end_line: lines
                    .line_of((component.open_end + span.end).saturating_sub(1).max(start)),
            });
            raws.push(raw.lines().next().unwrap_or_default().to_string());
        }
    }
    mark_open_responses(document, &mut nodes);
    resolve_rows(document, &mut nodes, &raws);
    // A context parent is not an inbox row. `📥` belongs on executable leaves.
    // A parent keeps it only when it ends in ` >`, because that fold is one
    // task and the nested list is its context (`#foldprompt`).
    clear_inbox_on_context_parents(&mut nodes, &raws);
    Ok(nodes)
}

/// Hide `📥` on a parent that has child nodes and is not a ` >` fold.
/// The document marker stays, and [`keeps_tree_alive`] still counts it.
fn clear_inbox_on_context_parents(nodes: &mut [QueueTreeNode], raws: &[String]) {
    for index in 0..nodes.len() {
        if nodes[index].state != QueueNodeState::Pending {
            continue;
        }
        if nested_indexes(nodes, index).is_empty() {
            continue;
        }
        if raws
            .get(index)
            .is_some_and(|raw| agent_doc_element_queue::pipe::ends_with_fold(raw))
        {
            continue;
        }
        nodes[index].projected_inbox = true;
        nodes[index].state = QueueNodeState::Open;
        nodes[index].glyph = glyph(QueueNodeState::Open, None);
        let rollup = nodes[index].rollup;
        nodes[index].tooltip = match &nodes[index].hold {
            Some(reason) => format!("{} · {reason}", QueueNodeState::Open.label()),
            None => node_tooltip(QueueNodeState::Open, rollup),
        };
    }
}

/// `#treefinish`: mark every node whose own `**Response [#r-…]**` child (at
/// the node's first child level) has a `**State:**` other than `Complete.`.
fn mark_open_responses(document: &str, nodes: &mut [QueueTreeNode]) {
    if !document.contains("**Response [#r-") {
        return;
    }
    let lines: Vec<&str> = document.lines().collect();
    let indent = |line: &str| line.len() - line.trim_start_matches([' ', '\t']).len();
    for node in nodes.iter_mut() {
        // Lines below the row, 0-based: `node.line ..= node.end_line - 1`.
        let end = node.end_line.min(lines.len());
        if node.line >= end {
            continue;
        }
        let below = &lines[node.line..end];
        let Some(child_indent) = below
            .iter()
            .filter(|line| !line.trim().is_empty())
            .map(|line| indent(line))
            .min()
        else {
            continue;
        };
        let Some(response_at) = below.iter().position(|line| {
            indent(line) == child_indent && line.trim_start().starts_with("- **Response [#r-")
        }) else {
            continue;
        };
        let block = below[response_at + 1..]
            .iter()
            .take_while(|line| line.trim().is_empty() || indent(line) > child_indent)
            .copied()
            .collect::<Vec<_>>();
        let Some(detail_indent) = block
            .iter()
            .filter(|line| !line.trim().is_empty())
            .map(|line| indent(line))
            .min()
        else {
            continue;
        };
        let state = block.iter().find_map(|line| {
            (indent(line) == detail_indent)
                .then(|| line.trim().strip_prefix("- **State:** "))
                .flatten()
        });
        node.response_open = state
            .is_some_and(|state| state.trim() != crate::queue_consume::RESPONSE_STATE_COMPLETE);
        node.response_complete = state
            .is_some_and(|state| state.trim() == crate::queue_consume::RESPONSE_STATE_COMPLETE);
    }
}

/// `#treefinish`: mark live follow-up rows whose work is carried elsewhere
/// ([`RowResolution::Delegated`]) or already done by agent-doc's self-repair
/// ([`RowResolution::SelfRepaired`]). Only binary-placed follow-up rows
/// (`follow up on an action item from …: <item>`) are resolved from their
/// text: an operator's own row is never read as done. The one other evidence
/// is the operator's own: a struck, finished answer under the row's
/// Remaining entry ([`RowResolution::Answered`], `#answeredentry`).
fn resolve_rows(document: &str, nodes: &mut [QueueTreeNode], raws: &[String]) {
    use crate::followup_owner::{ActionItemOwner, explicit_owner_label, followup_row_action_item};
    use crate::response_remaining::{item_key, plain_text};
    let candidate = |node: &QueueTreeNode| {
        !node.closed
            && !node.waiting_item
            && matches!(
                node.state,
                QueueNodeState::Open | QueueNodeState::WaitingOnYou
            )
    };
    if !nodes.iter().any(candidate) {
        return;
    }
    let action_of = |raw: &str| -> Option<String> {
        let plain = plain_text(raw);
        followup_row_action_item(&plain).map(str::to_string)
    };
    // The top-level row of each node, and each top-level row's work key.
    let mut top_of = vec![0usize; nodes.len()];
    let mut top_keys: Vec<(usize, String)> = Vec::new();
    for (index, node) in nodes.iter().enumerate() {
        if node.depth == 0 {
            top_of[index] = index;
            if node.state != QueueNodeState::Group && !node.waiting_item {
                let plain = plain_text(&raws[index]);
                let work = followup_row_action_item(&plain).unwrap_or(&plain);
                top_keys.push((index, item_key(work)));
            }
        } else if index > 0 {
            top_of[index] = top_of[index - 1];
        }
    }
    let mut artifacts_absent: std::collections::HashMap<String, bool> =
        std::collections::HashMap::new();
    for index in 0..nodes.len() {
        if !candidate(&nodes[index]) {
            continue;
        }
        let Some(action) = action_of(&raws[index]) else {
            continue;
        };
        let key = item_key(&action);
        let top = top_of[index];
        if nodes[index].depth > 0
            && !key.is_empty()
            && top_keys.iter().any(|(other, other_key)| {
                *other != top && nodes[*other].queue == nodes[index].queue && *other_key == key
            })
        {
            nodes[index].resolution = Some(RowResolution::Delegated);
            continue;
        }
        if explicit_owner_label(&action) == Some(ActionItemOwner::Human)
            && crate::self_repair::is_self_repair_cleanup_item(&action)
            && *artifacts_absent.entry(action.clone()).or_insert_with(|| {
                crate::self_repair::self_repair_artifacts_absent(document, &action)
            })
        {
            nodes[index].resolution = Some(RowResolution::SelfRepaired);
        }
    }
    // `#answeredentry`: a row whose Remaining entry the operator answered. The
    // answer is the operator's own explicit word on that row, so any live
    // row the entry stands for is read, not only a follow-up row.
    for (index, pending) in
        crate::response_remaining::rows_answered_under_remaining(document, nodes)
    {
        if !candidate(&nodes[index]) || nodes[index].resolution.is_some() {
            continue;
        }
        if pending {
            nodes[index].answer_pending = true;
        } else {
            nodes[index].resolution = Some(RowResolution::Answered);
        }
    }
    // `#gatereplyclose`: an operator gate the operator's own struck reply
    // answered. The reply is the operator's explicit word on the row.
    crate::gate_reply::resolve_gate_replies(nodes);
    // `#taskcomplete`: a third-party wait whose nested rows are all finished.
    // Bottom-up, so a parent sees a child this same pass has settled.
    crate::gate_reply::resolve_settled_third_party_waits(nodes);
}

type NodeParts = (
    QueueNodeState,
    Option<QueueLifecycleMarker>,
    String,
    Option<WaitingRollup>,
);

fn entry_is_projected_gate_next(entry: &QueueEntry) -> bool {
    let line = match entry {
        QueueEntry::Freeform(line) => line.as_str(),
        QueueEntry::Prompt(prompt) | QueueEntry::Completed(prompt) if !prompt.multiline => {
            prompt.text.as_str()
        }
        _ => return false,
    };
    let body = line
        .trim_start()
        .strip_prefix("- ")
        .or_else(|| line.trim_start().strip_prefix("* "))
        .or_else(|| line.trim_start().strip_prefix("+ "))
        .unwrap_or(line.trim_start());
    crate::gate_reply::is_projected_gate_next_body(body)
        || crate::gate_reply::is_projected_blocker_next_body(body)
}

fn node_for_entry(
    entries: &[QueueEntry],
    index: usize,
    entry: &QueueEntry,
    open_todo_ids: &HashSet<String>,
) -> Option<NodeParts> {
    // `#responserowqueuehead` / `#followupmovedstate`: a response detail
    // copied from a worker hand-back (`- agent: … <!-- agent-doc:response-detail -->`
    // under `**Action items:**`) and the reserved response labels are
    // binary-owned metadata, not rows. Read as operator replies, the copied
    // action items of a struck row looked like open work nested under it,
    // so its closure said to keep the tree after those items had moved to
    // their own follow-up rows.
    if entry_is_generated_response_structure(entry) {
        return None;
    }
    match entry {
        QueueEntry::Completed(prompt) => {
            Some((QueueNodeState::Done, None, display_text(&prompt.text), None))
        }
        QueueEntry::Prompt(prompt) => {
            if is_waiting_root_line(&prompt.text) {
                return Some((
                    QueueNodeState::Group,
                    None,
                    display_text(&prompt.text),
                    None,
                ));
            }
            if waiting_packet::is_waiting_item_head(entry) {
                let status = waiting_status::waiting_status(entries, index, open_todo_ids)?;
                let (state, marker) = waiting_head_state(&status.state);
                let glyph_marker = marker;
                return Some((
                    state,
                    glyph_marker,
                    display_text(&prompt.text),
                    Some(WaitingRollup {
                        you: status.you,
                        agent: status.agent,
                        done: status.done,
                    }),
                ));
            }
            if waiting_packet::is_packet_row(entries, index) {
                if waiting_packet::is_agent_doc_reply_entry(entries, index) {
                    return None;
                }
                let (state, marker) = match waiting_packet::classify_member(prompt) {
                    WaitingMember::Attempt(marker) => {
                        let marker = lifecycle_marker(&prompt.text).unwrap_or(marker);
                        (QueueNodeState::of_marker(marker), Some(marker))
                    }
                    WaitingMember::Operator
                        if is_generated_packet_text(agent_doc_element_queue::struck_work_text(
                            &prompt.text,
                        )) =>
                    {
                        // Generated metadata or a quoted echo, not an answer.
                        return None;
                    }
                    WaitingMember::Operator => (QueueNodeState::Reply, None),
                    WaitingMember::OfferedChoice => (QueueNodeState::Choice, None),
                    WaitingMember::BinaryFollowUp => (QueueNodeState::FollowUp, None),
                };
                return Some((state, marker, display_text(&prompt.text), None));
            }
            let (state, marker) = live_row_state(&prompt.text);
            Some((state, marker, display_text(&prompt.text), None))
        }
        QueueEntry::Freeform(line) => {
            let first = line.lines().next().unwrap_or_default();
            if is_waiting_root_line(first) {
                return Some((
                    QueueNodeState::Group,
                    None,
                    display_text(first.trim_start().trim_start_matches("- ")),
                    None,
                ));
            }
            let reply = waiting_packet::operator_freeform_text(entries, index)?;
            if waiting_status::is_next_row(entries, index) {
                return None;
            }
            Some((QueueNodeState::Reply, None, display_text(reply), None))
        }
        _ => None,
    }
}

/// Whether `entry` is one generated response-structure row
/// ([`agent_doc_markdown_ast::overlay::is_generated_response_structure_row`]).
fn entry_is_generated_response_structure(entry: &QueueEntry) -> bool {
    let line = match entry {
        QueueEntry::Prompt(prompt) | QueueEntry::Completed(prompt) if !prompt.multiline => {
            prompt.text.as_str()
        }
        QueueEntry::Freeform(line) => line.lines().next().unwrap_or_default(),
        _ => return false,
    };
    let line = line.trim_start();
    let line = line.strip_prefix("- ").unwrap_or(line);
    agent_doc_markdown_ast::overlay::is_generated_response_structure_row(line)
}

fn normalized_item_key(item: &str) -> String {
    let trimmed = item.trim();
    let trimmed = trimmed.strip_prefix("do ").unwrap_or(trimmed).trim();
    let trimmed = trimmed
        .strip_prefix("[#")
        .and_then(|rest| rest.strip_suffix(']'))
        .or_else(|| trimmed.strip_prefix('#'))
        .unwrap_or(trimmed);
    trimmed.to_ascii_lowercase()
}

fn select(nodes: Vec<QueueTreeNode>, options: &QueueTreeOptions) -> Vec<QueueTreeNode> {
    let mut nodes = nodes;
    if let Some(item) = options.item.as_deref() {
        let key = normalized_item_key(item);
        let raw = item.trim();
        let root = nodes
            .iter()
            .position(|node| node.id.as_deref() == Some(key.as_str()))
            .or_else(|| nodes.iter().position(|node| node.text.contains(raw)));
        nodes = match root {
            Some(root) => {
                let (queue, line, end_line, depth) = (
                    nodes[root].queue.clone(),
                    nodes[root].line,
                    nodes[root].end_line,
                    nodes[root].depth,
                );
                nodes
                    .into_iter()
                    .filter(|node| {
                        node.queue == queue && node.line >= line && node.line <= end_line
                    })
                    .map(|mut node| {
                        node.depth -= depth;
                        node
                    })
                    .collect()
            }
            None => Vec::new(),
        };
    }
    if options.open_only {
        let mut folded: Vec<(String, usize, usize)> = Vec::new();
        nodes.retain(|node| {
            if folded.iter().any(|(queue, line, end)| {
                *queue == node.queue && node.line > *line && node.line <= *end
            }) {
                return false;
            }
            if node.closed {
                folded.push((node.queue.clone(), node.line, node.end_line));
                return false;
            }
            true
        });
    }
    nodes
}

/// Whether `options.item` matched nothing (so the CLI can fail loudly).
pub fn item_matched(tree: &QueueTree, options: &QueueTreeOptions) -> bool {
    options.item.is_none() || !tree.nodes.is_empty() || options.open_only
}

/// Closability of the queue tree around one row (`#guidancescope`).
///
/// This is the one tree-scoped closability computation: the queue Response
/// row's deletion Guidance and any other projection that says whether a row,
/// its nested rows, or its whole top-level tree may be deleted read it, so no
/// caller derives "closed" from one row's own state alone.
///
/// A row keeps a tree alive while it is not struck, unless it is only a label:
/// the binary-owned Waiting-on-you root, or a plain group parent (a live row
/// with nested rows and no projected state), which leaf-only execution never
/// runs (`#queuenest`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowClosure {
    /// Rows nested beneath the row, at any depth.
    pub nested_rows: usize,
    /// The first row (document order) nested beneath the row that keeps it
    /// alive.
    pub first_open_nested: Option<RowRef>,
    /// The top-level row whose tree holds the row; `None` when the row is
    /// itself top-level (its own subtree is then the whole tree).
    pub top_level: Option<RowRef>,
    /// The first row anywhere in the top-level tree, the top-level row
    /// included, that keeps it alive.
    pub first_open_in_tree: Option<RowRef>,
    /// How many rows nested beneath the row keep it alive.
    pub open_nested: usize,
    /// How many rows of the whole top-level tree, the top-level row included,
    /// keep it alive.
    pub open_in_tree: usize,
    /// Whether the top-level row itself is struck. A live top-level row is
    /// the root item the operator still sees open, even when it is only a
    /// label for its nested rows.
    pub top_level_struck: bool,
    /// Whether the top-level row is the binary-owned Waiting-on-you root, a
    /// label whose items each read as their own tree (`#treefinish`).
    pub top_level_group: bool,
    /// The row itself, when it keeps its tree alive as a row (a struck
    /// waiting head whose Todo is still open).
    pub own_open: Option<RowRef>,
}

/// A queue row named in operator-facing text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowRef {
    /// 1-based document line.
    pub line: usize,
    /// The row's own `[#id]`, when it has one.
    pub id: Option<String>,
    /// One line of display text, not truncated.
    pub text: String,
}

/// The longest short text a row label quotes.
const LABEL_TEXT_LIMIT: usize = 60;

impl RowRef {
    pub fn of(node: &QueueTreeNode) -> Self {
        Self {
            line: node.line,
            id: node.id.clone(),
            text: node.full_text.clone(),
        }
    }

    /// The row as operator-facing text names it (`#guidancescope`): its
    /// own `[#slug]` when the row has a readable one, otherwise its short
    /// readable text, a follow-up row as its action item
    /// (`` `operator: decide whether to keep …` ``) and any other row as its
    /// first clause. A generated id (`[#q-…]`, or a `[#r-…]` response id the
    /// row only quotes) never stands for a row on its own.
    pub fn label(&self) -> String {
        // A follow-up row's first `[#id]` is its origin's, quoted; the row
        // reads as its action item.
        let followup = crate::followup_owner::followup_row_action_item(
            &crate::response_remaining::plain_text(&self.text),
        )
        .is_some();
        if !followup && let Some(id) = self.id.as_deref().filter(|id| !is_generated_id(id)) {
            return format!("[#{id}]");
        }
        let text = crate::response_remaining::short_row_text(&self.text, LABEL_TEXT_LIMIT)
            .replace('`', "'");
        format!("`{text}`")
    }
}

/// `q-…` / `r-…` followed by hex: a binary-generated queue or response id,
/// opaque to a reader.
fn is_generated_id(id: &str) -> bool {
    ["q-", "r-"].iter().any(|prefix| {
        id.strip_prefix(prefix)
            .is_some_and(|hex| hex.len() >= 8 && hex.chars().all(|c| c.is_ascii_hexdigit()))
    })
}

impl RowClosure {
    /// Every row nested beneath the row is struck (or only a label).
    pub fn subtree_closed(&self) -> bool {
        self.first_open_nested.is_none()
    }

    /// Every row of the whole top-level tree is struck (or only a label).
    pub fn tree_closed(&self) -> bool {
        self.first_open_in_tree.is_none()
    }
}

/// Indexes of the nodes nested beneath `index` (its subtree, without itself).
pub(crate) fn nested_indexes(nodes: &[QueueTreeNode], index: usize) -> std::ops::Range<usize> {
    let root = &nodes[index];
    let end = nodes[index + 1..]
        .iter()
        .position(|node| {
            node.queue != root.queue || node.line > root.end_line || node.depth <= root.depth
        })
        .map_or(nodes.len(), |offset| index + 1 + offset);
    index + 1..end
}

/// Whether the node at `index` keeps its subtree and tree alive, as a row:
/// a live leaf or a row with projected state. A row whose work is
/// [`RowResolution`]-resolved does not (`#treefinish`).
pub(crate) fn keeps_tree_alive(nodes: &[QueueTreeNode], index: usize) -> bool {
    let node = &nodes[index];
    if node.closed {
        // `#answerack`: a waiting head struck while its Todo is still open
        // still projects open work.
        return node.waiting_item && node.todo_open;
    }
    if node.state == QueueNodeState::Group || node.resolution.is_some() {
        return false;
    }
    // A plain live group parent is a label; its nested rows decide. A parent
    // with any projected state (an attempt, a waiting item's open ask) is
    // live work of its own. A hidden context-parent `📥` still counts.
    // `#thirdpartynext`: a third-party wait rests bare (no `🙋`), but it is
    // still an open ask of the person its label names, not a label, so its
    // finished replies never close it. `#taskcomplete` is the exception: once
    // every nested row is finished the row is [`RowResolution::ThirdPartySettled`]
    // and no longer holds the tree.
    node.state != QueueNodeState::Open
        || node.projected_inbox
        || node.waiting_item
        || nested_indexes(nodes, index).is_empty()
        || crate::third_party_wait::is_third_party_wait_row(&node.full_text)
        // `#answeredquestionparent`: an answered question under a row that is
        // work of its own does not make that row a label.
        || crate::answered_question::node_work_open(nodes, index)
}

/// Whether the node at `index` holds its tree open (`#treefinish`): it keeps
/// it alive as a row ([`keeps_tree_alive`]), or its own response says work
/// remains.
fn holds_tree_open(nodes: &[QueueTreeNode], index: usize) -> bool {
    keeps_tree_alive(nodes, index) || nodes[index].response_open
}

fn first_open(nodes: &[QueueTreeNode], range: std::ops::Range<usize>) -> Option<RowRef> {
    range
        .into_iter()
        .find(|&index| holds_tree_open(nodes, index))
        .map(|index| RowRef::of(&nodes[index]))
}

fn open_count(nodes: &[QueueTreeNode], range: std::ops::Range<usize>) -> usize {
    range
        .into_iter()
        .filter(|&index| holds_tree_open(nodes, index))
        .count()
}

/// Indexes of the top-level node at `index` and every node beneath it: the
/// whole tree a top-level row roots (`#treefinish`).
pub fn tree_indexes(tree: &QueueTree, index: usize) -> std::ops::Range<usize> {
    index..nested_indexes(&tree.nodes, index).end
}

/// Whether the node at `index` of an unfiltered [`queue_tree`] holds its
/// tree open: a live row of work (not a label, not resolved), or a row whose
/// own response says work remains (`#treefinish`).
pub fn row_holds_tree_open(tree: &QueueTree, index: usize) -> bool {
    index < tree.nodes.len() && holds_tree_open(&tree.nodes, index)
}

/// The closability of the tree around the node at `index` of an unfiltered
/// [`queue_tree`] (built with [`QueueTreeOptions::default`]).
pub fn row_closure(tree: &QueueTree, index: usize) -> Option<RowClosure> {
    let nodes = &tree.nodes;
    let node = nodes.get(index)?;
    let nested = nested_indexes(nodes, index);
    let nested_rows = node.context_rows
        + nested.len()
        + nodes[nested.clone()]
            .iter()
            .map(|descendant| descendant.context_rows)
            .sum::<usize>();
    let first_open_nested = first_open(nodes, nested.clone());
    let open_nested = open_count(nodes, nested.clone());
    let own_open = keeps_tree_alive(nodes, index).then(|| RowRef::of(node));
    let top_index = (0..=index).rev().find(|&candidate| {
        let candidate = &nodes[candidate];
        candidate.depth == 0
            && candidate.queue == node.queue
            && candidate.line <= node.line
            && candidate.end_line >= node.line
    })?;
    if top_index == index {
        return Some(RowClosure {
            nested_rows,
            first_open_in_tree: first_open_nested.clone(),
            first_open_nested,
            top_level: None,
            open_nested,
            open_in_tree: open_nested,
            top_level_struck: node.closed,
            top_level_group: false,
            own_open,
        });
    }
    let tree_range = top_index..nested_indexes(nodes, top_index).end;
    Some(RowClosure {
        nested_rows,
        first_open_nested,
        top_level: Some(RowRef::of(&nodes[top_index])),
        first_open_in_tree: first_open(nodes, tree_range.clone()),
        open_nested,
        open_in_tree: open_count(nodes, tree_range),
        top_level_struck: nodes[top_index].closed,
        top_level_group: nodes[top_index].state == QueueNodeState::Group,
        own_open,
    })
}

/// Whether the node at `index` of an unfiltered [`queue_tree`] keeps its
/// subtree and top-level tree alive as a row (the per-row rule
/// [`row_closure`] reads, without the row's own response state).
pub fn row_keeps_tree_alive(tree: &QueueTree, index: usize) -> bool {
    index < tree.nodes.len() && keeps_tree_alive(&tree.nodes, index)
}

/// The node index of the queue row on 1-based document `line`.
pub fn node_at_line(tree: &QueueTree, line: usize) -> Option<usize> {
    tree.nodes.iter().position(|node| node.line == line)
}

/// [`row_closure`] for the queue row starting at byte `offset` of `document`,
/// given the unfiltered tree of that same document.
pub fn row_closure_at_offset(
    tree: &QueueTree,
    document: &str,
    offset: usize,
) -> Option<RowClosure> {
    row_closure(tree, node_at_line(tree, line_of(document, offset))?)
}

/// [`row_closure_at_offset`] with the document's [`LineIndex`].
pub(crate) fn row_closure_at_indexed_offset(
    tree: &QueueTree,
    lines: &LineIndex,
    offset: usize,
) -> Option<RowClosure> {
    row_closure(tree, node_at_line(tree, lines.line_of(offset))?)
}

/// Render the compact text view: the summary, then one line per node.
pub fn render_text(tree: &QueueTree) -> String {
    let mut out = tree.summary.line();
    out.push('\n');
    let mut queue: Option<&str> = None;
    for node in &tree.nodes {
        if queue != Some(node.queue.as_str()) {
            out.push_str(&format!("queue {}\n", node.queue));
            queue = Some(node.queue.as_str());
        }
        let indent = "  ".repeat(node.depth + 1);
        let rollup = node
            .rollup
            .map(|rollup| {
                format!(
                    "  (you {} · agent {} · done {})",
                    rollup.you, rollup.agent, rollup.done
                )
            })
            .unwrap_or_default();
        let rollup = match &node.hold {
            Some(reason) => format!("{rollup}  ({reason})"),
            None => rollup,
        };
        out.push_str(&format!(
            "{:>5} {indent}{} {} · {}{rollup}\n",
            format!("L{}", node.line),
            node.glyph,
            node.state.label(),
            node.text,
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOC: &str = "\
<!-- agent:queue id=\"main\" -->
- ### ~~Ship alpha [#q-alpha]~~
  - ~~step one~~
- ### 🚧 [#subagent:beta#1] Build beta [#q-beta]
- ### ☑️ [#subagent:gamma#1] Fix gamma [#q-gamma]
- ### Plain row
- ### Waiting on you — answer by adding a child line under an item <!-- agent-doc:waiting-on-you -->
  - ⟦you: 1 · agent: 0 · done: 0⟧ [#ask] Approve the ask. <!-- agent-doc:waiting-item -->
    - **Next:** you — reply under this item ▫️
    - **Response:** Approve the ask. ▫️
      - **Timestamp:** 1970-01-01T00:00:00.000Z ▫️
  - ⟦📥 you: 0 · agent: 1 · done: 1⟧ [#answered] Pick a colour. <!-- agent-doc:waiting-item -->
    - **Next:** agent — pick up your reply ▫️
    - ~~older note~~
    - **Choices:** ▫️
      - &gt; **Queue prompt:** Waiting on you — answer by adding a child line under an item <!-- agent-doc:waiting-on-you -->: echo
    - blue please
<!-- /agent:queue -->
<!-- agent:todo -->
- [ ] [#ask] Approve the ask.
- [ ] [#answered] Pick a colour.
<!-- /agent:todo -->
";

    fn tree(options: QueueTreeOptions) -> QueueTree {
        queue_tree(DOC, &options).unwrap()
    }

    fn states(tree: &QueueTree) -> Vec<(usize, QueueNodeState, String)> {
        tree.nodes
            .iter()
            .map(|node| (node.depth, node.state, node.text.clone()))
            .collect()
    }

    #[test]
    fn every_queue_row_is_one_node_with_its_state() {
        let tree = tree(QueueTreeOptions::default());
        assert_eq!(
            states(&tree),
            vec![
                (0, QueueNodeState::Done, "Ship alpha [#q-alpha]".to_string()),
                (1, QueueNodeState::Done, "step one".to_string()),
                (
                    0,
                    QueueNodeState::Running,
                    "Build beta [#q-beta]".to_string()
                ),
                (
                    0,
                    QueueNodeState::NeedsIntegration,
                    "Fix gamma [#q-gamma]".to_string()
                ),
                (0, QueueNodeState::Open, "Plain row".to_string()),
                (
                    0,
                    QueueNodeState::Group,
                    "Waiting on you — answer by adding a child line under an item".to_string()
                ),
                (
                    1,
                    QueueNodeState::WaitingOnYou,
                    "[#ask] Approve the ask.".to_string()
                ),
                (
                    1,
                    QueueNodeState::Answered,
                    "[#answered] Pick a colour.".to_string()
                ),
                (2, QueueNodeState::Done, "older note".to_string()),
                (2, QueueNodeState::Reply, "blue please".to_string()),
            ],
            "{}",
            render_text(&tree)
        );
        let ask = tree
            .nodes
            .iter()
            .find(|node| node.id.as_deref() == Some("ask"))
            .unwrap();
        assert!(ask.waiting_item);
        assert_eq!(
            ask.rollup,
            Some(WaitingRollup {
                you: 1,
                agent: 0,
                done: 0
            })
        );
        assert_eq!(ask.line, 8);
        assert_eq!(
            ask.end_line, 11,
            "the fold covers the item's generated packet"
        );
    }

    #[test]
    fn the_summary_counts_states_in_operator_order() {
        let tree = tree(QueueTreeOptions::default());
        assert_eq!(
            tree.summary.line(),
            "9 items: 3 done · 1 waiting on you · 1 answered · 1 running · 1 needs integration · 1 open · 1 reply"
        );
        let rendered = render_text(&tree);
        assert!(rendered.starts_with("9 items: "), "{rendered}");
        assert!(rendered.contains("queue main\n"), "{rendered}");
        assert!(
            rendered.contains(
                "L8     🙋 waiting on you · [#ask] Approve the ask.  (you 1 · agent 0 · done 0)"
            ),
            "{rendered}"
        );
    }

    #[test]
    fn open_only_folds_closed_subtrees() {
        let tree = tree(QueueTreeOptions {
            open_only: true,
            ..QueueTreeOptions::default()
        });
        assert!(
            tree.nodes.iter().all(|node| !node.closed),
            "{}",
            render_text(&tree)
        );
        assert!(
            !tree.nodes.iter().any(|node| node.text == "step one"),
            "a closed row's children fold with it"
        );
        assert!(tree.summary.line().starts_with("6 items: 1 waiting on you"));
    }

    #[test]
    fn item_selects_one_subtree_by_id() {
        for item in ["#answered", "do [#answered]", "answered", "[#answered]"] {
            let tree = tree(QueueTreeOptions {
                item: Some(item.to_string()),
                ..QueueTreeOptions::default()
            });
            assert_eq!(
                states(&tree),
                vec![
                    (
                        0,
                        QueueNodeState::Answered,
                        "[#answered] Pick a colour.".to_string()
                    ),
                    (1, QueueNodeState::Done, "older note".to_string()),
                    (1, QueueNodeState::Reply, "blue please".to_string()),
                ],
                "{item}"
            );
        }
        let missing = QueueTreeOptions {
            item: Some("#nope".to_string()),
            ..QueueTreeOptions::default()
        };
        assert!(!item_matched(&queue_tree(DOC, &missing).unwrap(), &missing));
    }

    #[test]
    fn the_view_is_read_only_json() {
        let tree = tree(QueueTreeOptions::default());
        let json = serde_json::to_value(&tree).unwrap();
        assert_eq!(json["summary"]["items"], 9);
        assert_eq!(json["nodes"][3]["state"], "needs-integration");
        assert_eq!(json["nodes"][0]["closed"], true);
        assert_eq!(json["nodes"][6]["rollup"]["you"], 1);
        let beta = json["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|node| node["text"] == "Build beta [#q-beta]")
            .unwrap();
        assert_eq!(beta["queue_id"], "queue-id:q-beta");
    }

    /// `#servequeuetree`: a row's `queue_id` is the claim identity of its
    /// prompt, including a follow-up whose first tag is the origin's id and
    /// an answer row that has no tag.
    #[test]
    fn queue_id_is_the_claim_join_key() {
        let followup = "[#q-origin] follow-up: keep the row [#q-aaaaaaaaaaaa]";
        let doc = format!(
            "<!-- agent:queue id=\"main\" -->\n- do [#jbfrontendswap]\n- {followup}\n- yes\n<!-- /agent:queue -->\n"
        );
        let tree = queue_tree(&doc, &QueueTreeOptions::default()).unwrap();
        let key = |text: &str| {
            tree.nodes
                .iter()
                .find(|node| node.text.contains(text))
                .and_then(|node| node.queue_id.clone())
        };
        assert_eq!(
            key("jbfrontendswap").as_deref(),
            Some(
                agent_doc_element_queue::queue_prompt_stable_identity("do [#jbfrontendswap]")
                    .join_key()
                    .as_str()
            )
        );
        assert_eq!(
            key("keep the row").as_deref(),
            Some(
                agent_doc_element_queue::queue_prompt_stable_identity(followup)
                    .join_key()
                    .as_str()
            )
        );
        assert_eq!(
            key("keep the row").as_deref(),
            Some("queue-id:q-aaaaaaaaaaaa")
        );
        assert_eq!(
            key("yes").as_deref(),
            Some(
                agent_doc_element_queue::queue_prompt_stable_identity("yes")
                    .join_key()
                    .as_str()
            )
        );
    }

    /// `#queuetreegutter`: editors show the native tooltip verbatim, so the
    /// wording (state label, then a waiting head's roll-up) is pinned here.
    #[test]
    fn each_node_carries_its_gutter_tooltip() {
        let tree = tree(QueueTreeOptions::default());
        let tooltips = tree
            .nodes
            .iter()
            .map(|node| node.tooltip.as_str())
            .collect::<Vec<_>>();
        assert_eq!(tooltips[0], "done");
        assert_eq!(tooltips[3], "needs integration");
        assert_eq!(tooltips[5], "group");
        assert_eq!(tooltips[6], "waiting on you · you 1 · agent 0 · done 0");
        assert_eq!(tooltips[7], "answered · you 0 · agent 1 · done 1");
        let json = serde_json::to_value(&tree).unwrap();
        assert_eq!(json["nodes"][3]["tooltip"], "needs integration");
    }

    fn closure_of(document: &str, id: &str) -> RowClosure {
        let tree = queue_tree(document, &QueueTreeOptions::default()).unwrap();
        let index = tree
            .nodes
            .iter()
            .position(|node| node.id.as_deref() == Some(id))
            .unwrap();
        row_closure(&tree, index).unwrap()
    }

    /// `#guidancescope`: a row's closability reads its subtree and its whole
    /// top-level tree; a plain live group parent is a label, never open work.
    #[test]
    fn row_closure_reads_the_subtree_and_the_top_level_tree() {
        let doc = "\
<!-- agent:queue -->
- ### epic
  - ~~do [#a]~~
    - ~~step~~
  - do [#b]
- ### ~~do [#solo]~~
<!-- /agent:queue -->
";
        let a = closure_of(doc, "a");
        assert_eq!(a.nested_rows, 1);
        assert!(a.subtree_closed());
        assert_eq!(a.top_level.as_ref().unwrap().label(), "`epic`");
        assert_eq!(a.first_open_in_tree.as_ref().unwrap().label(), "[#b]");
        assert!(!a.tree_closed());

        let solo = closure_of(doc, "solo");
        assert_eq!(solo.nested_rows, 0);
        assert!(solo.top_level.is_none());
        assert!(solo.tree_closed(), "the open sibling tree is not this tree");

        let closed = doc.replace("  - do [#b]", "  - ~~do [#b]~~");
        assert!(
            closure_of(&closed, "a").tree_closed(),
            "the label `epic` is not work"
        );
    }

    #[test]
    fn a_parent_with_projected_state_keeps_its_tree_alive() {
        let doc = "\
<!-- agent:queue -->
- ### 🚧 [#subagent:p#1] Build parent [#p]
  - ~~do [#c]~~
<!-- /agent:queue -->
";
        let c = closure_of(doc, "c");
        assert!(c.subtree_closed());
        assert_eq!(c.first_open_in_tree.as_ref().unwrap().label(), "[#p]");
    }

    #[test]
    fn a_waiting_item_head_is_never_a_label() {
        let tree = tree(QueueTreeOptions::default());
        let older = tree
            .nodes
            .iter()
            .position(|node| node.text == "older note")
            .unwrap();
        let closure = row_closure(&tree, older).unwrap();
        assert!(closure.subtree_closed());
        assert!(!closure.tree_closed(), "the waiting items stay open");
    }

    /// `📥` is a leaf marker. A context parent that also carries it does not
    /// show an inbox beside its child. A ` >` fold is the task, so it keeps
    /// the marker even when a claimed child stays a separate node.
    #[test]
    fn inbox_marker_is_only_on_leaves_unless_the_parent_folds() {
        let doc = "\
<!-- agent:queue id=\"main\" -->
- ### 📥 [#q-board] Add the work board
  - 📥 [#q-tree] Include the queue tree
- ### 📥 [#q-leaf] A separate leaf
- ### 📥 Summarize the notes >
  - focus on blockers
- ### 📥 Keep the fold >
  - 🚧 [#subagent:x#1] claimed context
<!-- /agent:queue -->
";
        let tree = queue_tree(doc, &QueueTreeOptions::default()).unwrap();
        let rows = tree
            .nodes
            .iter()
            .map(|node| {
                (
                    node.depth,
                    node.state,
                    node.glyph.as_str(),
                    node.text.as_str(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            rows,
            vec![
                (
                    0,
                    QueueNodeState::Open,
                    "·",
                    "[#q-board] Add the work board"
                ),
                (
                    1,
                    QueueNodeState::Pending,
                    "📥",
                    "[#q-tree] Include the queue tree"
                ),
                (
                    0,
                    QueueNodeState::Pending,
                    "📥",
                    "[#q-leaf] A separate leaf"
                ),
                (0, QueueNodeState::Pending, "📥", "Summarize the notes >"),
                (0, QueueNodeState::Pending, "📥", "Keep the fold >"),
                (1, QueueNodeState::Running, "🚧", "claimed context"),
            ],
            "{}",
            render_text(&tree)
        );
        assert_eq!(
            tree.summary
                .counts
                .iter()
                .find(|count| count.state == QueueNodeState::Pending)
                .map(|count| count.count),
            Some(4)
        );
        let board = tree
            .nodes
            .iter()
            .position(|node| node.text.contains("Add the work board"))
            .unwrap();
        assert!(
            row_keeps_tree_alive(&tree, board),
            "hiding the parent's inbox icon does not finish its tree"
        );
    }
}
