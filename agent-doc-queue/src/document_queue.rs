//! # Module: queue
//!
//! Pure functions for parsing and mutating the `agent:queue` component body.
//!
//! Hybrid syntax:
//! - `- text` / `1. text` → list-item prompt; a free-text item also owns its
//!   non-list continuation lines up to the next blank line, list marker, or
//!   queue-native line (`#queuecruft`,
//!   `agent_doc_markdown_ast::overlay::queue_continuation_line`). Indented list
//!   items are separate tree entries: parents are context and only leaves run.
//! - column-zero prose → a distinct bare free-text prompt; consecutive prose
//!   and a directly following blockquote stay together (`#queuefreetextsplit`)
//! - `~~~prompt` / `---` → multi-line prompt fence
//! - unwrapped prose + a closed Markdown code fence + a trailing explicit
//!   request → recovered multi-line prompt (`#queue-unwrapped-fenced-task`)
//! - `--- start [at <datetime>]` / `~~~start` → start fence (activation signal)
//! - `--- stop` / `~~~stop` → stop fence (breakpoint)
//! - any other non-empty line (and an unclosed fence opener) → `Freeform`:
//!   preserved verbatim and never treated as an actionable prompt/dispatch
//!   target. `parse` is fully tolerant of a polluted queue (free-text / log
//!   dumps / stray `---` separators merged into the component by an earlier
//!   corruption) and never bails — consume/resume/dispatch guards stay
//!   resilient. A fence opener is only a fence when a matching closer follows;
//!   otherwise it is preserved as a `Freeform` separator and the lines beneath
//!   it (presets, real `do [#id]` items) still parse normally.
//!
//! Activation resolution (Phase 2):
//! - `resolve_activation()` determines whether the queue should be active
//!   based on (in priority order): `auto` attribute, inline start fence,
//!   exchange trigger (`do queue`/`run queue`), and a caller-supplied persisted
//!   active signal. Callers must decide whether raw persisted `queue_active`
//!   is eligible for their scope; unattended continuation requires explicit
//!   `go` mode and must not pass plain `queue_active: true` through directly.
//!
//! Halt detection (Phase 3):
//! - `detect_head_prompt_modified()` compares the head prompt between snapshot
//!   and file to detect user edits between cycles.
//! - Stop fence at head → halt signal for preflight.
//!
//! This module is I/O-free. Callers handle reading/writing files.

use agent_doc_document::queue_projection::{
    AGENT_PRIORITIZED_MARKERS, PRIORITIZED_MARKERS, prioritized_marker, strip_in_progress_marker,
    strip_in_progress_marker_for_display, strip_priority_markers,
};
use agent_doc_element_queue::{QueueItemLifecycle, struck_work_text};
use agent_doc_markdown_ast::overlay::{queue_bare_fence_close, queue_fenced_title_block};
use anyhow::Result;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueueEntry {
    Prompt(QueuePrompt),
    Completed(QueuePrompt),
    Preset(String),
    Dispatch(String),
    StartFence(Option<String>),
    StopFence,
    /// Unrecognized free-text line preserved verbatim. The queue body can be
    /// polluted by an earlier corruption that merged prose / log dumps into the
    /// `agent:queue` component (`#jb-run-agent-doc-response-queue-contamination`).
    /// Rather than fail every consume/resume/dispatch guard that parses the
    /// queue, such lines are captured as `Freeform`: rendered back verbatim and
    /// never treated as an actionable prompt/dispatch target.
    Freeform(String),
    /// Stray operator text glued before the component's closing marker on the
    /// same line (`t<!-- /agent:run -->`, `#strayclosemarker`), verbatim and
    /// without a line terminator (`#straytextqueueitem`).
    ///
    /// The structural gate tolerates this shape and lint names it; the queue
    /// treats it as lint-only content. Unlike non-noise `Freeform` (which
    /// several schedulers still surface as operator work), it is never a
    /// prompt, never a continuation of the row above it, and never dispatched,
    /// claimed, steered, or synced; it does count as operator text that blocks
    /// a lossless clear. [`render`] always emits it LAST and without a
    /// newline, so the text stays welded to the closer: moving it onto its own
    /// line would turn it into an ordinary column-zero prompt
    /// (`#queuefreetextsplit`).
    StrayCloseText(String),
}

/// Render the inert receipt retained when an ordinary `agent:run` drains.
///
/// A whole-item `%% ... %%` list comment is deliberately parsed as `Freeform`,
/// so it remains visible to the operator without becoming another executable
/// queue prompt. The next drain replaces the old receipt instead of appending
/// unbounded history.
pub fn drained_run_receipt(completed_at: &str) -> String {
    format!("- %% Queue completed and cleared at {completed_at}. %%\n")
}

/// Whether an opening component tag uses the public `agent:run` spelling.
///
/// The element parser intentionally canonicalizes `agent:run`, `agent:queue`,
/// and `agent:loop` to the same internal component name. Queue lifecycle code
/// that preserves their distinct public semantics must therefore inspect the
/// original opening tag.
pub fn is_public_run_opening_tag(opening_tag: &str) -> bool {
    let Some(rest) = opening_tag.trim().strip_prefix("<!-- agent:run") else {
        return false;
    };
    rest.starts_with("-->")
        || rest
            .as_bytes()
            .first()
            .is_some_and(|byte| byte.is_ascii_whitespace())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuePrompt {
    pub text: String,
    pub multiline: bool,
    /// Source indentation width in spaces for a nested queue item (`#queuenest`
    /// / `#f1s3`). `0` is a top-level `- item`; a deeper value is a child of the
    /// nearest preceding entry with a smaller indent.
    ///
    /// Retained so `render` can reproduce the operator's list shape **byte for
    /// byte**. `#queueatcreate` is the precedent that makes this mandatory: a
    /// parse -> render round-trip silently rewrote `- /goal complete the entire
    /// queue` to `/goal ...`, dropping the operator's list marker. Nesting makes
    /// round-trips both more tempting and more damaging, so indentation is data,
    /// never something render re-derives.
    pub indent: usize,
    /// Exact Markdown list marker captured from the operator-authored line.
    ///
    /// `None` is the ordinary `-` bullet. Ordered markers retain their source
    /// spelling (`1.`, `2.`, ...) so parse/render remains byte-preserving while
    /// nested ordered siblings can compile to dependency edges (`#f1s3`).
    pub ordered_marker: Option<String>,
    /// `#strucknotekeep`: the explanation a struck single-line row carries
    /// OUTSIDE its strike wrapper, after
    /// [`STRUCK_ANNOTATION_SEPARATOR`](agent_doc_markdown_ast::overlay::STRUCK_ANNOTATION_SEPARATOR)
    /// (`~~do [#id]~~ — auto-struck: <note>`, `#qstrikenote`,
    /// `#ackstrikeopenbacklog`).
    ///
    /// The note is document text, not work identity: [`QueuePrompt::text`]
    /// stays the clean inner work text every identity, routing, and mirror
    /// rule reads. It is retained only so [`render`] writes the struck row
    /// back byte for byte; a full queue-body re-render used to drop it.
    /// Only a [`QueueEntry::Completed`] row renders it, and parse only sets it
    /// on one; a live [`QueueEntry::Prompt`] never carries a note.
    pub note: Option<String>,
}

impl QueuePrompt {
    /// A top-level single-line prompt — the overwhelmingly common shape.
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            multiline: false,
            indent: 0,
            ordered_marker: None,
            note: None,
        }
    }

    /// `true` when this prompt is nested under a parent item.
    pub fn is_nested(&self) -> bool {
        self.indent > 0
    }

    /// `true` when this item came from an ordered Markdown list marker.
    pub fn is_ordered(&self) -> bool {
        self.ordered_marker.is_some()
    }
}

/// One authored prompt-tree slot.
///
/// Parentage and sibling placement are fully determined by the list row's
/// encounter index, indentation, and exact ordered marker. Text/lifecycle
/// changes may mutate a row, but replacement-style maintenance must preserve
/// this shape (`#queue-tree-structure-invariant`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueTreeSlot {
    pub entry_index: usize,
    pub indent: usize,
    pub ordered_marker: Option<String>,
}

/// Structural projection of the operator-authored prompt tree.
pub fn queue_tree_shape(entries: &[QueueEntry]) -> Vec<QueueTreeSlot> {
    entries
        .iter()
        .enumerate()
        .filter_map(|(entry_index, entry)| match entry {
            QueueEntry::Prompt(prompt) | QueueEntry::Completed(prompt) => Some(QueueTreeSlot {
                entry_index,
                indent: prompt.indent,
                ordered_marker: prompt.ordered_marker.clone(),
            }),
            _ => None,
        })
        .collect()
}

/// Replace one live prompt's payload without moving it out of its authored
/// parent/sibling slot.
pub fn replace_prompt_text_in_place(
    entries: &mut [QueueEntry],
    entry_index: usize,
    text: String,
    multiline: bool,
) -> bool {
    let before = queue_tree_shape(entries);
    let Some(QueueEntry::Prompt(prompt)) = entries.get_mut(entry_index) else {
        return false;
    };
    prompt.text = text;
    prompt.multiline = multiline;
    debug_assert_eq!(
        before,
        queue_tree_shape(entries),
        "in-place queue replacement changed prompt-tree structure"
    );
    true
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub struct QueueComponent {
    pub auto: bool,
    pub entries: Vec<QueueEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueTrigger {
    Auto,
    StartFence,
    ExchangeRequest,
    Persisted,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct QueueActivation {
    pub active: bool,
    pub trigger: Option<QueueTrigger>,
    pub deferred: bool,
    pub start_at: Option<String>,
    pub consumed_start_fence: bool,
    pub entries_after: Vec<QueueEntry>,
}

/// Resolve whether the queue should be activated this cycle.
///
/// Priority order:
/// 1. `auto` attribute on `<!-- agent:queue auto -->` → immediate if prompts exist
/// 2. Start fence at head of entries → consume bare `--- start`; defer `--- start at <time>`
/// 3. Exchange trigger (`do queue` / `run queue` detected in diff)
/// 4. Caller-approved persisted active state
///
/// Returns the resolved activation state including whether a start fence was consumed.
pub fn resolve_activation(
    entries: &[QueueEntry],
    has_auto: bool,
    exchange_triggered: bool,
    persisted_active: bool,
) -> QueueActivation {
    let has_prompts = !prompts(entries).is_empty();

    // Priority 1: auto attribute
    if has_auto && has_prompts {
        return QueueActivation {
            active: true,
            trigger: Some(QueueTrigger::Auto),
            entries_after: entries.to_vec(),
            ..Default::default()
        };
    }

    // Priority 2: start fence at head
    if let Some(QueueEntry::StartFence(datetime)) = entries.first() {
        if let Some(dt) = datetime {
            return QueueActivation {
                deferred: true,
                start_at: Some(dt.clone()),
                entries_after: entries.to_vec(),
                ..Default::default()
            };
        } else {
            let remaining: Vec<QueueEntry> = entries[1..].to_vec();
            let has_remaining_prompts = !prompts(&remaining).is_empty();
            return QueueActivation {
                active: has_remaining_prompts,
                trigger: if has_remaining_prompts {
                    Some(QueueTrigger::StartFence)
                } else {
                    None
                },
                consumed_start_fence: true,
                entries_after: remaining,
                ..Default::default()
            };
        }
    }

    // Priority 3: exchange trigger
    if exchange_triggered && has_prompts {
        return QueueActivation {
            active: true,
            trigger: Some(QueueTrigger::ExchangeRequest),
            entries_after: entries.to_vec(),
            ..Default::default()
        };
    }

    // Priority 4: persisted active state
    if persisted_active && has_prompts {
        return QueueActivation {
            active: true,
            trigger: Some(QueueTrigger::Persisted),
            entries_after: entries.to_vec(),
            ..Default::default()
        };
    }

    QueueActivation {
        entries_after: entries.to_vec(),
        ..Default::default()
    }
}

/// Reconstruct an `<!-- agent:queue -->` opening tag without the `auto` attribute.
pub fn strip_auto_from_tag(tag: &str) -> String {
    rewrite_queue_tag_attrs(tag, |token| token != "auto")
}

/// Parse one whole queue/run/loop component BODY: `&doc[open_end..close_start]`,
/// i.e. `component.content(doc)`, or a body this module rendered.
///
/// `#straytextqueueitem`: a standalone closing marker starts its own line, so
/// a body's only unterminated final segment is stray text glued before the
/// closer (`t<!-- /agent:run -->`, `#strayclosemarker`). That segment becomes
/// one inert [`QueueEntry::StrayCloseText`] entry, never a prompt; text typed
/// on its own line parses exactly as before. Text that is not a whole body (a
/// single row, an operator-inserted run, synthesized rows that may end
/// without a newline) goes through [`parse_fragment`] instead.
pub fn parse(body: &str) -> Result<Vec<QueueEntry>> {
    Ok(parse_spans(body)?
        .into_iter()
        .map(|(entry, _)| entry)
        .collect())
}

/// Parse queue text that is NOT a whole component body: one row, an
/// operator-inserted run, or synthesized rows. An unterminated final line is
/// ordinary queue text here, never stray close-marker text.
pub fn parse_fragment(text: &str) -> Result<Vec<QueueEntry>> {
    Ok(parse_fragment_spans(text)?
        .into_iter()
        .map(|(entry, _)| entry)
        .collect())
}

/// [`parse_spans`] for text that is not a whole component body; see
/// [`parse_fragment`].
pub fn parse_fragment_spans(text: &str) -> Result<Vec<(QueueEntry, std::ops::Range<usize>)>> {
    agent_doc_element::content_memo::memoized(&parse_spans_memo::MEMO, text, parse_spans_uncached)
}

/// Parse one Markdown queue-list item while retaining its source shape.
///
/// Ordered Markdown permits any positive decimal marker (`1.`, `2.`, ...).
/// The operator-facing recommendation remains repeated `1.` markers because
/// insertions do not renumber siblings, but accepting and retaining every
/// decimal spelling keeps existing documents byte-preserving.
pub fn split_list_item(line: &str) -> Option<(usize, Option<String>, &str)> {
    let indent = line.len() - line.trim_start_matches(' ').len();
    let dedented = &line[indent..];
    if let Some(rest) = dedented.strip_prefix("- ") {
        return Some((indent, None, rest));
    }

    // `#orderedsteps`: `N.` and `N)` are both numbered rows.
    let marker_len = agent_doc_element_queue::ordered_list_marker_len(dedented)?;
    let rest = &dedented[marker_len + 1..];
    Some((indent, Some(dedented[..marker_len].to_string()), rest))
}

/// Strip the canonical navigation heading from a top-level queue row.
///
/// The heading is presentation state, not prompt identity.  Keep it out of the
/// parsed prompt so lifecycle markers, routing tags, and work-identity parsing
/// continue to see the operator's actual text.  Parsing accepts the heading
/// both outside and inside a legacy strike wrapper; [`render`] always projects
/// it back at the very front of top-level list-item content.
pub(crate) fn strip_top_level_queue_heading(text: &str) -> &str {
    text.trim_start().strip_prefix("### ").unwrap_or(text)
}

/// Remove a torn active-work projection that was welded onto a queue prompt.
///
/// `#activequeueweld`: active-work groups have both a presentation title and
/// a stable machine key (`Lost` / `lost`, for example). A partial editor merge
/// once joined those adjacent representations, followed by the lifecycle
/// marker and owner annotation of another worker, directly to an operator
/// prompt. Treat only that exact binary-owned signature as contamination. The
/// worker annotation is required so ordinary prompt prose mentioning these
/// words is preserved.
fn strip_active_projection_weld(text: &str) -> &str {
    const GROUP_WELDS: [&str; 4] = [
        "Runningrunning",
        "Lostlost",
        "Blocked by quotaquota-blocked",
        "Needs integrationneeds-integration",
    ];
    const LIFECYCLE_MARKERS: [&str; 10] =
        ["⚠️", "🟡", "🚧", "☑️", "📥", "⛔", "🔄", "❔", "⏭️", "⏳"];

    GROUP_WELDS
        .iter()
        .filter_map(|signature| {
            let index = text.find(signature)?;
            let prefix = text[..index].trim_end();
            if prefix.is_empty() {
                return None;
            }
            let leaked = &text[index + signature.len()..];
            let marker = LIFECYCLE_MARKERS
                .iter()
                .find(|marker| leaked.starts_with(**marker))?;
            leaked[marker.len()..]
                .trim_start()
                .starts_with("[#subagent:")
                .then_some((index, prefix))
        })
        .min_by_key(|(index, _)| *index)
        .map_or(text, |(_, prefix)| prefix)
}

/// Project the binary-owned `### ` navigation heading onto every non-empty
/// top-level queue list item without reparsing or re-rendering the row.
///
/// This text-local form is used by maintenance even when no semantic queue
/// mutation occurs.  It deliberately preserves every other byte, including an
/// auto-struck explanation outside the strike wrapper.  Legacy
/// `~~### text~~` / `~### text~` rows are healed by moving the heading in front
/// of the strike markup.
pub fn normalize_top_level_navigation_headings(body: &str) -> Option<String> {
    let mut changed = false;
    let mut out = String::with_capacity(body.len());
    let mut fence_closer: Option<&str> = None;

    for raw in body.split_inclusive('\n') {
        let (line, newline) = raw
            .strip_suffix('\n')
            .map_or((raw, ""), |line| (line, "\n"));
        let trimmed = line.trim();

        // List-looking evidence inside a multiline queue prompt or Markdown
        // code fence is payload, not a top-level queue row. Keep it byte-exact.
        if let Some(closer) = fence_closer {
            out.push_str(line);
            out.push_str(newline);
            if trimmed == closer || (matches!(closer, "```" | "~~~") && trimmed.starts_with(closer))
            {
                fence_closer = None;
            }
            continue;
        }
        if is_prompt_fence_open(trimmed) || is_completed_fence_open(trimmed) {
            fence_closer = Some("~~~");
            out.push_str(line);
            out.push_str(newline);
            continue;
        }
        if is_bare_fence_open(trimmed) {
            fence_closer = Some("---");
            out.push_str(line);
            out.push_str(newline);
            continue;
        }
        if let Some(closer) = markdown_code_fence_marker(trimmed) {
            fence_closer = Some(closer);
            out.push_str(line);
            out.push_str(newline);
            continue;
        }

        let normalized = split_list_item(line).and_then(|(indent, marker, content)| {
            if indent != 0
                || content.trim().is_empty()
                || content.starts_with("### ")
                || agent_doc_markdown_ast::overlay::is_ignored_list_comment(content)
                // `#treestatusquery`: a status query and its binary-owned
                // Status row are not navigation rows.
                || agent_doc_markdown_ast::tree_status_row::status_query_kind(content).is_some()
                || agent_doc_markdown_ast::tree_status_row::is_tree_status_head_body(content)
            {
                return None;
            }
            let marker = marker.as_deref().unwrap_or("-");
            if let Some(rest) = content.strip_prefix("~~### ") {
                Some(format!("{marker} ### ~~{rest}"))
            } else if let Some(rest) = content.strip_prefix("~### ") {
                Some(format!("{marker} ### ~{rest}"))
            } else {
                Some(format!("{marker} ### {content}"))
            }
        });
        if let Some(normalized) = normalized {
            changed = true;
            out.push_str(&normalized);
        } else {
            out.push_str(line);
        }
        out.push_str(newline);
    }

    changed.then_some(out)
}

/// Parse a queue body into entries paired with their byte range within `body`.
///
/// Each range spans the entry's full source extent — including fence open/close
/// lines and the trailing newline — so a caller can excise an exact entry by
/// range. [`parse`] is the entry-only thin wrapper over this. This is the SINGLE
/// source of queue-head segmentation (multiline `---`/```/~~~ fenced Prompt heads
/// included): any second enumerator that disagrees lets a head class evade the
/// strike/consume path. `markdown_ast::item_nodes` mirrors the canonical
/// `---`/`~~~prompt`/`~~~done` item surfaces and cross-crate integration tests
/// lock its ordering to this parser (#qnoise-multiline-strike,
/// #multilineheadbullet).
/// [`parse`] with each entry's byte range in `body`. A
/// [`QueueEntry::StrayCloseText`] entry spans from the stray text to the end
/// of the body.
pub fn parse_spans(body: &str) -> Result<Vec<(QueueEntry, std::ops::Range<usize>)>> {
    let Some(stray_start) = agent_doc_element::element::stray_close_text_start_in_body(body) else {
        return parse_fragment_spans(body);
    };
    let mut entries = parse_fragment_spans(&body[..stray_start])?;
    entries.push((
        QueueEntry::StrayCloseText(body[stray_start..].to_string()),
        stray_start..body.len(),
    ));
    Ok(entries)
}

/// `#preflightqueuescale`: a bounded, content-keyed memo for [`parse_spans`]
/// (see [`agent_doc_element::content_memo`]).
///
/// One preflight or closeout pass derives the queue graph from the same
/// document text dozens of times (ownership plans, claim holds, continuation,
/// blockers), and every derivation re-parsed every queue body with the inline
/// Markdown grammar. On a 684 KB session whose largest queue body was 49 KB,
/// that one body cost ~65 ms per parse and was parsed hundreds of times per
/// pass. [`parse_spans`] is a pure function of the body text, so a memo keyed
/// by the exact body bytes cannot go stale.
pub mod parse_spans_memo {
    use super::QueueEntry;
    use agent_doc_element::content_memo::ContentMemo;
    use std::cell::{Cell, RefCell};

    type Spans = Vec<(QueueEntry, std::ops::Range<usize>)>;

    /// Bodies at least this large are counted by [`large_evaluations`].
    pub const LARGE_BODY_BYTES: usize = 1024;

    thread_local! {
        // 64 bodies: a pass that walks every queue of a large session (two
        // dozen run components) must not evict the bodies it reads next
        // (`#incrementalreconcile`).
        // Small bodies too: each still runs a tree-sitter inline parse.
        pub(super) static MEMO: RefCell<ContentMemo<Spans>> =
            const { RefCell::new(ContentMemo::new(1, 64, 4 * 1024 * 1024)) };
        pub(super) static LARGE_EVALUATIONS: Cell<u64> = const { Cell::new(0) };
    }

    /// How many times this thread actually parsed a queue body of at least
    /// [`LARGE_BODY_BYTES`] (memo hits are not parses). Counted inside the
    /// parser, so bounded-work regression tests read the delta across a pass
    /// independently of wall-clock time and of the memo being in place.
    pub fn large_evaluations() -> u64 {
        LARGE_EVALUATIONS.with(Cell::get)
    }
}

fn parse_spans_uncached(body: &str) -> Result<Vec<(QueueEntry, std::ops::Range<usize>)>> {
    if body.len() >= parse_spans_memo::LARGE_BODY_BYTES {
        parse_spans_memo::LARGE_EVALUATIONS.with(|count| count.set(count.get() + 1));
    }
    let body_len = body.len();
    // A code span opened inside a list item ends before the next list item
    // (`#operatorrepliesnested`). A span opened inside a closed queue fence
    // (`---` / `~~~prompt` / `~~~done` / a Markdown code fence) ends at that
    // fence: an unmatched backtick in a pasted report must not hide the list
    // markers of rows after the closer (`#lineageack`). The marker offset
    // mirrors the item test below, including the
    // `#queue-line-leading-backtick-drop` stray tick.
    let inline_code_ranges = fence_bounded_inline_code_ranges(body);
    // Mirror `str::lines()` line content while retaining each line's byte start,
    // so entry ranges are exact even across `\r\n` and a missing trailing newline.
    let mut lines: Vec<&str> = Vec::new();
    let mut line_starts: Vec<usize> = Vec::new();
    let mut pos = 0usize;
    for raw in body.split_inclusive('\n') {
        line_starts.push(pos);
        let without_nl = raw.strip_suffix('\n').unwrap_or(raw);
        lines.push(without_nl.strip_suffix('\r').unwrap_or(without_nl));
        pos += raw.len();
    }
    let span = |start_line: usize, end_line: usize| -> std::ops::Range<usize> {
        let start = line_starts.get(start_line).copied().unwrap_or(body_len);
        let end = line_starts.get(end_line).copied().unwrap_or(body_len);
        start..end
    };

    // `#queue-unwrapped-fenced-task`: editor-authored queue tasks are sometimes
    // pasted as a prose introduction, a fenced quote/log, and a trailing
    // explicit request, without a list marker or `~~~prompt` wrapper. That is
    // one lossless multiline task, not a collection of inert noise lines. Keep
    // the recovery deliberately narrow: every queue-native directive still
    // wins, the Markdown fence must be balanced, and prose before the first or
    // after the final fence must be an unmistakable request. This admits the live
    // `backend.md` shape without promoting arbitrary pasted console output.
    if let Some((start_line, end_line, text)) = recover_unwrapped_fenced_prompt(&lines) {
        return Ok(vec![(
            QueueEntry::Prompt(QueuePrompt {
                note: None,
                text,
                multiline: true,
                indent: 0,
                ordered_marker: None,
            }),
            span(start_line, end_line + 1),
        )]);
    }

    let mut entries: Vec<(QueueEntry, std::ops::Range<usize>)> = Vec::new();
    let mut i = 0;
    // A bare prose head is intentional only at a queue-item boundary: after a
    // list item or thematic separator. Other unexpected prose remains inert
    // `Freeform`, preserving the polluted-queue recovery contract.
    let mut bare_prompt_allowed = false;

    while i < lines.len() {
        let start_i = i;
        let line = lines[i];
        let trimmed = line.trim();

        if trimmed.is_empty() {
            i += 1;
            continue;
        }

        // Display-only duplicate-id diagnostics are regenerated by prompt-id
        // admission. Drop them at the parser boundary so their blockquote text
        // cannot become continuation work, selection, claim/steering input, or
        // answer evidence (`#duplicatequeuediagnostic`).
        if crate::prompt_identity::is_duplicate_directive_diagnostic_line(line) {
            i += 1;
            bare_prompt_allowed = false;
            continue;
        }

        // Top-level empty Markdown list markers are editor placeholders, not
        // queue content. In particular, pressing Enter after a `- prompt`
        // commonly leaves a trailing `- ` row. If that row survives parsing as
        // `Freeform`, the next queue-maintenance render normalizes it to a
        // visible bare `-`, making Run Agent Doc appear to have injected an
        // empty queue item. Drop the placeholder before it can become a queue
        // node; real neighboring entries retain their original order and
        // source shape.
        if line_is_empty_list_placeholder(line) {
            i += 1;
            continue;
        }

        // `#blanksubitem`: an indented empty marker is a comment leaf the
        // operator left under a row. Keep its exact bytes as its own span so a
        // projection moves it with its neighbors instead of stranding it.
        if agent_doc_element_queue::subprompts::is_blank_subitem_line(line) {
            entries.push((QueueEntry::Freeform(line.to_string()), span(i, i + 1)));
            bare_prompt_allowed = false;
            i += 1;
            continue;
        }

        // `#multilinequeuehead`: a bullet-less title line plus a fenced pasted
        // block, introduced by a `---` separator or pasted directly beneath
        // another multi-line item, is its own head. The grammar is shared with
        // the Markdown-AST overlay (`queue_fenced_title_block`) so both
        // enumerators segment alike.
        let after_multiline_item = matches!(
            entries.last(),
            Some((QueueEntry::Prompt(prompt) | QueueEntry::Completed(prompt), _)) if prompt.multiline
        );
        if let Some(block) = queue_fenced_title_block(&lines, i, after_multiline_item) {
            entries.push((
                QueueEntry::Prompt(QueuePrompt {
                    note: None,
                    text: lines[i..=block.last_text_line].join("\n"),
                    multiline: true,
                    indent: 0,
                    ordered_marker: None,
                }),
                span(start_i, block.last_line + 1),
            ));
            i = block.last_line + 1;
            bare_prompt_allowed = true;
            continue;
        }

        // A recovered prose + fenced-evidence task can follow already-completed
        // queue rows. Re-run the narrow recovery against the remaining suffix
        // before parsing any list-looking lines inside the evidence fence.
        if let Some((relative_start, relative_end, text)) =
            recover_unwrapped_fenced_prompt(&lines[i..])
        {
            debug_assert_eq!(relative_start, 0);
            let end_i = i + relative_end;
            entries.push((
                QueueEntry::Prompt(QueuePrompt {
                    note: None,
                    text,
                    multiline: true,
                    indent: 0,
                    ordered_marker: None,
                }),
                span(i, end_i + 1),
            ));
            i = end_i + 1;
            bare_prompt_allowed = true;
            continue;
        }

        // Ordinary Markdown evidence fences are inert queue content. Consume a
        // balanced block as one Freeform entry so bullets and ordered lines in
        // pasted logs can never become independent queue prompts.
        if let Some(closer) = markdown_code_fence_marker(trimmed)
            && let Some(close_idx) = (i + 1..lines.len()).find(|&j| lines[j].trim() == closer)
        {
            entries.push((
                QueueEntry::Freeform(lines[i..=close_idx].join("\n")),
                span(start_i, close_idx + 1),
            ));
            bare_prompt_allowed = false;
            i = close_idx + 1;
            continue;
        }

        if crate::queue_command::is_slash_command(trimmed) {
            entries.push((
                QueueEntry::Prompt(QueuePrompt {
                    note: None,
                    text: trimmed.to_string(),
                    multiline: false,
                    indent: 0,
                    ordered_marker: None,
                }),
                span(start_i, start_i + 1),
            ));
            bare_prompt_allowed = false;
            i += 1;
            continue;
        }

        // A queue item is `- <text>` or `<digits>. <text>`, but the prefix alone
        // is not admission evidence: the same bytes can be an inline-code string.
        // Keep the `#queue-line-leading-backtick-drop` recovery for an unmatched
        // stray opening tick, then use the inline Markdown AST to reject the
        // candidate whenever its marker is actually inside a code span.
        let (item_line, marker_byte) = match line.strip_prefix('`') {
            Some(rest) if split_list_item(rest).is_some() => {
                let indent = rest.len() - rest.trim_start_matches(' ').len();
                (rest, line_starts[start_i] + 1 + indent)
            }
            _ => {
                let indent = line.len() - line.trim_start_matches(' ').len();
                (line, line_starts[start_i] + indent)
            }
        };
        let item_line = (!inline_code_ranges
            .iter()
            .any(|range| range.contains(&marker_byte)))
        .then_some(item_line);
        // `#queuenest` / `#f1s3`: accept indented unordered and ordered list
        // items, retaining both indentation and the exact source marker.
        // Before this, `1. <text>` fell through to inert `Freeform`. Capturing
        // the marker as data lets `render` preserve every operator-authored byte
        // while the ordered-list projection derives `after=` edges.
        if let Some((indent, ordered_marker, rest)) = item_line.and_then(split_list_item) {
            if let Some(end_i) =
                agent_doc_markdown_ast::overlay::response_row_child_end(&lines, i, indent)
            {
                for (row, line) in lines.iter().enumerate().take(end_i).skip(i) {
                    entries.push((
                        QueueEntry::Freeform((*line).to_string()),
                        span(row, row + 1),
                    ));
                }
                bare_prompt_allowed = false;
                i = end_i;
                continue;
            }
            // `#responserowqueuehead`: an orphaned generated response-structure
            // row (`**Summary:** …` without its `**Response [#r-…]**` parent)
            // is binary-owned metadata, never an executable queue head.
            if let Some(end_i) = agent_doc_markdown_ast::overlay::inert_list_child_end(
                &lines, i, indent,
            )
            .or_else(|| {
                agent_doc_markdown_ast::overlay::generated_response_structure_row_end(
                    &lines, i, indent,
                )
            }) {
                entries.push((
                    QueueEntry::Freeform(lines[i..end_i].join("\n")),
                    span(start_i, end_i),
                ));
                bare_prompt_allowed = false;
                i = end_i;
                continue;
            }
            let item_content = if indent == 0 {
                strip_top_level_queue_heading(rest)
            } else {
                rest
            };
            // `#embeddedterminalqueueheading`: a completed heading can be
            // accidentally re-admitted as the literal text of another queue
            // row (`- 📥 - ### ~~done~~`). Normalize that projection echo
            // back to its terminal form before prompt classification.
            let item_content =
                agent_doc_markdown_ast::overlay::embedded_terminal_queue_heading(item_content)
                    .unwrap_or(item_content);
            // A torn active-work projection is binary metadata, not part of
            // the runnable prompt. Normalize it before any queue identity or
            // claimability decision so normal projection can heal the row.
            let item_content = strip_active_projection_weld(item_content);
            // `#pipeprompt` / `#foldprompt`: a row ending in ` |` or ` >` folds
            // its block into one head, the shape a tracked `do` folds its
            // prose into.
            if let Some(end_i) =
                agent_doc_markdown_ast::overlay::edge_block_end(&lines, i, item_content).or_else(
                    || {
                        agent_doc_markdown_ast::overlay::tracked_do_context_block_end(
                            &lines,
                            i,
                            item_content,
                        )
                    },
                )
            {
                let completed = parse_completed_inline_with_note(item_content);
                let (head, note) = completed.map_or((item_content, None), |(head, note)| {
                    (strip_top_level_queue_heading(head), note)
                });
                let mut text = head.to_string();
                for child in &lines[i + 1..end_i] {
                    text.push('\n');
                    text.push_str(child);
                }
                let prompt = QueuePrompt {
                    text,
                    multiline: false,
                    indent,
                    ordered_marker,
                    note: note.map(str::to_string),
                };
                let entry = if completed.is_some() {
                    QueueEntry::Completed(prompt)
                } else {
                    QueueEntry::Prompt(prompt)
                };
                entries.push((entry, span(start_i, end_i)));
                bare_prompt_allowed = false;
                i = end_i;
                continue;
            }
            let entry = if item_content.trim().is_empty() {
                // An editor's trailing `- ` placeholder carries no work. Keep
                // its bytes, but never surface an empty runnable queue head.
                QueueEntry::Freeform(line.to_string())
            } else if agent_doc_markdown_ast::overlay::is_ignored_list_comment(item_content) {
                // Dedicated Markdown/Obsidian list comments are document
                // annotations, not runnable queue prompts. Freeform retains
                // every authored byte through parse/render.
                QueueEntry::Freeform(line.to_string())
            } else if let Some((completed, note)) = parse_completed_inline_with_note(item_content) {
                // Older documents put the navigation heading inside the strike
                // wrapper (`~~### text~~`).  Treat it as presentation there too
                // and let render heal the row to `### ~~text~~`.
                let completed = if indent == 0 {
                    strip_top_level_queue_heading(completed)
                } else {
                    completed
                };
                QueueEntry::Completed(QueuePrompt {
                    text: completed.to_string(),
                    multiline: false,
                    indent,
                    ordered_marker,
                    note: note.map(str::to_string),
                })
            } else if is_reference_directive(item_content) {
                // Optional-`do` grammar (Stage 1): a `re [#id]` / `re #id` line
                // *references* a tracked id without executing it. Preserve it
                // verbatim as `Freeform` so it is never run, synced, or reaped.
                QueueEntry::Freeform(line.to_string())
            } else {
                // `#queuecruft`: a free-text item owns indented continuation
                // lines beneath it. Column-zero prose starts another queue
                // head (`#queuefreetextsplit`). Continuations are part of the
                // item's text, so admission,
                // consume, removal and every entry-level reorder move or drop the
                // whole item; none can strand a continuation line as orphaned
                // `Freeform` residue. The raw lines are kept verbatim after a
                // `\n` so `render` stays byte-preserving.
                let mut end_i = i + 1;
                if agent_doc_markdown_ast::overlay::queue_item_accepts_continuation(item_content) {
                    let mut continuation =
                        agent_doc_markdown_ast::overlay::QueueContinuationState::default();
                    while end_i < lines.len() && continuation.accepts_line(lines[end_i]) {
                        end_i += 1;
                    }
                }
                if end_i > i + 1 {
                    let mut text = item_content.to_string();
                    for continuation in &lines[i + 1..end_i] {
                        text.push('\n');
                        text.push_str(continuation);
                    }
                    // `- ~~first` + `rest~~`: the strike wraps the whole item.
                    let entry = match parse_completed_inline_with_note(&text) {
                        Some((completed, note)) => QueueEntry::Completed(QueuePrompt {
                            text: completed.to_string(),
                            multiline: false,
                            indent,
                            ordered_marker,
                            note: note.map(str::to_string),
                        }),
                        None => QueueEntry::Prompt(QueuePrompt {
                            text,
                            multiline: false,
                            indent,
                            ordered_marker,
                            note: None,
                        }),
                    };
                    entries.push((entry, span(start_i, end_i)));
                    bare_prompt_allowed = true;
                    i = end_i;
                    continue;
                }
                QueueEntry::Prompt(QueuePrompt {
                    note: None,
                    text: item_content.to_string(),
                    multiline: false,
                    indent,
                    ordered_marker,
                })
            };
            entries.push((entry, span(start_i, start_i + 1)));
            bare_prompt_allowed =
                agent_doc_markdown_ast::overlay::queue_item_accepts_continuation(item_content);
            i += 1;
            continue;
        }

        if let Some(rest) = trimmed.strip_prefix("preset ") {
            let preset = rest.trim();
            if !preset.is_empty() {
                entries.push((
                    QueueEntry::Preset(preset.to_string()),
                    span(start_i, start_i + 1),
                ));
                bare_prompt_allowed = false;
                i += 1;
                continue;
            }
        }

        if let Some(rest) = trimmed.strip_prefix("dispatch ") {
            let preset = rest.trim();
            if !preset.is_empty() {
                entries.push((
                    QueueEntry::Dispatch(preset.to_string()),
                    span(start_i, start_i + 1),
                ));
                bare_prompt_allowed = false;
                i += 1;
                continue;
            }
        }

        if is_start_fence(trimmed) {
            let datetime = parse_start_datetime(trimmed);
            entries.push((QueueEntry::StartFence(datetime), span(start_i, start_i + 1)));
            bare_prompt_allowed = false;
            i += 1;
            continue;
        }

        if is_stop_fence(trimmed) {
            entries.push((QueueEntry::StopFence, span(start_i, start_i + 1)));
            bare_prompt_allowed = false;
            i += 1;
            continue;
        }

        if is_completed_fence_open(trimmed) || is_prompt_fence_open(trimmed) {
            let completed = is_completed_fence_open(trimmed);
            let closer = fence_closer(trimmed);
            // Only treat the line as a fence-open when a matching closer
            // exists ahead. An unclosed fence is preserved as a `Freeform`
            // separator and the following lines parse normally, so a polluted
            // queue (stray ``` / ~~~ from merged prose) cannot swallow the real
            // queue items beneath it (#jb-run-agent-doc-response-queue-contamination).
            if let Some(close_idx) = (i + 1..lines.len()).find(|&j| lines[j].trim() == closer) {
                let text = lines[i + 1..close_idx].join("\n");
                if !text.trim().is_empty() {
                    let prompt = QueuePrompt {
                        note: None,
                        text,
                        multiline: true,
                        indent: 0,
                        ordered_marker: None,
                    };
                    let entry = if completed {
                        QueueEntry::Completed(prompt)
                    } else {
                        QueueEntry::Prompt(prompt)
                    };
                    entries.push((entry, span(start_i, close_idx + 1)));
                }
                i = close_idx + 1;
                bare_prompt_allowed = true;
                continue;
            }
            entries.push((
                QueueEntry::Freeform(line.to_string()),
                span(start_i, start_i + 1),
            ));
            bare_prompt_allowed = false;
            i += 1;
            continue;
        }

        if is_bare_fence_open(trimmed) {
            // A bare `---` is a fence only when a closing `---` follows;
            // otherwise it is a stray separator preserved as `Freeform` so the
            // remaining lines (presets, real `do [#id]` items) still parse.
            // A `---` inside a pasted code fence never closes it
            // (`#multilinequeuehead`).
            if let Some(close_idx) = queue_bare_fence_close(&lines, i) {
                let text = lines[i + 1..close_idx].join("\n");
                if !text.trim().is_empty() {
                    entries.push((
                        QueueEntry::Prompt(QueuePrompt {
                            note: None,
                            text,
                            multiline: true,
                            indent: 0,
                            ordered_marker: None,
                        }),
                        span(start_i, close_idx + 1),
                    ));
                }
                i = close_idx + 1;
                bare_prompt_allowed = true;
                continue;
            }
            // `#multilinequeuehead`: an unclosed `---` directly above a
            // title-plus-fence head is that head's leading separator, not a
            // stray line that a later `---` could pair with.
            if let Some(block) = queue_fenced_title_block(&lines, i + 1, true) {
                entries.push((
                    QueueEntry::Prompt(QueuePrompt {
                        note: None,
                        text: lines[i + 1..=block.last_text_line].join("\n"),
                        multiline: true,
                        indent: 0,
                        ordered_marker: None,
                    }),
                    span(start_i, block.last_line + 1),
                ));
                i = block.last_line + 1;
                bare_prompt_allowed = true;
                continue;
            }
            entries.push((
                QueueEntry::Freeform(line.to_string()),
                span(start_i, start_i + 1),
            ));
            i += 1;
            continue;
        }

        if matches!(trimmed, "***" | "___") {
            entries.push((
                QueueEntry::Freeform(line.to_string()),
                span(start_i, start_i + 1),
            ));
            i += 1;
            continue;
        }

        // `#weldedterminalrow`: a retained lifecycle projection can leave a
        // short character fragment immediately in front of an otherwise
        // canonical terminal queue row (the live incident was
        // `n- ### ~~...~~`).  Without the list marker at column zero, the
        // generic bare-prose recovery below promotes that already-completed
        // row back to executable work.  An immediately following canonical
        // Response child is binary-owned proof that this is a damaged
        // terminal row, not operator prose that merely mentions strike syntax.
        // Recover the terminal identity here; the following response tree is
        // still parsed by the existing generated-structure branch.
        if let Some((completed, note)) = welded_terminal_row_with_response(&lines, i) {
            entries.push((
                QueueEntry::Completed(QueuePrompt {
                    text: completed.to_string(),
                    multiline: false,
                    indent: 0,
                    ordered_marker: None,
                    note: note.map(str::to_string),
                }),
                span(start_i, start_i + 1),
            ));
            bare_prompt_allowed = false;
            i += 1;
            continue;
        }

        // Operator-entered diagnostic queue heads are often typed as prose plus a
        // fenced log followed by a `---` separator rather than wrapped in an
        // opening `---` fence. Treat that block as one multiline prompt and
        // consume the separator with it so closeout can strike/consume the exact
        // visible head (#qfreetext-sep). Keep ordinary malformed prose without a
        // diagnostic fence as Freeform so legacy fixed-point cleanup does not
        // promote stray notes into runnable prompts.
        //
        // `#queueinsideresponse`: the head is column-0 prose. An indented
        // continuation under a response row stays prose. The span also stays
        // closed when it would cross another queue row outside a code fence:
        // on 2026-12-23 the continuation "Total CI time…" under
        // [#q-da4cecac6814] became this prompt because a later follow-up held
        // ``` and a later line was `---`, and lifecycle projection wrote it
        // back as a column-0 `📥` row between plan items 3 and 4.
        if agent_doc_markdown_ast::overlay::queue_bare_prompt_start_line(line)
            && let Some(close_idx) = (i + 1..lines.len()).find(|&j| lines[j].trim() == "---")
            && !fenced_head_span_crosses_queue_row(&lines, i, close_idx)
        {
            let text = lines[i..close_idx].join("\n");
            if !text.trim().is_empty() && (text.contains("```") || text.contains("~~~")) {
                entries.push((
                    QueueEntry::Prompt(QueuePrompt {
                        note: None,
                        text,
                        multiline: true,
                        indent: 0,
                        ordered_marker: None,
                    }),
                    span(start_i, close_idx + 1),
                ));
                i = close_idx + 1;
                bare_prompt_allowed = true;
                continue;
            }
        }

        // `#queuefreetextsplit`: a column-zero prose paragraph is actionable
        // queue work, not inert residue and not lazy continuation of the list
        // item above. Represent it as the established multiline prompt surface
        // so claim, exact-span consumption, and answered-head strike all share
        // the same node model. Rewrites normalize the bare source to `---`
        // prompt fences, just like recovered title-plus-evidence heads.
        if (bare_prompt_allowed
            || agent_doc_markdown_ast::overlay::queue_bare_prompt_block_has_quote(&lines, i))
            && agent_doc_markdown_ast::overlay::queue_bare_prompt_start_line(line)
        {
            let mut end_i = i + 1;
            while end_i < lines.len()
                && agent_doc_markdown_ast::overlay::queue_bare_prompt_continuation_line(
                    lines[end_i],
                )
            {
                end_i += 1;
            }
            // `#dupwrite2`: a one-line bare head is a row typed before its
            // `- `; it renders as that list row. Only a multi-line paragraph
            // (or one with a blockquote) needs the `---` prompt fence, which
            // a one-line head would turn into a thematic break plus a setext
            // heading.
            entries.push((
                QueueEntry::Prompt(QueuePrompt {
                    note: None,
                    text: lines[i..end_i].join("\n"),
                    multiline: end_i - i > 1,
                    indent: 0,
                    ordered_marker: None,
                }),
                span(start_i, end_i),
            ));
            bare_prompt_allowed = false;
            i = end_i;
            continue;
        }

        // Unrecognized line: preserve verbatim instead of failing the parse so
        // queue consume/resume/dispatch guards stay resilient to a polluted
        // queue body (#jb-run-agent-doc-response-queue-contamination). The line
        // is preserved as-is and never treated as an actionable item.
        entries.push((
            QueueEntry::Freeform(line.to_string()),
            span(start_i, start_i + 1),
        ));
        bare_prompt_allowed = false;
        i += 1;
    }

    Ok(entries)
}

/// Recover a terminal list row whose column-zero marker has one short fragment
/// welded in front of it by a retained projection.
///
/// The generated Response child is the positive ownership witness.  Without
/// it, arbitrary prose containing `- ### ~~...~~` remains ordinary authored
/// text and follows the normal bare-prompt rules.
fn welded_terminal_row_with_response<'a>(
    lines: &[&'a str],
    line_index: usize,
) -> Option<(&'a str, Option<&'a str>)> {
    let line = *lines.get(line_index)?;
    if line.trim_start() != line {
        return None;
    }
    let marker = "- ### ";
    let marker_at = line.find(marker)?;
    let fragment = &line[..marker_at];
    if fragment.is_empty()
        || fragment.len() > 8
        || !fragment.chars().all(|ch| ch.is_ascii_alphanumeric())
    {
        return None;
    }
    agent_doc_markdown_ast::overlay::response_row_child_end(lines, line_index + 1, 2)?;
    parse_completed_inline_with_note(&line[marker_at + marker.len()..])
}

/// Recover one operator-authored task that was pasted directly into the queue
/// without the canonical list/fence wrapper.
///
/// The shape must contain prose before a balanced Markdown code fence and an
/// explicit request after the final fence. Any queue-native syntax outside the
/// code fence disables recovery so normal mixed queues and corruption guards
/// keep their existing semantics.
fn recover_unwrapped_fenced_prompt(lines: &[&str]) -> Option<(usize, usize, String)> {
    let start_line = lines.iter().position(|line| !line.trim().is_empty())?;
    let end_line = lines
        .iter()
        .rposition(|line| !line.trim().is_empty() && !line_is_empty_list_placeholder(line))?;

    let mut open_fence: Option<&'static str> = None;
    let mut first_fence_line = None;
    let mut last_fence_line = None;

    for (line_index, line) in lines.iter().enumerate().take(end_line + 1).skip(start_line) {
        let trimmed = line.trim();
        if let Some(marker) = open_fence {
            if trimmed == marker {
                open_fence = None;
                last_fence_line = Some(line_index);
            }
            continue;
        }

        if let Some(marker) = markdown_code_fence_marker(trimmed) {
            open_fence = Some(marker);
            first_fence_line.get_or_insert(line_index);
            continue;
        }

        if !trimmed.is_empty() && line_has_queue_native_syntax(line) {
            return None;
        }
    }

    if open_fence.is_some() {
        return None;
    }
    let first_fence_line = first_fence_line?;
    let last_fence_line = last_fence_line?;
    if first_fence_line <= start_line {
        return None;
    }
    if !lines[start_line..first_fence_line]
        .iter()
        .any(|line| !line.trim().is_empty())
    {
        return None;
    }

    let request_prefix = lines[start_line..first_fence_line]
        .iter()
        .map(|line| line.trim())
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let request_tail = lines[last_fence_line + 1..=end_line]
        .iter()
        .map(|line| line.trim())
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if !tail_is_explicit_request(&request_prefix) && !tail_is_explicit_request(&request_tail) {
        return None;
    }

    Some((
        start_line,
        end_line,
        lines[start_line..=end_line].join("\n"),
    ))
}

fn line_is_empty_list_placeholder(line: &str) -> bool {
    agent_doc_element_queue::subprompts::is_empty_list_placeholder_line(line)
}

/// Drop top-level empty list markers that parse does not admit as entries.
///
/// A runtime projection replaces only entry spans, so an unspanned gap used to
/// survive the splice and get written back under the neighboring row. Lines
/// inside a real span (a fenced payload, a comment, a prompt) stay. An indented
/// blank subitem (`      - `) is its own comment-leaf span, so it stays where
/// the operator put it (`#blanksubitem`).
pub fn strip_unspanned_empty_list_placeholders(body: &str) -> Result<String> {
    let spans = parse_spans(body)?;
    let mut covered = vec![false; body.len()];
    for (_, range) in &spans {
        let end = range.end.min(body.len());
        if range.start < end {
            covered[range.start..end].fill(true);
        }
    }
    let mut out = String::with_capacity(body.len());
    let mut offset = 0usize;
    for line in body.split_inclusive('\n') {
        let start = offset;
        offset += line.len();
        let core = line.trim_end_matches(['\n', '\r']);
        let inside = covered[start..offset].iter().any(|flag| *flag);
        if !inside && line_is_empty_list_placeholder(core) {
            continue;
        }
        out.push_str(line);
    }
    Ok(out)
}

fn markdown_code_fence_marker(line: &str) -> Option<&'static str> {
    if line.starts_with("```") {
        Some("```")
    } else if line.starts_with("~~~")
        && !matches!(line, "~~~prompt" | "~~~done" | "~~~start" | "~~~stop")
    {
        Some("~~~")
    } else {
        None
    }
}

/// Whether `lines[start + 1..end]` holds a queue row outside a code fence.
///
/// A `#qfreetext-sep` head may quote list-shaped lines inside its log fence.
/// A row outside that fence belongs to the queue already, so the head must
/// not swallow it (`#queueinsideresponse`).
fn fenced_head_span_crosses_queue_row(lines: &[&str], start: usize, end: usize) -> bool {
    let mut fence: Option<&str> = None;
    for line in lines.iter().take(end).skip(start + 1) {
        let trimmed = line.trim();
        if let Some(closer) = fence {
            if trimmed == closer {
                fence = None;
            }
            continue;
        }
        if let Some(closer) = markdown_code_fence_marker(trimmed) {
            fence = Some(closer);
            continue;
        }
        if split_list_item(line).is_some() {
            return true;
        }
    }
    false
}

/// Inclusive line ranges of closed queue fences in `lines`.
///
/// An unclosed opener is not a fence: the parser keeps it as `Freeform` so
/// later rows stay addressable. Pairing matches [`parse_spans_uncached`].
pub(crate) fn closed_queue_fence_line_ranges(lines: &[&str]) -> Vec<(usize, usize)> {
    let mut fences = Vec::new();
    let mut index = 0usize;
    while index < lines.len() {
        let trimmed = lines[index].trim();
        let close = if is_bare_fence_open(trimmed) {
            queue_bare_fence_close(lines, index)
        } else if is_prompt_fence_open(trimmed) || is_completed_fence_open(trimmed) {
            (index + 1..lines.len()).find(|&candidate| lines[candidate].trim() == "~~~")
        } else if let Some(closer) = markdown_code_fence_marker(trimmed) {
            (index + 1..lines.len()).find(|&candidate| lines[candidate].trim() == closer)
        } else {
            None
        };
        if let Some(close) = close {
            fences.push((index, close));
            index = close + 1;
            continue;
        }
        index += 1;
    }
    fences
}

fn list_item_marker_offset(line: &str) -> Option<usize> {
    match line.strip_prefix('`') {
        Some(rest) if split_list_item(rest).is_some() => {
            split_list_item(rest).map(|(indent, _, _)| 1 + indent)
        }
        _ => split_list_item(line).map(|(indent, _, _)| indent),
    }
}

/// Inline-code ranges of `body`, each confined to one closed queue fence or
/// to the gap between fences (`#lineageack`).
fn fence_bounded_inline_code_ranges(body: &str) -> Vec<std::ops::Range<usize>> {
    let mut lines = Vec::new();
    let mut line_starts = Vec::new();
    let mut pos = 0usize;
    for raw in body.split_inclusive('\n') {
        line_starts.push(pos);
        let without_nl = raw.strip_suffix('\n').unwrap_or(raw);
        lines.push(without_nl.strip_suffix('\r').unwrap_or(without_nl));
        pos += raw.len();
    }
    let line_end = |index: usize| line_starts.get(index + 1).copied().unwrap_or(body.len());
    let fences = closed_queue_fence_line_ranges(&lines);
    let mut segments = Vec::new();
    let mut cursor = 0usize;
    for (open, close) in fences {
        let fence_start = line_starts[open];
        let before = line_starts.get(cursor).copied().unwrap_or(0);
        if fence_start > before {
            segments.push(before..fence_start);
        }
        segments.push(fence_start..line_end(close));
        cursor = close + 1;
    }
    let tail = line_starts.get(cursor).copied().unwrap_or(body.len());
    if tail < body.len() {
        segments.push(tail..body.len());
    } else if segments.is_empty() && !body.is_empty() {
        segments.push(0..body.len());
    }
    let mut ranges = Vec::new();
    for segment in segments {
        let local = agent_doc_markdown_ast::inline_code_ranges_within_list_items(
            &body[segment.clone()],
            list_item_marker_offset,
        );
        for range in local {
            ranges.push((range.start + segment.start)..(range.end + segment.start));
        }
    }
    ranges
}

fn line_has_queue_native_syntax(line: &str) -> bool {
    let trimmed = line.trim();
    let item_line = match line.strip_prefix('`') {
        Some(rest) if split_list_item(rest).is_some() => rest,
        _ => line,
    };
    crate::queue_command::is_slash_command(trimmed)
        || split_list_item(item_line).is_some_and(|(_, _, rest)| !rest.trim().is_empty())
        || trimmed
            .strip_prefix("preset ")
            .is_some_and(|rest| !rest.trim().is_empty())
        || trimmed
            .strip_prefix("dispatch ")
            .is_some_and(|rest| !rest.trim().is_empty())
        || is_start_fence(trimmed)
        || is_stop_fence(trimmed)
        || is_completed_fence_open(trimmed)
        || is_prompt_fence_open(trimmed)
        || is_bare_fence_open(trimmed)
}

fn tail_is_explicit_request(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.ends_with('?') {
        return true;
    }
    let first_word = trimmed
        .split(|c: char| !c.is_alphanumeric())
        .find(|word| !word.is_empty())
        .unwrap_or_default()
        .to_ascii_lowercase();
    matches!(
        first_word.as_str(),
        "please"
            | "do"
            | "fix"
            | "describe"
            | "explain"
            | "review"
            | "implement"
            | "run"
            | "build"
            | "test"
            | "investigate"
            | "diagnose"
            | "update"
            | "create"
            | "decide"
            | "tell"
            | "recommend"
            | "analyze"
            | "assess"
    )
}

pub fn render(entries: &[QueueEntry]) -> String {
    let mut out = String::new();
    // `#straytextqueueitem`: stray close-marker text is emitted after every
    // other entry and without a newline, wherever a mutation moved it, so it
    // stays glued to the closer and stays lint-only content.
    let mut stray_close_text = String::new();
    for entry in entries {
        match entry {
            QueueEntry::StrayCloseText(text) => {
                stray_close_text.push_str(text);
            }
            QueueEntry::Prompt(p) => {
                if !p.multiline && p.text.trim().is_empty() {
                    // `#blanksubitem`: an empty prompt renders as `{indent}- `.
                    // That is an editor placeholder, not a queue row.
                    continue;
                }
                if p.multiline {
                    out.push_str("---\n");
                    out.push_str(&p.text);
                    if !p.text.ends_with('\n') {
                        out.push('\n');
                    }
                    out.push_str("---\n");
                } else {
                    // `#qbulletlesshead`: slash-command heads used to render BARE
                    // (no `- ` bullet). `parse_spans` still saw them, but the
                    // bullet-only `markdown_ast` `item_nodes` enumerator did not —
                    // the exact "second enumerator disagrees" divergence this
                    // module warns about. The consequences were both real: the
                    // free-text-residue guard found the head by text scan and
                    // INTERRUPTed every closeout, while `queue consume` could not
                    // address it and struck the NEXT list item instead, silently
                    // marking unrun work complete. Rendering the bullet keeps one
                    // segmentation truth. `parse_spans` still accepts the legacy
                    // bare form, so existing documents round-trip and self-heal.
                    // `#queuenest` / `#f1s3`: replay the captured indentation and
                    // exact list marker so nested list syntax round-trips
                    // byte-identically (#queueatcreate).
                    for _ in 0..p.indent {
                        out.push(' ');
                    }
                    out.push_str(p.ordered_marker.as_deref().unwrap_or("-"));
                    out.push(' ');
                    if p.indent == 0 {
                        out.push_str("### ");
                    }
                    out.push_str(&p.text);
                    out.push('\n');
                }
            }
            QueueEntry::Completed(p) => {
                if p.multiline {
                    out.push_str("~~~done\n");
                    out.push_str(&p.text);
                    if !p.text.ends_with('\n') {
                        out.push('\n');
                    }
                    out.push_str("~~~\n");
                } else {
                    // Double-tilde markdown strikethrough so a completed queue
                    // item renders struck-through in the editor (#queue-strike-on-complete).
                    // The parser (`parse_completed_inline`) reads back both `~x~`
                    // and `~~x~~`, so legacy single-tilde residue still resolves.
                    for _ in 0..p.indent {
                        out.push(' ');
                    }
                    out.push_str(p.ordered_marker.as_deref().unwrap_or("-"));
                    if p.indent == 0 {
                        out.push_str(" ###");
                    }
                    out.push(' ');
                    // Compatibility for a legacy folded prompt: strike its
                    // parent and retain the nested block. Canonical nested
                    // rows are separate entries and reach this branch one at
                    // a time.
                    let (head, block) =
                        agent_doc_element_queue::subprompts::split_subprompt_block(&p.text);
                    out.push_str("~~");
                    out.push_str(agent_doc_element_queue::subprompts::unwrap_struck_parent(
                        head,
                    ));
                    out.push_str("~~");
                    // `#strucknotekeep`: write the outside-the-wrapper note
                    // back, so a full queue-body re-render keeps it.
                    if let Some(note) = p.note.as_deref().filter(|note| !note.trim().is_empty()) {
                        out.push_str(agent_doc_markdown_ast::overlay::STRUCK_ANNOTATION_SEPARATOR);
                        out.push_str(note);
                    }
                    out.push('\n');
                    if let Some(block) = block {
                        let struck =
                            agent_doc_element_queue::subprompts::strike_subprompt_block(block);
                        out.push_str(struck.trim_end_matches('\n'));
                        out.push('\n');
                    }
                }
            }
            QueueEntry::Preset(preset) => {
                out.push_str("preset ");
                out.push_str(preset);
                out.push('\n');
            }
            QueueEntry::Dispatch(preset) => {
                out.push_str("dispatch ");
                out.push_str(preset);
                out.push('\n');
            }
            QueueEntry::StartFence(dt) => {
                if let Some(datetime) = dt {
                    out.push_str(&format!("--- start at {}\n", datetime));
                } else {
                    out.push_str("--- start\n");
                }
            }
            QueueEntry::StopFence => {
                out.push_str("--- stop\n");
            }
            QueueEntry::Freeform(line) => {
                // Defense in depth for callers that construct entries without
                // going through `parse`: an empty list marker is never a queue
                // node and must never be projected into the document.
                if line_is_empty_list_placeholder(line) {
                    continue;
                }
                if !line.contains('\n')
                    && let Some(normalized) = normalize_top_level_navigation_headings(line)
                {
                    out.push_str(&normalized);
                } else {
                    out.push_str(line);
                }
                out.push('\n');
            }
        }
    }
    out.push_str(&stray_close_text);
    out
}

/// Backlog→queue sync mode parsed from the `queue` attribute on
/// `agent:backlog` / `agent:icebox` (`#backlog-queue-sync-attr`).
///
/// - `Sync` — the queue body is fully regenerated as the active-backlog
///   `do [#id]` list, in backlog order, while preserving no-id manual queue
///   entries (free-text prompts, fences, prose). Stale id-backed mirror entries
///   are dropped. Use this when the id-backed queue should mirror the backlog
///   each cycle without deleting realtime operator-authored queue text.
/// - `Append` — add `do [#id]` for active backlog ids not already referenced in
///   the queue; existing entries and order are preserved. **Default** for a
///   bare `queue` attribute.
/// - `Prepend` — like `Append`, but the new prompts are inserted at the front
///   (in backlog order) instead of appended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BacklogQueueSyncMode {
    Sync,
    Append,
    Prepend,
}

impl BacklogQueueSyncMode {
    /// Parse the `queue` attribute value. An empty value (the bare `queue`
    /// token, e.g. `<!-- agent:backlog queue -->`) defaults to `Append`.
    /// Returns `None` for an unrecognized value.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "" | "append" => Some(Self::Append),
            "sync" => Some(Self::Sync),
            "prepend" => Some(Self::Prepend),
            _ => None,
        }
    }
}

/// Optional-`do` grammar (Stage 1): true when a queue line is a `re [#id]` /
/// `re #id` *reference* — it names a tracked id without executing it. Requires
/// the literal leading verb `re ` (so prose like `rebuild`, `re-run`, or
/// `reference …` is unaffected) immediately followed by a `#`/`[#` id token.
fn is_reference_directive(text: &str) -> bool {
    let lower = text.trim().to_ascii_lowercase();
    let Some(rest) = lower.strip_prefix("re ") else {
        return false;
    };
    let rest = rest.trim_start();
    rest.starts_with("[#") || rest.starts_with('#')
}

/// True when a `Freeform` queue entry is pasted **noise** that `queue prune-noise`
/// should excise (#qnoise-multiline-strike). The parser routes every unrecognized
/// line to `Freeform` so a polluted queue cannot break parsing of the real items
/// below it — but that same bucket also accumulates operator-pasted console/agent
/// evidence (a ``` code fence and the prose around it) that never drains and can
/// never be struck. Everything reaching `Freeform` is pasted noise EXCEPT two
/// legitimate shapes that must be preserved: a structural separator / control fence
/// (blank, `---`, `~~~…` — an unpaired bare `---`/`~~~` the parser keeps verbatim),
/// or an optional-`do` `re [#id]` / `re #id` reference (possibly bulleted). A ```
/// code-fence line, a `:pushpin:`/prose head, or a raw console line is noise.
pub fn is_noise_freeform_line(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed == "---" || trimmed.starts_with("~~~") {
        return false;
    }
    // A `--- start`/`--- stop`/`--- start at …` control line is recognized as a
    // fence entry, never `Freeform`, but guard the prefix anyway for resilience.
    if trimmed.starts_with("--- ") {
        return false;
    }
    let de_bulleted = trimmed.strip_prefix("- ").unwrap_or(trimmed);
    !is_reference_directive(de_bulleted)
}

/// Extract the `#id` from `do [#id]` (or `do #id`) prompt text, normalized to
/// lowercase. Returns `None` for prompts that do not reference an id.
fn do_prompt_id(text: &str) -> Option<String> {
    // `#nestedsubprompts`: a head's tracked id comes from its parent part; a
    // sub-prompt row never lends the parent an id.
    let text = agent_doc_document::queue_projection::strip_priority_markers(
        agent_doc_element_queue::subprompts::head_without_subprompts(text),
    );
    let marker = text.find('#')?;
    let id: String = text[marker + 1..]
        .chars()
        .take_while(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
        .collect();
    if id.is_empty() {
        None
    } else {
        Some(id.to_ascii_lowercase())
    }
}

/// The backlog `#id` referenced by a queue entry's `do [#id]` text. Matches both
/// active (`Prompt`) and struck (`Completed`) entries so a synced item is not
/// re-added by `Append`/`Prepend` after it has been consumed.
fn entry_do_id(entry: &QueueEntry) -> Option<String> {
    match entry {
        QueueEntry::Prompt(p) | QueueEntry::Completed(p) => do_prompt_id(&p.text),
        _ => None,
    }
}

/// All tracked-work `#id`s referenced on a single queue prompt's text. A
/// manually authored multi-id line (`[#a] [#b] [#c]`) references several ids;
/// backlog→queue sync and sync reporting must treat every one of them as
/// already-present so trailing ids are not duplicated (#provauth2).
pub fn queue_prompt_reference_ids(text: &str) -> Vec<String> {
    let mut ids = Vec::new();
    let mut rest = text;
    while let Some(marker) = rest.find('#') {
        let after = &rest[marker + 1..];
        let id: String = after
            .chars()
            .take_while(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
            .collect();
        // `#followupshorttitle`: a follow-up row's `[#origin] follow-up:`
        // names the row it follows up. It is not tracked work this row
        // references (the origin's root is `#followuprootprovenance`'s
        // ledger), so it never stands in for the origin's own head.
        let followup_origin = rest[..marker].ends_with('[')
            && after[id.len()..]
                .strip_prefix(']')
                .is_some_and(agent_doc_element_queue::is_followup_reference_tail);
        if !id.is_empty() && !followup_origin && !is_url_fragment(&rest[..marker]) {
            ids.push(id.to_ascii_lowercase());
        }
        rest = after;
    }
    ids
}

/// Whether a `#` whose preceding text is `before` sits inside a URL
/// (`#waitingurlfragmentid`): the run of non-whitespace right before it
/// carries a `scheme://`, so `…/issues/457#issuecomment-1` names a fragment,
/// never a tracked id.
fn is_url_fragment(before: &str) -> bool {
    let token = before
        .rsplit(char::is_whitespace)
        .next()
        .unwrap_or_default();
    token.contains("://")
}

/// Every tracked-work `#id` referenced on a queue entry (multi-id aware). See
/// [`queue_prompt_reference_ids`] (#provauth2).
pub fn queue_entry_reference_ids(entry: &QueueEntry) -> Vec<String> {
    match entry {
        QueueEntry::Prompt(p) | QueueEntry::Completed(p) => queue_prompt_reference_ids(&p.text),
        _ => Vec::new(),
    }
}

/// True when `line` is a bullet-less, indented continuation line that is really
/// its own id-bearing queue directive (`#qfoldedhead`).
///
/// An operator paste of one `do [#id]` per line can arrive from the editor with
/// the bullet of every line but the first replaced by continuation indent:
///
/// ```text
/// - do [#a]
///   do [#b]
///   do [#c]
/// ```
///
/// `parse` keeps the first line as a `Prompt` and demotes the rest to
/// [`QueueEntry::Freeform`] residue. They still render back verbatim, so
/// nothing is lost on disk — but a `Freeform` line is not an addressable queue
/// head: it can never drain, `queue consume` / strike cannot reach it, and
/// because [`queue_entry_reference_ids`] is multi-id aware (`#provauth2`) the
/// backlog→queue mirror ALSO never re-emits those ids as their own prompts. The
/// fold is therefore self-perpetuating and silent.
fn is_folded_continuation_directive(line: &str) -> bool {
    // Must be indented; a flush-left line was never a continuation.
    if !line.starts_with([' ', '\t']) {
        return false;
    }
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return false;
    }
    // A line that already carries a list marker parses as its own entry.
    if trimmed.starts_with(['-', '*', '+']) {
        return false;
    }
    // Only heal id-bearing directives. Indented prose under a prompt is a
    // genuine continuation and must be left exactly as the operator wrote it.
    !queue_prompt_reference_ids(trimmed).is_empty()
}

/// Restore one addressable head per operator-authored id after an editor paste
/// folded them into bullet-less continuation residue (`#qfoldedhead`).
///
/// Only `Freeform` residue that directly follows an id-bearing `Prompt` (or
/// another line already healed in the same run) is promoted, so unrelated
/// free-text and prose continuations are untouched. See
/// [`is_folded_continuation_directive`] for the per-line predicate.
///
/// Returns `Some(new_entries)` when at least one folded line was promoted and
/// `None` when the queue is already well-segmented, so callers can run it on
/// every cycle without churning the document.
pub fn heal_folded_id_per_line_prompts(entries: &[QueueEntry]) -> Option<Vec<QueueEntry>> {
    let mut healed: Vec<QueueEntry> = Vec::with_capacity(entries.len());
    let mut changed = false;
    // Only the run of residue directly beneath an id-bearing prompt is a fold.
    let mut in_id_prompt_run = false;
    for entry in entries {
        match entry {
            QueueEntry::Prompt(prompt) if !prompt.multiline => {
                in_id_prompt_run = !queue_prompt_reference_ids(&prompt.text).is_empty();
                healed.push(entry.clone());
            }
            QueueEntry::Freeform(line)
                if in_id_prompt_run && is_folded_continuation_directive(line) =>
            {
                changed = true;
                healed.push(QueueEntry::Prompt(QueuePrompt {
                    note: None,
                    // Verbatim text: healing re-segments lines, it never
                    // rewrites them, so an operator `do ` prefix survives.
                    text: line.trim().to_string(),
                    multiline: false,
                    indent: 0,
                    ordered_marker: None,
                }));
            }
            _ => {
                in_id_prompt_run = false;
                healed.push(entry.clone());
            }
        }
    }
    changed.then_some(healed)
}

/// Build a single-line `do [#id]` queue prompt entry.
fn do_prompt_entry(id: &str) -> QueueEntry {
    QueueEntry::Prompt(QueuePrompt {
        note: None,
        text: format!("do [#{id}]"),
        multiline: false,
        indent: 0,
        ordered_marker: None,
    })
}

/// Regenerate queue entries from active backlog ids per `mode`.
///
/// Returns `Some(new_entries)` when the queue changes and `None` when it already
/// matches (idempotent — safe to run on every preflight cycle). `backlog_ids`
/// are taken in backlog document order; duplicates and empties are dropped.
pub fn sync_backlog_into_queue(
    entries: &[QueueEntry],
    backlog_ids: &[String],
    mode: BacklogQueueSyncMode,
) -> Option<Vec<QueueEntry>> {
    sync_backlog_into_queue_with_external_ids(
        entries,
        backlog_ids,
        mode,
        &std::collections::HashSet::new(),
    )
}

/// [`sync_backlog_into_queue`] while treating tracked ids already represented in
/// sibling `agent:run` blocks as present.
///
/// A tracked nested leaf owns its queue ancestry. Backlog mirroring into another
/// run block must not manufacture a second top-level `do [#id]` row merely
/// because the target block cannot see the sibling's entries (`#crossrunmirror`).
pub fn sync_backlog_into_queue_with_external_ids(
    entries: &[QueueEntry],
    backlog_ids: &[String],
    mode: BacklogQueueSyncMode,
    external_ids: &std::collections::HashSet<String>,
) -> Option<Vec<QueueEntry>> {
    // Normalize backlog ids: lowercase, drop empties, dedupe (first-seen order).
    let mut seen = std::collections::HashSet::new();
    let ordered_ids: Vec<String> = backlog_ids
        .iter()
        .map(|id| id.trim().to_ascii_lowercase())
        .filter(|id| !id.is_empty() && seen.insert(id.clone()))
        .collect();

    // Multi-id aware (#provauth2): a manually-authored `[#a] [#b] [#c]` line
    // marks a, b AND c as present so the mirror never re-adds the trailing ids
    // as duplicate `do [#id]` lines.
    let normalized_external_ids: std::collections::HashSet<String> = external_ids
        .iter()
        .map(|id| id.trim().trim_start_matches('#').to_ascii_lowercase())
        .filter(|id| !id.is_empty())
        .collect();
    let mut existing_ids: std::collections::HashSet<String> =
        entries.iter().flat_map(queue_entry_reference_ids).collect();
    existing_ids.extend(normalized_external_ids.iter().cloned());

    let new_entries: Vec<QueueEntry> = match mode {
        BacklogQueueSyncMode::Sync => {
            // Mirror only the canonical top-level directives this projection
            // owns. A prompt merely *mentioning* an id is operator-authored
            // queue content, not a backlog mirror row. In particular, nested
            // preset leaves such as `  - #review` belong to their parent task;
            // treating every `#word` as mirror-owned deleted that leaf on the
            // first preflight sync (#review-first-sync-preserve).
            //
            // Generated mirror rows are always top-level `do [#id]` entries.
            // Once an operator nests or annotates one, it is no longer safe for
            // sync to replace it. Preserve those rows and count their referenced
            // ids as already represented so the mirror does not add a duplicate.
            //
            // `#mirrorrequeuepublished`: a struck mirror row whose item is
            // still open is that item's queue presence (`#ackkeepsopen`), and
            // a struck leaf is terminal (`#terminalitemstability`). Keep it in
            // place and never replace it with a fresh live row; only a struck
            // row whose item left the backlog is reaped with the mirror.
            let open_ids: std::collections::HashSet<&str> =
                ordered_ids.iter().map(String::as_str).collect();
            let keeps = |entry: &QueueEntry| {
                !is_canonical_top_level_backlog_mirror(entry)
                    || (matches!(entry, QueueEntry::Completed(_))
                        && queue_entry_reference_ids(entry)
                            .iter()
                            .any(|id| open_ids.contains(id.as_str())))
            };
            let mut preserved_reference_ids: std::collections::HashSet<String> = entries
                .iter()
                .filter(|entry| keeps(entry))
                .flat_map(queue_entry_reference_ids)
                .collect();
            preserved_reference_ids.extend(normalized_external_ids.iter().cloned());
            let mirror = ordered_ids
                .iter()
                .filter(|id| !preserved_reference_ids.contains(*id))
                .map(|id| do_prompt_entry(id))
                .collect::<Vec<_>>();
            let mut rebuilt = Vec::with_capacity(entries.len().max(mirror.len()));
            let mut inserted_mirror = false;
            for entry in entries {
                if keeps(entry) {
                    rebuilt.push(entry.clone());
                } else if !inserted_mirror {
                    rebuilt.extend(mirror.iter().cloned());
                    inserted_mirror = true;
                }
            }
            if !inserted_mirror {
                rebuilt.extend(mirror);
            }
            rebuilt
        }
        BacklogQueueSyncMode::Append => {
            let mut rebuilt = entries.to_vec();
            for id in &ordered_ids {
                if !existing_ids.contains(id) {
                    rebuilt.push(do_prompt_entry(id));
                }
            }
            rebuilt
        }
        BacklogQueueSyncMode::Prepend => {
            let missing: Vec<QueueEntry> = ordered_ids
                .iter()
                .filter(|id| !existing_ids.contains(*id))
                .map(|id| do_prompt_entry(id))
                .collect();
            if missing.is_empty() {
                entries.to_vec()
            } else {
                let mut rebuilt = missing;
                rebuilt.extend(entries.iter().cloned());
                rebuilt
            }
        }
    };

    if new_entries == entries {
        None
    } else {
        Some(new_entries)
    }
}

/// Whether `entry` is a queue row generated and therefore owned by backlog
/// `queue=sync`.
///
/// The mirror emits only top-level, unannotated `do [#id]` rows. Bare `#id`
/// lines may invoke prompt presets, multi-id lines may be operator-authored
/// grouping, and nested rows belong to an operator-authored queue tree. Those
/// surfaces must survive a sync byte-for-byte.
fn is_canonical_top_level_backlog_mirror(entry: &QueueEntry) -> bool {
    let prompt = match entry {
        QueueEntry::Prompt(prompt) | QueueEntry::Completed(prompt) => prompt,
        _ => return false,
    };
    if prompt.indent != 0 || prompt.multiline {
        return false;
    }

    let text = strip_priority_markers(&prompt.text);
    let Some(rest) = text.strip_prefix("do [#") else {
        return false;
    };
    let Some(id) = rest.strip_suffix(']') else {
        return false;
    };
    !id.is_empty()
        && id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
}

/// Stable-sort the `Prompt` entries of a queue by the priority `rank` of their
/// `do [#id]` id (`#backlog-priority-attribute`), preserving every non-prompt
/// entry (completed, preset, dispatch, fence, freeform) at its original
/// position. Ids absent from `rank` sort last (rank `u8::MAX`). Returns
/// `Some(new_entries)` when the order changes, `None` otherwise.
/// Two-tier manual-priority pin markers (`#queue-manual-priority-override`).
///
/// Releasing a pin is just deleting the marker. There are two tiers with
/// different effects on the per-turn `priority` recompute:
///
/// - **Operator** pin (`#queue-operator-pin-position-lock`) is *position-locked*:
///   the `priority` attribute never moves it. It stays at the exact slot where
///   the operator placed it (the marker lives in the document text, so it is
///   sticky), and the unpinned / agent-pinned prompts reorder *around* it.
/// - **Agent** pin floats above the unpinned `priority`-rank-ordered tail (but
///   never above an operator pin) among the slots not held by an operator pin.
///
/// The marker is a markdown-emphasis wrap of the word `prioritized`, so it
/// renders distinctly in the editor and is released by deleting it:
///
/// - **Operator** pin (top tier) — any of: markdown **strong** emphasis on
///   `pin`/`prioritized` (`**pin**`, `__pin__`, `**prioritized**`,
///   `__prioritized__`); the emoji shortcodes `:pin:` / `:pushpin:`; or the
///   literal 📌 emoji.
/// - **Agent** pin (middle tier, above unpinned, never above operator pins;
///   `#queue-agent-vs-operator-pin-tier`) — any of: markdown *emphasis* (italic)
///   on `pin`/`prioritized` (`*pin*`, `_pin_`, `*prioritized*`, `_prioritized_`);
///   the `:round_pushpin:` shortcode; or the literal 📍 emoji.
///
/// Strong emphasis / pushpin == operator; italic emphasis / round-pushpin ==
/// agent. Both asterisk and underscore spellings are accepted (markdown treats
/// them identically), so toggling spelling never changes the tier.
/// True when `text` carries an **operator** (strong-emphasis) pin marker at its
/// head (after optional leading whitespace), in either spelling.
pub fn is_prioritized(text: &str) -> bool {
    let stripped = strip_in_progress_marker(text);
    let t = stripped.trim_start();
    PRIORITIZED_MARKERS.iter().any(|m| t.starts_with(m))
}

/// True when `text` carries an **agent** (italic-emphasis) pin marker at its
/// head but is not an operator pin. A strong-emphasis wrap (`**x**` / `__x__`)
/// never starts with its italic counterpart (`*x*` / `_x_`) — second char
/// differs — so the tiers are cleanly separable; the operator-pin guard is
/// belt-and-suspenders.
pub fn is_agent_prioritized(text: &str) -> bool {
    let stripped = strip_in_progress_marker(text);
    let t = stripped.trim_start();
    !is_prioritized(text) && AGENT_PRIORITIZED_MARKERS.iter().any(|m| t.starts_with(m))
}

fn normalized_prompt_line_for_match(line: &str) -> String {
    line.trim().trim_start_matches('❯').trim().to_string()
}

fn strip_queue_bullet(line: &str) -> &str {
    line.strip_prefix("- ")
        .or_else(|| line.strip_prefix("* "))
        .or_else(|| line.strip_prefix("+ "))
        .unwrap_or(line)
        .trim()
}

fn strip_strike_markers(line: &str) -> &str {
    line.strip_prefix("~~")
        .and_then(|s| s.strip_suffix("~~"))
        .or_else(|| line.strip_prefix('~').and_then(|s| s.strip_suffix('~')))
        .unwrap_or(line)
}

/// Normalize a queue line for preservation matching.
///
/// Queue maintenance may render user-authored queue prompts with markdown list
/// bullets, strike wrappers after consumption, priority pins, or a leading
/// `❯`. Those annotations are visible document state, not prompt identity.
pub fn normalized_queue_line_for_match(line: &str) -> String {
    let no_bullet = strip_queue_bullet(line.trim());
    let unheaded = strip_top_level_queue_heading(no_bullet);
    let unstruck = strip_strike_markers(unheaded);
    let unheaded = strip_top_level_queue_heading(unstruck);
    let unpinned = strip_priority_markers(unheaded);
    let unheaded = strip_top_level_queue_heading(&unpinned);
    normalized_prompt_line_for_match(unheaded)
}

/// True when `doc`'s `agent:queue` component contains a line matching `prompt`
/// after queue-identity normalization.
pub fn queue_contains_prompt_line(doc: &str, prompt: &str) -> bool {
    let needle = normalized_queue_line_for_match(prompt);
    if needle.is_empty() {
        return true;
    }
    let Ok(components) = agent_doc_element::element::parse(doc) else {
        return false;
    };
    let Some(queue) = components.iter().find(|c| c.name == "queue") else {
        return false;
    };
    queue
        .content(doc)
        .lines()
        .any(|line| normalized_queue_line_for_match(line) == needle)
}

/// Collect `do [#id]` queue ids present in `doc`, including struck/consumed
/// lines (`~~do [#id]~~`) that no longer count as live heads.
pub fn queue_ids_including_struck(doc: &str) -> std::collections::HashSet<String> {
    let mut ids = std::collections::HashSet::new();
    let Ok(components) = agent_doc_element::element::parse(doc) else {
        return ids;
    };
    let Some(queue) = components.iter().find(|c| c.name == "queue") else {
        return ids;
    };
    for line in queue.content(doc).lines() {
        let no_bullet = strip_queue_bullet(line.trim());
        let unheaded = strip_top_level_queue_heading(no_bullet);
        let unstruck = strip_strike_markers(unheaded);
        let unheaded = strip_top_level_queue_heading(unstruck);
        // The in-progress marker is presentation state, not part of queue identity.
        let unmarked = strip_in_progress_marker(unheaded);
        let unmarked = strip_top_level_queue_heading(&unmarked);
        for id in crate::queue_directive::do_directive_target_ids_in_line(unmarked) {
            ids.insert(id);
        }
    }
    ids
}

pub type QueueDeleteCounts = std::collections::HashMap<String, usize>;

fn queue_entry_delete_key(entry: &QueueEntry) -> Option<String> {
    match entry {
        QueueEntry::Prompt(prompt) | QueueEntry::Completed(prompt) => {
            let key = strip_priority_markers(&prompt.text);
            (!key.is_empty()).then_some(key)
        }
        _ => None,
    }
}

/// Count live or completed queue rows by deletion identity.
///
/// Live-buffer delete adoption compares these counts to prove the editor buffer
/// only removed existing prompt rows, ignoring cosmetic priority markers.
pub fn queue_delete_counts(body: &str) -> Option<QueueDeleteCounts> {
    let entries = parse(body).ok()?;
    let mut counts = std::collections::HashMap::new();
    for entry in &entries {
        if let Some(key) = queue_entry_delete_key(entry) {
            *counts.entry(key).or_insert(0) += 1;
        }
    }
    Some(counts)
}

pub fn queue_counts_are_subset(live: &QueueDeleteCounts, disk: &QueueDeleteCounts) -> bool {
    live.iter()
        .all(|(key, live_count)| *live_count <= disk.get(key).copied().unwrap_or(0))
}

pub fn queue_counts_have_deletion(disk: &QueueDeleteCounts, live: &QueueDeleteCounts) -> bool {
    disk.iter()
        .any(|(key, disk_count)| live.get(key).copied().unwrap_or(0) < *disk_count)
}

/// Clear all queue in-progress markers, then mark the first live prompt when
/// requested. Returns `None` when the rendered queue would be unchanged.
pub fn set_first_prompt_in_progress(
    entries: &[QueueEntry],
    mark_first_prompt: bool,
) -> Option<Vec<QueueEntry>> {
    let target_texts = if mark_first_prompt {
        prompts(entries)
            .first()
            .map(|prompt| vec![strip_in_progress_marker(&prompt.text)])
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    set_prompts_in_progress(entries, &target_texts)
}

/// Clear all queue in-progress markers, then mark the requested live prompt(s).
///
/// The visible `🚧` marker is a realtime projection of the active head set, not
/// prompt identity. The target list is a multiset: duplicate target texts mark
/// the same number of matching prompts, which leaves room for concurrent active
/// heads while avoiding accidental duplicate marking from repeated queue rows.
pub fn set_prompts_in_progress(
    entries: &[QueueEntry],
    target_texts: &[String],
) -> Option<Vec<QueueEntry>> {
    let targets = target_texts
        .iter()
        .cloned()
        .map(|text| {
            (
                text,
                agent_doc_document::queue_projection::QueueLifecycleMarker::Running,
            )
        })
        .collect::<Vec<_>>();
    set_prompt_lifecycle_markers_with(entries, &targets, RuntimeProjectionPolicy::default())
}

pub(crate) fn set_prompts_in_progress_with(
    entries: &[QueueEntry],
    target_texts: &[String],
    policy: RuntimeProjectionPolicy,
) -> Option<Vec<QueueEntry>> {
    let targets = target_texts
        .iter()
        .cloned()
        .map(|text| {
            (
                text,
                agent_doc_document::queue_projection::QueueLifecycleMarker::Running,
            )
        })
        .collect::<Vec<_>>();
    set_prompt_lifecycle_markers_with(entries, &targets, policy)
}

/// Project one binary-owned lifecycle marker per selected queue occurrence.
/// Marker changes never alter queue identity or row structure.
pub fn set_prompt_lifecycle_markers(
    entries: &[QueueEntry],
    targets: &[(
        String,
        agent_doc_document::queue_projection::QueueLifecycleMarker,
    )],
) -> Option<Vec<QueueEntry>> {
    set_prompt_lifecycle_markers_with(entries, targets, RuntimeProjectionPolicy::default())
}

fn set_prompt_lifecycle_markers_with(
    entries: &[QueueEntry],
    targets: &[(
        String,
        agent_doc_document::queue_projection::QueueLifecycleMarker,
    )],
    policy: RuntimeProjectionPolicy,
) -> Option<Vec<QueueEntry>> {
    let targets = targets
        .iter()
        .map(|(text, marker)| QueueRowProjection {
            identity: None,
            text: text.clone(),
            marker: *marker,
            owner: None,
            blockers: Vec::new(),
        })
        .collect::<Vec<_>>();
    set_prompt_runtime_projections_with(entries, &targets, policy)
}

/// Complete visible projection for one queue occurrence. `owner` names only a
/// generation-fenced worker attempt; pending/coordinator/unknown rows omit it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueRowProjection {
    pub text: String,
    pub marker: agent_doc_document::queue_projection::QueueLifecycleMarker,
    pub owner: Option<agent_doc_document::queue_projection::QueueOwnerProjection>,
    /// `#queueblocked`: the open ids a [`QueueLifecycleMarker::Blocked`] row
    /// waits on, rendered as `⛔ ⟦blocked by a, b⟧`. Empty for every other
    /// marker.
    ///
    /// [`QueueLifecycleMarker::Blocked`]: agent_doc_document::queue_projection::QueueLifecycleMarker::Blocked
    pub blockers: Vec<String>,
    /// Parent-qualified ledger identity (`url: #adversarial-pr`). When set,
    /// paint matches this instead of the stripped leaf, so a bare earlier
    /// copy cannot consume the next equal leaf's worker. `None` keeps
    /// occurrence matching on [`Self::text`].
    pub identity: Option<String>,
}

/// How runtime projection closes structural parents (`#keepunstrike`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RuntimeProjectionPolicy {
    /// A `keep` queue that is not a `loop` leaves its top-level group parent
    /// unstruck when every nested child is complete. Nested parents still close.
    pub keep_top_level_unstruck: bool,
}

/// Derive every projected prefix from an exact live occurrence target.
///
/// Executable leaves own durable lifecycle state. A strike is terminal
/// document authority that only an operator edit reopens. A reported (`☑️`)
/// marker is binary-owned output (`#managedlistnodrift`): a target a durable
/// record backs repaints it, and it is kept only while no record says
/// otherwise. Context parents own no attempt state. Their presentation is derived
/// lazily from their leaves: all leaves struck closes the parent; any live or
/// reported leaf keeps/reopens the parent as plain context. A `keep` queue
/// ([`RuntimeProjectionPolicy::keep_top_level_unstruck`]) does not close the
/// top-level parent (`#keepunstrike`). A parent whose only finished children are
/// answered questions keeps its own work open (`#answeredquestionparent`).
pub fn set_prompt_runtime_projections(
    entries: &[QueueEntry],
    targets: &[QueueRowProjection],
) -> Option<Vec<QueueEntry>> {
    set_prompt_runtime_projections_with(entries, targets, RuntimeProjectionPolicy::default())
}

/// Child lifecycle glyphs live on folded sub-prompts (`multiline: false`).
/// A multiline fence is one span; stripping inside it changes the tail while
/// render preserves that tail, and the reparse gate rejects the queue
/// (`#multilinefenceprojection`).
fn strip_folded_child_projections(prompt: &QueuePrompt) -> Option<String> {
    if prompt.multiline {
        return None;
    }
    agent_doc_element_queue::subprompts::strip_subprompt_projections(&prompt.text)
}

pub fn set_prompt_runtime_projections_with(
    entries: &[QueueEntry],
    targets: &[QueueRowProjection],
    policy: RuntimeProjectionPolicy,
) -> Option<Vec<QueueEntry>> {
    // `#nestedsubprompts`: children never carry their own projection, so a
    // legacy child marker is neither part of the match key nor kept.
    // `#queuenest`: a group label is not a head and never owns a runtime
    // target. Its state is derived below from its executable leaves.
    let projection_key = |text: &str| {
        let cleaned = agent_doc_element_queue::subprompts::strip_subprompt_projections(text);
        let without_prefix = strip_priority_markers(cleaned.as_deref().unwrap_or(text));
        render_queue_effect_report_state_annotation(&without_prefix, None)
    };
    // Identical leaves share stripped text. Ledger identity includes the
    // parent pull, and a bare earlier leaf has no target: matching the next
    // equal leaf draws that later worker onto the earlier pull.
    let targets_carry_lineage = targets.iter().any(|target| target.identity.is_some());
    let row_key = |index: usize, leaf: &str| -> String {
        if targets_carry_lineage {
            lineage_claim_text(entries, index)
                .map(|lineage| projection_key(&lineage))
                .filter(|key| !key.is_empty())
                .unwrap_or_else(|| projection_key(leaf))
        } else {
            projection_key(leaf)
        }
    };
    let mut targets = targets
        .iter()
        .filter_map(|target| {
            let key = target
                .identity
                .as_deref()
                .map(projection_key)
                .filter(|key| !key.is_empty())
                .unwrap_or_else(|| projection_key(&target.text));
            (!key.is_empty()).then_some((key, target.clone(), false))
        })
        .collect::<Vec<_>>();
    let mut changed = false;
    let out = entries
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            // `#waitingpacketowner`: a waiting item and its packet are never
            // derived as group context and never painted `📥`. Only a real
            // attempt (claim, receipt, completion evidence) is projected onto
            // a row there, so a claimed waiting item stays visible while a
            // packet row never becomes a pending queue row.
            if crate::waiting_packet::waiting_owner(entries, index).is_some() {
                let QueueEntry::Prompt(prompt) = entry else {
                    return entry.clone();
                };
                // A `☑️` inside a waiting item is reconciliation evidence the
                // item's dispatch gate reads (`#waitingpacketowner`): retiring
                // it would make the item dispatchable again, so it stays until
                // the item is reconciled. The audit reports one no durable
                // record backs (`#managedlistnodrift`).
                if agent_doc_document::queue_projection::lifecycle_marker(&prompt.text)
                    == Some(agent_doc_document::queue_projection::QueueLifecycleMarker::Reported)
                {
                    return entry.clone();
                }
                let mut next = prompt.clone();
                if let Some(stripped) = strip_in_progress_marker_for_display(&next.text) {
                    next.text = stripped;
                }
                if let Some(cleaned) = strip_folded_child_projections(&next) {
                    next.text = cleaned;
                }
                let key = row_key(index, &next.text);
                let target = targets
                    .iter_mut()
                    .find(|(target_key, _, consumed)| target_key == &key && !*consumed)
                    .map(|(_, target, consumed)| {
                        *consumed = true;
                        target.clone()
                    })
                    .filter(|target| {
                        !matches!(
                            target.marker,
                            agent_doc_document::queue_projection::QueueLifecycleMarker::Pending
                                | agent_doc_document::queue_projection::QueueLifecycleMarker::Seen
                        )
                    });
                next.text = match target {
                    Some(target) if !crate::queue_command::is_slash_command(&next.text) => {
                        let publication_state = target
                            .text
                            .lines()
                            .next()
                            .and_then(agent_doc_element_queue::queue_report_state_annotation)
                            .map(|(_, state)| state);
                        let marked =
                            agent_doc_document::queue_projection::apply_lifecycle_marker_with_blockers(
                                &next.text,
                                target.marker,
                                &target.blockers,
                            );
                        let marked_with_owner =
                            agent_doc_document::queue_projection::apply_owner_projection(
                                &marked,
                                target.owner.as_ref(),
                            );
                        render_queue_effect_report_state_annotation(
                            &marked_with_owner,
                            publication_state,
                        )
                    }
                    // Without an attempt, only a stale owner annotation is
                    // removed. Re-rendering a bare row would also canonicalize
                    // a waiting head's `🙋 [#todo-id] ...` gate as the legacy
                    // request prefix and move its identity to the tail.
                    _ if agent_doc_document::queue_projection::owner_projection(&next.text)
                        .is_some() =>
                    {
                        agent_doc_document::queue_projection::apply_owner_projection(
                            &next.text, None,
                        )
                    }
                    _ => next.text,
                };
                if next.text != prompt.text {
                    changed = true;
                }
                return QueueEntry::Prompt(next);
            }
            if let Some(all_leaves_struck) = group_parent_all_leaves_struck(entries, index) {
                let source = match entry {
                    QueueEntry::Prompt(prompt) | QueueEntry::Completed(prompt) => prompt,
                    // Reserved response metadata is a structural parent for
                    // bounded operator-choice context, but owns no queue
                    // lifecycle projection of its own.
                    _ => return entry.clone(),
                };
                let parent_key = row_key(index, &source.text);
                let later_live_occurrences = entries[index + 1..]
                    .iter()
                    .enumerate()
                    .filter_map(|(offset, entry)| match entry {
                        QueueEntry::Prompt(prompt) => {
                            Some(row_key(index + 1 + offset, &prompt.text))
                        }
                        _ => None,
                    })
                    .filter(|key| key == &parent_key)
                    .count();
                let remaining_targets = targets
                    .iter()
                    .filter(|(target_key, _, consumed)| target_key == &parent_key && !*consumed)
                    .count();
                if remaining_targets > later_live_occurrences
                    && let Some((_, _, consumed)) = targets
                        .iter_mut()
                        .find(|(target_key, _, consumed)| {
                            target_key == &parent_key && !*consumed
                        })
                {
                    // Runtime target builders still enumerate context parents
                    // for occurrence alignment. Consume that slot without
                    // painting it so an equal-text child receives its own
                    // later target rather than the parent's stale state.
                    *consumed = true;
                }
                let mut parent = source.clone();
                // `#treetopglyph`: the label's tree glyph is re-derived by the
                // response-tree sync, not by this projection; keep it so the
                // two passes never undo each other.
                // `#keepunstrike`: the top-level row is the container the
                // operator marked `keep`. Completing its children does not
                // strike it. A nested group still closes.
                // `#opdonereply`: a nested `~~done~~` is the operator closing
                // this row. Keep must not reopen that strike.
                let operator_done = prompt_carries_operator_done(source);
                // `#answeredquestionparent`: an answered question under a row
                // that is work of its own does not finish that row.
                let close_parent = all_leaves_struck
                    && !crate::answered_question::parent_work_open(entries, index)
                    && !(policy.keep_top_level_unstruck
                        && entry_indent(entry).unwrap_or(0) == 0
                        && !operator_done);
                let work = struck_work_text(&parent.text);
                // `#pipeprompt` ` |>`: a hand-off row that is a container has
                // finished its own stage 1; while a stage under it is open it
                // shows `✅`, never the open (runnable) form.
                let done;
                let work = if !close_parent && agent_doc_element_queue::pipe::ends_with_hand_off(work)
                {
                    done = format!("{} {work}", agent_doc_element_queue::pipe::STAGE_DONE_GLYPH);
                    done.as_str()
                } else {
                    work
                };
                let carried = agent_doc_element_queue::tree_indicator_in_prefix(&parent.text)
                    .map(|indicator| format!("{} {work}", indicator.glyph()));
                parent.text = render_queue_effect_report_state_annotation(
                    carried.as_deref().unwrap_or(work),
                    None,
                );
                let derived = if close_parent {
                    QueueEntry::Completed(parent)
                } else {
                    parent.note = None;
                    QueueEntry::Prompt(parent)
                };
                if &derived != entry {
                    changed = true;
                }
                return derived;
            }

            match entry {
                QueueEntry::Completed(prompt) => {
                    let mut next = prompt.clone();
                    if let Some(stripped) = strip_in_progress_marker_for_display(&next.text) {
                        next.text = stripped;
                        changed = true;
                    }
                    if let Some(cleaned) = strip_folded_child_projections(&next) {
                        next.text = cleaned;
                        changed = true;
                    }
                    QueueEntry::Completed(next)
                }
                // `#waitingheadingpending`: the Waiting-on-you heading is a
                // container, never an executable row. When every row under it
                // is itself a container or packet metadata, the group-parent
                // derivation above finds no leaf and the heading reaches this
                // arm. Runtime target builders still enumerate it for
                // occurrence alignment, so its slot is consumed unpainted and
                // any marker or owner annotation a stale pass left on it is
                // cleared.
                QueueEntry::Prompt(prompt)
                    if crate::waiting_packet::is_waiting_on_you_root_text(&prompt.text) =>
                {
                    let mut next = prompt.clone();
                    if let Some(stripped) = strip_in_progress_marker_for_display(&next.text) {
                        next.text = stripped;
                    }
                    next.text =
                        agent_doc_document::queue_projection::apply_owner_projection(&next.text, None);
                    let key = row_key(index, &next.text);
                    if let Some((_, _, consumed)) = targets
                        .iter_mut()
                        .find(|(target_key, _, consumed)| target_key == &key && !*consumed)
                    {
                        *consumed = true;
                    }
                    if next.text != prompt.text {
                        changed = true;
                    }
                    QueueEntry::Prompt(next)
                }
                QueueEntry::Prompt(prompt) => {
                    let reported = matches!(
                        agent_doc_document::queue_projection::lifecycle_marker(&prompt.text),
                        Some(
                            agent_doc_document::queue_projection::QueueLifecycleMarker::Reported
                        )
                    );
                    // `#managedlistnodrift`: the visible `☑️` is binary-owned
                    // output, never authority over durable state. A target that
                    // a durable record backs (claim, receipt, completion
                    // evidence) repaints the row. With no record behind it the
                    // marker is kept, because retiring it would turn finished
                    // work into a dispatchable `📥` row; the audit reports it
                    // instead (`agent_doc_queue_io::queue_marker_audit`).
                    if reported {
                        let mut probe = prompt.clone();
                        if let Some(stripped) = strip_in_progress_marker_for_display(&probe.text) {
                            probe.text = stripped;
                        }
                        if let Some(cleaned) = strip_folded_child_projections(&probe) {
                            probe.text = cleaned;
                        }
                        let key = row_key(index, &probe.text);
                        // Repaint only when durable state says something the
                        // row does not already show; the same reported attempt
                        // keeps its row byte-for-byte.
                        let observed_owner =
                            agent_doc_document::queue_projection::owner_projection(&prompt.text);
                        let repaint = targets
                            .iter()
                            .find(|(target_key, _, consumed)| target_key == &key && !*consumed)
                            .is_some_and(|(_, target, _)| {
                                durable_backed_marker(target.marker)
                                    && !(target.marker
                                        == agent_doc_document::queue_projection::QueueLifecycleMarker::Reported
                                        && (target.owner.is_none()
                                            || target.owner == observed_owner))
                            });
                        if !repaint {
                            if let Some((_, _, consumed)) = targets.iter_mut().find(
                                |(target_key, _, consumed)| target_key == &key && !*consumed,
                            ) {
                                *consumed = true;
                            }
                            return entry.clone();
                        }
                    }
                    let mut next = prompt.clone();
                    if let Some(stripped) = strip_in_progress_marker_for_display(&next.text) {
                        next.text = stripped;
                        changed = true;
                    }
                    if let Some(cleaned) = strip_folded_child_projections(&next) {
                        next.text = cleaned;
                        changed = true;
                    }
                    let key = row_key(index, &next.text);
                    let target = targets
                        .iter_mut()
                        .find(|(target_key, _, consumed)| target_key == &key && !*consumed)
                        .map(|(_, target, consumed)| {
                            *consumed = true;
                            target
                        });
                    if let Some(target) = target {
                        // `#commentonlyoutbox`: the pending marker is the
                        // claimable outbox. A row whose only children are
                        // ordinary comments is not claimable, so a pending
                        // target must not paint `📥` and an existing one is
                        // left stripped. `%% parked %%` is a hold, not a note:
                        // the row stays unclaimable, and claim projection still
                        // paints `📥` so a stale running glyph clears.
                        let comment_only_pending = matches!(
                            target.marker,
                            agent_doc_document::queue_projection::QueueLifecycleMarker::Pending
                                | agent_doc_document::queue_projection::QueueLifecycleMarker::Seen
                        ) && entry_has_only_comment_children(entries, index)
                            && !entry_has_nested_parked_comment(entries, index);
                        if !comment_only_pending && !crate::queue_command::is_slash_command(&next.text)
                        {
                            let publication_state = target
                                .text
                                .lines()
                                .next()
                                .and_then(agent_doc_element_queue::queue_report_state_annotation)
                                .map(|(_, state)| state);
                            let marked = agent_doc_document::queue_projection::apply_lifecycle_marker_with_blockers(
                                &next.text,
                                target.marker,
                                &target.blockers,
                            );
                            let marked_with_owner =
                                agent_doc_document::queue_projection::apply_owner_projection(
                                    &marked,
                                    target.owner.as_ref(),
                                );
                            let marked_text = render_queue_effect_report_state_annotation(
                                &marked_with_owner,
                                publication_state,
                            );
                            if marked_text != next.text {
                                next.text = marked_text;
                                changed = true;
                            }
                        }
                    } else {
                        let without_owner =
                            agent_doc_document::queue_projection::apply_owner_projection(
                                &next.text, None,
                            );
                        if without_owner != next.text {
                            next.text = without_owner;
                            changed = true;
                        }
                    }
                    QueueEntry::Prompt(next)
                }
                _ => entry.clone(),
            }
        })
        .collect::<Vec<_>>();
    // `#opverifyrest`: a pending target is the agent inbox. An
    // `[operator-verify]` row is the operator's review, so the same pass
    // rests it as `🙋` instead of leaving `📥`. Doing it here covers the
    // selected queue and every sibling queue the claim projection repaints.
    let mut out = out;
    for entry in &mut out {
        let QueueEntry::Prompt(prompt) = entry else {
            continue;
        };
        // A `---` fence is one span. An `[operator-verify]` tag on a later
        // line of that span is not this head. Painting `🙋` on line 1 does
        // not survive render's first-line source preserve, so the reparse
        // gate rejects the queue (`#multilinefenceprojection`).
        if prompt.multiline {
            let first = prompt.text.lines().next().unwrap_or(prompt.text.as_str());
            if !crate::queue_continuation::head_awaits_operator_inline(first) {
                continue;
            }
        }
        if let Some(rested) = crate::queue_continuation::rest_operator_verify_text(&prompt.text) {
            prompt.text = rested;
            changed = true;
        }
    }
    (changed && out != entries).then_some(out)
}

/// `#managedlistnodrift`: a lifecycle marker only a durable record (claim,
/// release receipt, or completion evidence) can produce. `Seen`, `Pending`,
/// `Blocked`, `Unknown`, `Skipped`, and `AwaitingOperator` targets carry no
/// such record.
pub fn durable_backed_marker(
    marker: agent_doc_document::queue_projection::QueueLifecycleMarker,
) -> bool {
    use agent_doc_document::queue_projection::QueueLifecycleMarker::*;
    matches!(
        marker,
        Claimed
            | Running
            | Reported
            | Lost
            | LostClaimed
            | LostRunning
            | LostReported
            | Reconciling
    )
}

/// `#e107moved`: where `index`'s own descendants start. A row a torn merge
/// left inside another row's response tree has that response's rows right
/// under it, more than one level deeper and starting with a generated
/// response-structure row (`**State:**`, `**Guidance:**`, …). They are the
/// tree above's rows, not this row's leaves: they never reopen a struck row
/// as a parent with live work, nor close a live one.
fn own_descendants_start(
    entries: &[QueueEntry],
    index: usize,
    own_indent: usize,
    end: usize,
) -> usize {
    let first = index + 1;
    let split_off = entries.get(first).is_some_and(|entry| {
        list_row_indent(entry).is_some_and(|indent| indent > own_indent + 2)
            && entry_is_generated_response_structure(entry)
    });
    if !split_off {
        return first;
    }
    (first..end)
        .find(|at| list_row_indent(&entries[*at]).is_some_and(|indent| indent <= own_indent + 2))
        .unwrap_or(end)
}

/// The rows a torn merge split off the tree of the row at `index` and left
/// under its next sibling ([`own_descendants_start`]): still that tree's rows.
fn split_off_rows_after(
    entries: &[QueueEntry],
    own_indent: usize,
    end: usize,
) -> std::ops::Range<usize> {
    let Some(sibling) = entries.get(end) else {
        return end..end;
    };
    if entry_indent(sibling) != Some(own_indent) {
        return end..end;
    }
    let sibling_end = entries[end + 1..]
        .iter()
        .position(|entry| entry_indent(entry).is_some_and(|indent| indent <= own_indent))
        .map_or(entries.len(), |offset| end + 1 + offset);
    end + 1..own_descendants_start(entries, end, own_indent, sibling_end)
}

fn entry_is_generated_response_structure(entry: &QueueEntry) -> bool {
    let text = match entry {
        QueueEntry::Prompt(prompt) | QueueEntry::Completed(prompt) => prompt.text.as_str(),
        QueueEntry::Freeform(line) => line.trim_start().strip_prefix("- ").unwrap_or(line),
        _ => return false,
    };
    agent_doc_markdown_ast::overlay::is_generated_response_structure_row(text)
}

/// Return whether every executable leaf below `index` is struck when `index`
/// is a structural parent. Parent state is a pure projection of the current
/// tree; it never becomes another durable lifecycle owner.
fn group_parent_all_leaves_struck(entries: &[QueueEntry], index: usize) -> Option<bool> {
    if !entry_is_group_parent(entries, index) {
        return None;
    }
    let own_indent = entry_indent(&entries[index])?;
    let end = entries[index + 1..]
        .iter()
        .position(|entry| entry_indent(entry).is_some_and(|indent| indent <= own_indent))
        .map_or(entries.len(), |offset| index + 1 + offset);
    let mut saw_work = false;
    let mut all_struck = true;
    let own = own_descendants_start(entries, index, own_indent, end)..end;
    for descendant in own.chain(split_off_rows_after(entries, own_indent, end)) {
        match &entries[descendant] {
            QueueEntry::Completed(_)
                if !crate::waiting_packet::is_agent_doc_reply_entry(entries, descendant) =>
            {
                // A struck row still proves completion when its response
                // makes it a context parent. Live leaves farther below it
                // are checked independently.
                saw_work = true;
            }
            QueueEntry::Prompt(_)
                if (!entry_is_group_parent(entries, descendant)
                    && !crate::waiting_packet::is_agent_doc_reply_entry(entries, descendant))
                    // `#answeredquestionparent`: a nested parent with open
                    // work of its own holds its ancestors open too.
                    || crate::answered_question::parent_work_open(entries, descendant) =>
            {
                saw_work = true;
                all_struck = false;
            }
            // Reserved response rows retain list indentation so their choices
            // and actions stay attached to the prompt tree.  They are context,
            // not executable leaves, and therefore cannot reopen a terminal
            // prompt merely because another row triggers lifecycle projection
            // (`#queuesyncterminalresponse`).
            _ => continue,
        }
    }
    saw_work.then_some(all_struck)
}

fn tracked_prompt_ids_by_entry(entries: &[QueueEntry]) -> Vec<Option<String>> {
    entries
        .iter()
        .map(|entry| match entry {
            // Resolve the canonical head identity after stripping binary
            // projections. This preserves a primary `do [#id]` before a
            // trailing operator-request id while keeping free-text transcripts
            // free-text when annotations contain incidental `[#id]` tokens.
            QueueEntry::Prompt(prompt) | QueueEntry::Completed(prompt) => {
                match agent_doc_element_queue::queue_head_identity(&prompt.text) {
                    agent_doc_element_queue::QueueItemIdentity::Id(id) => Some(id),
                    agent_doc_element_queue::QueueItemIdentity::FreeText(_) => None,
                }
            }
            _ => None,
        })
        .collect()
}

fn queue_entry_prompt_text(entry: &QueueEntry) -> Option<&str> {
    match entry {
        QueueEntry::Prompt(prompt) | QueueEntry::Completed(prompt) => Some(&prompt.text),
        _ => None,
    }
}

fn validate_in_progress_marker_projection(
    before: &[QueueEntry],
    after: &[QueueEntry],
) -> Result<()> {
    anyhow::ensure!(
        before.len() == after.len(),
        "queue in-progress marker projection changed item count (before={}, after={})",
        before.len(),
        after.len()
    );
    let before_ids = tracked_prompt_ids_by_entry(before);
    let after_ids = tracked_prompt_ids_by_entry(after);
    let request_identity_bridge =
        |index: usize, before_id: &Option<String>, after_id: &Option<String>| {
            let before_request_ids = before
                .get(index)
                .and_then(queue_entry_prompt_text)
                .map(agent_doc_document::queue_projection::operator_action_ids)
                .unwrap_or_default();
            let after_request_ids = after
                .get(index)
                .and_then(queue_entry_prompt_text)
                .map(agent_doc_document::queue_projection::operator_action_ids)
                .unwrap_or_default();
            let bridged_id = match (before_id, after_id) {
                (Some(id), None) | (None, Some(id)) => id,
                _ => return false,
            };
            // A canonical operator-request projection may move its binary-owned
            // request id from queue-head position to a trailing annotation. Treat
            // that as the same row only when the shared request parser sees the
            // exact id on both sides. A newly appended request id on an otherwise
            // free-text row never becomes its primary queue identity.
            before_request_ids.iter().any(|id| id == bridged_id)
                && after_request_ids.iter().any(|id| id == bridged_id)
        };
    // A row whose work text is byte-identical after the attempt projection
    // prefix was neither moved nor buried: only binary-owned projection
    // (`🙋`, lifecycle markers, owner annotations) changed in front of it
    // (`#queuerowworkidentity`). `queue_head_identity` alone cannot see that:
    // it reads `🙋 [#id] work` as the legacy form whose `[#id]` is an
    // operator-request prefix, so the open-Todo gate projecting `🙋` onto a
    // tracked `[#id] work` waiting item looked like burying `#id`.
    fn work_text(entries: &[QueueEntry], index: usize) -> Option<&str> {
        entries
            .get(index)
            .and_then(queue_entry_prompt_text)
            .map(agent_doc_element_queue::strip_attempt_projection_prefix)
    }
    let same_work_text = |index: usize| {
        matches!(
            (work_text(before, index), work_text(after, index)),
            (Some(before), Some(after)) if before == after
        )
    };
    let mismatch =
        before_ids
            .iter()
            .zip(&after_ids)
            .enumerate()
            .find(|(index, (before_id, after_id))| {
                before_id != after_id
                    && !request_identity_bridge(*index, before_id, after_id)
                    && !same_work_text(*index)
            });
    if let Some((index, (before_id, after_id))) = mismatch {
        anyhow::bail!(
            "queue in-progress marker projection moved or buried a tracked [#id] row: index={index} before_id={before_id:?} after_id={after_id:?} before={:?} after={:?}",
            before.get(index),
            after.get(index),
        );
    }
    anyhow::ensure!(
        queue_tree_shape(before) == queue_tree_shape(after),
        "queue projection changed prompt parent/sibling placement"
    );
    Ok(())
}

/// Project the active-head marker by replacing only rows whose marker changes.
///
/// The source ranges come from the canonical queue parser. Unchanged neighbours
/// are copied byte-for-byte, so a cosmetic marker update cannot re-render or
/// concatenate another item. The post-projection parse is an explicit fail-closed
/// guard for row cardinality and tracked `[#id]` ownership.
pub fn project_prompts_in_progress(
    body: &str,
    target_texts: &[String],
) -> Result<Option<(String, Vec<QueueEntry>)>> {
    project_prompts_in_progress_with(body, target_texts, RuntimeProjectionPolicy::default())
}

pub fn project_prompts_in_progress_with(
    body: &str,
    target_texts: &[String],
    policy: RuntimeProjectionPolicy,
) -> Result<Option<(String, Vec<QueueEntry>)>> {
    let spans = parse_spans(body)?;
    let entries = spans
        .iter()
        .map(|(entry, _)| entry.clone())
        .collect::<Vec<_>>();
    let Some(marked_entries) = set_prompts_in_progress_with(&entries, target_texts, policy) else {
        return Ok(None);
    };
    validate_in_progress_marker_projection(&entries, &marked_entries)?;

    let mut projected = body.to_string();
    for ((before, range), after) in spans.iter().zip(&marked_entries).rev() {
        if before != after {
            projected.replace_range(range.clone(), &render(std::slice::from_ref(after)));
        }
    }

    let reparsed = parse(&projected)?;
    validate_in_progress_marker_projection(&entries, &reparsed)?;
    anyhow::ensure!(
        reparsed == marked_entries,
        "queue in-progress marker projection changed non-marker row structure"
    );
    Ok(Some((projected, reparsed)))
}

/// [`project_prompts_in_progress`] generalized to all claim lifecycle states.
pub fn project_prompt_lifecycle_markers(
    body: &str,
    targets: &[(
        String,
        agent_doc_document::queue_projection::QueueLifecycleMarker,
    )],
) -> Result<Option<(String, Vec<QueueEntry>)>> {
    let spans = parse_spans(body)?;
    let entries = spans
        .iter()
        .map(|(entry, _)| entry.clone())
        .collect::<Vec<_>>();
    let Some(marked_entries) = set_prompt_lifecycle_markers(&entries, targets) else {
        return Ok(None);
    };
    validate_in_progress_marker_projection(&entries, &marked_entries)?;

    let mut projected = body.to_string();
    for ((before, range), after) in spans.iter().zip(&marked_entries).rev() {
        if before != after {
            projected.replace_range(range.clone(), &render(std::slice::from_ref(after)));
        }
    }

    let reparsed = parse(&projected)?;
    validate_in_progress_marker_projection(&entries, &reparsed)?;
    anyhow::ensure!(
        reparsed == marked_entries,
        "queue lifecycle marker projection changed non-marker row structure"
    );
    Ok(Some((projected, reparsed)))
}

/// [`project_prompt_lifecycle_markers`] with exact-attempt owner/generation
/// annotations and struck-with-live-evidence recovery.
pub fn project_prompt_runtime_projections(
    body: &str,
    targets: &[QueueRowProjection],
) -> Result<Option<(String, Vec<QueueEntry>)>> {
    project_prompt_runtime_projections_with(body, targets, RuntimeProjectionPolicy::default())
}

pub fn project_prompt_runtime_projections_with(
    body: &str,
    targets: &[QueueRowProjection],
    policy: RuntimeProjectionPolicy,
) -> Result<Option<(String, Vec<QueueEntry>)>> {
    let spans = parse_spans(body)?;
    let entries = spans
        .iter()
        .map(|(entry, _)| entry.clone())
        .collect::<Vec<_>>();
    let marked_entries = set_prompt_runtime_projections_with(&entries, targets, policy)
        .unwrap_or_else(|| entries.clone());
    let has_group_heading_change =
        spans
            .iter()
            .zip(&marked_entries)
            .enumerate()
            .any(|(index, ((before, range), after))| {
                !(matches!(before, QueueEntry::Completed(_))
                    && matches!(after, QueueEntry::Completed(_)))
                    && rendered_top_level_group_parent(&marked_entries, index)
                        .is_some_and(|rendered| rendered != body[range.clone()])
            });
    let markers_changed = marked_entries != entries || has_group_heading_change;
    let mut projected = body.to_string();
    if markers_changed {
        validate_in_progress_marker_projection(&entries, &marked_entries)?;
    }
    if markers_changed {
        for (index, ((before, range), after)) in spans.iter().zip(&marked_entries).enumerate().rev()
        {
            let source = &body[range.clone()];
            // An unchanged completed parent may own source-only terminal suffix
            // evidence (auto-strike reason, response id, addressed-at receipt).
            // Canonical rendering is safe for live parents and a real reopen, but
            // must not erase that proof merely to add a presentation heading.
            let canonical_group_parent = (!(matches!(before, QueueEntry::Completed(_))
                && matches!(after, QueueEntry::Completed(_))))
            .then(|| rendered_top_level_group_parent(&marked_entries, index))
            .flatten()
            .filter(|rendered| rendered != source);
            if before != after || canonical_group_parent.is_some() {
                let replacement = canonical_group_parent.unwrap_or_else(|| match (before, after) {
                    // `#nestedsubprompts`: a list row with sub-prompts renders
                    // byte-for-byte (its text holds the raw child lines), and the
                    // projection also retires legacy child markers below line 1.
                    (QueueEntry::Prompt(before_prompt), QueueEntry::Prompt(after_prompt))
                    | (QueueEntry::Completed(before_prompt), QueueEntry::Completed(after_prompt))
                        if !before_prompt.multiline
                            && !after_prompt.multiline
                            && agent_doc_element_queue::subprompts::has_subprompts(
                                &after_prompt.text,
                            ) =>
                    {
                        render(std::slice::from_ref(after))
                    }
                    // Runtime projection owns only the marker/attempt annotation in
                    // an otherwise-live row. Preserve the operator's exact source
                    // wrapper instead of canonicalizing a recovered multiline
                    // head (`---` + title + evidence fence) while the editor may
                    // also be adding a following row. Canonical rendering here can
                    // insert a synthetic closing fence and retarget that neighbor.
                    (QueueEntry::Prompt(before_prompt), QueueEntry::Prompt(after_prompt))
                    | (QueueEntry::Completed(before_prompt), QueueEntry::Completed(after_prompt))
                        if before_prompt.text != after_prompt.text =>
                    {
                        let before_prefix = before_prompt.text.lines().next().unwrap_or_default();
                        let after_prefix = after_prompt.text.lines().next().unwrap_or_default();
                        source
                            .find(before_prefix)
                            .map(|offset| {
                                let mut preserved = source.to_string();
                                preserved.replace_range(
                                    offset..offset + before_prefix.len(),
                                    after_prefix,
                                );
                                preserved
                            })
                            .unwrap_or_else(|| render(std::slice::from_ref(after)))
                    }
                    _ => render(std::slice::from_ref(after)),
                });
                projected.replace_range(range.clone(), &replacement);
            }
        }
    }
    let stripped = strip_unspanned_empty_list_placeholders(&projected)?;
    if stripped == body && !markers_changed {
        return Ok(None);
    }
    let reparsed = parse(&stripped)?;
    if markers_changed {
        validate_in_progress_marker_projection(&entries, &reparsed)?;
        anyhow::ensure!(
            reparsed == marked_entries,
            "queue runtime projection changed non-marker row structure"
        );
    } else {
        anyhow::ensure!(
            reparsed == entries,
            "removing an empty list placeholder changed queue structure"
        );
    }
    Ok(Some((stripped, reparsed)))
}

/// Runtime projection is lossless for untouched rows, so an unchanged context
/// parent otherwise bypasses [`render`] and retains a legacy bare list line.
/// Canonicalize only depth-zero structural parents here; nested rows are not
/// navigation headings and leaf presentation remains outside this projection.
fn rendered_top_level_group_parent(entries: &[QueueEntry], index: usize) -> Option<String> {
    (entry_indent(entries.get(index)?) == Some(0) && entry_is_group_parent(entries, index))
        .then(|| render(std::slice::from_ref(&entries[index])))
}

/// Project request-linked operator actions (`🙋 ... [#id]`) without changing queue
/// identity or the mutually-exclusive worker lifecycle marker. `actions` holds
/// `(queue_item, request_id)` pairs captured with the closeout; an existing
/// annotation is retained only while its same-id `agent:todo` row is open.
/// A nested run item matches the brief's collapsed origin as well as its
/// parent-line work identity (`operator_request_item_matches_row`).
pub fn project_prompt_operator_actions(
    body: &str,
    actions: &[(String, String)],
    open_todo_ids: &std::collections::HashSet<String>,
) -> Result<Option<(String, Vec<QueueEntry>)>> {
    let spans = parse_spans(body)?;
    let entries = spans
        .iter()
        .map(|(entry, _)| entry.clone())
        .collect::<Vec<_>>();
    let Some(mut marked_entries) = set_prompt_operator_actions(&entries, actions, open_todo_ids)
    else {
        return Ok(None);
    };
    for ((before, range), after) in spans.iter().zip(&mut marked_entries) {
        let source = &body[range.clone()];
        if before == after || source_has_queue_bullet(source) {
            continue;
        }
        let (QueueEntry::Prompt(prompt) | QueueEntry::Completed(prompt)) = after else {
            continue;
        };
        prompt.text = clear_leading_operator_action_marker(&prompt.text);
    }
    validate_in_progress_marker_projection(&entries, &marked_entries)?;

    let mut projected = body.to_string();
    for ((before, range), after) in spans.iter().zip(&marked_entries).rev() {
        if before != after {
            let source = &body[range.clone()];
            let replacement = operator_action_projection_replacement(source, before, after);
            projected.replace_range(range.clone(), &replacement);
        }
    }
    let reparsed = parse(&projected)?;
    validate_in_progress_marker_projection(&entries, &reparsed)?;
    anyhow::ensure!(
        reparsed == marked_entries,
        "queue operator-action projection changed non-marker row structure"
    );
    if projected == body {
        return Ok(None);
    }
    Ok(Some((projected, reparsed)))
}

fn source_has_queue_bullet(source: &str) -> bool {
    let first = source.trim_start();
    if ["- ", "* ", "+ "]
        .iter()
        .any(|marker| first.starts_with(marker))
    {
        return true;
    }
    let digits = first.bytes().take_while(u8::is_ascii_digit).count();
    digits > 0
        && first
            .get(digits..)
            .is_some_and(|rest| rest.starts_with(". ") || rest.starts_with(") "))
}

fn clear_leading_operator_action_marker(text: &str) -> String {
    let leading_len = text.len() - text.trim_start().len();
    let (leading, rest) = text.split_at(leading_len);
    let marker = agent_doc_document::queue_projection::operator_action_marker();
    match rest
        .strip_prefix(marker)
        .or_else(|| rest.strip_prefix("🙋"))
    {
        Some(after) => format!("{leading}{}", after.trim_start()),
        None => text.to_string(),
    }
}

/// Preserve a legacy inferred prompt's exact source wrapper while projecting
/// its operator-action annotation. Some pasted transcript lines are actionable
/// queue rows even though they have no Markdown list bullet. Canonically
/// rendering one of those rows creates a new list item and can absorb the
/// following indented transcript lines into it, changing queue cardinality.
fn operator_action_projection_replacement(
    source: &str,
    before: &QueueEntry,
    after: &QueueEntry,
) -> String {
    if source_has_queue_bullet(source) {
        return render(std::slice::from_ref(after));
    }

    match (before, after) {
        (QueueEntry::Prompt(before_prompt), QueueEntry::Prompt(after_prompt))
        | (QueueEntry::Completed(before_prompt), QueueEntry::Completed(after_prompt))
            if before_prompt.text != after_prompt.text =>
        {
            source
                .find(&before_prompt.text)
                .map(|offset| {
                    let mut preserved = source.to_string();
                    preserved.replace_range(
                        offset..offset + before_prompt.text.len(),
                        &after_prompt.text,
                    );
                    preserved
                })
                .unwrap_or_else(|| render(std::slice::from_ref(after)))
        }
        _ => render(std::slice::from_ref(after)),
    }
}

/// Project request-linked operator actions in every queue block in `content`.
///
/// Queue selection governs execution order, not decision visibility. A single
/// reserved request id may annotate several prompts (and several `agent:run`
/// blocks), so opening or resolving it must update all of those occurrences in
/// one document successor.
pub fn project_all_prompt_operator_actions(
    content: &str,
    actions: &[(String, String)],
    open_todo_ids: &std::collections::HashSet<String>,
) -> Result<Option<String>> {
    let components = agent_doc_element::element::parse(content)?;
    let queues = crate::queue_set::QueueSet::parse(content, &components)?;
    let mut replacements = Vec::new();
    for queue in queues.blocks() {
        let component = queue.component;
        if let Some((projected, _)) =
            project_prompt_operator_actions(component.content(content), actions, open_todo_ids)?
        {
            replacements.push((component.open_end, component.close_start, projected));
        }
    }
    if replacements.is_empty() {
        return Ok(None);
    }
    replacements.sort_by_key(|(start, _, _)| std::cmp::Reverse(*start));
    let mut projected = content.to_string();
    for (start, end, body) in replacements {
        projected.replace_range(start..end, &body);
    }
    Ok(Some(projected))
}

pub fn set_prompt_operator_actions(
    entries: &[QueueEntry],
    actions: &[(String, String)],
    open_todo_ids: &std::collections::HashSet<String>,
) -> Option<Vec<QueueEntry>> {
    let mut updated = entries.to_vec();
    let mut changed = false;
    for index in 0..updated.len() {
        let group_origin = if entry_is_group_parent(entries, index) {
            let own_indent = entry_indent(&entries[index]).unwrap_or(0);
            let end = entries[index + 1..]
                .iter()
                .position(|entry| entry_indent(entry).is_some_and(|indent| indent <= own_indent))
                .map_or(entries.len(), |offset| index + 1 + offset);
            let subtree = render(&entries[index..end]);
            Some(
                agent_doc_document::queue_projection::operator_request_origin_item(
                    // Navigation headings are binary-owned presentation, not
                    // part of the parent work identity captured by a request.
                    strip_top_level_queue_heading(strip_queue_bullet(subtree.trim_end())),
                ),
            )
        } else {
            None
        };
        let entry = &mut updated[index];
        let (prompt, live) = match entry {
            QueueEntry::Prompt(prompt) => (prompt, true),
            QueueEntry::Completed(prompt) => (prompt, false),
            _ => continue,
        };
        let mut ids = agent_doc_document::queue_projection::operator_action_ids(&prompt.text)
            .into_iter()
            .filter(|id| open_todo_ids.contains(id))
            .collect::<Vec<_>>();
        let mut waiting_answer_selected = false;
        if live {
            // Request ids this closeout's operator actions attach to the row.
            // Computed before the waiting gate below so the gate sees the same
            // request whether or not `🙋` is already rendered: operator-action
            // ids parse only behind the glyph, so deriving the waiting identity
            // from them alone made the bare row and the `🙋` row take different
            // branches, and a replay toggled the glyph forever (sdk-dev.md
            // 2026-11-03).
            let mut action_ids: Vec<String> = Vec::new();
            for (queue_item, request_id) in actions {
                let request_id = request_id.to_ascii_lowercase();
                if !agent_doc_document::queue_projection::is_reserved_operator_action_id(
                    &request_id,
                ) {
                    continue;
                }
                let direct_match =
                    agent_doc_document::queue_projection::operator_request_item_matches_row(
                        &prompt.text,
                        queue_item,
                    );
                let group_match = group_origin.as_deref().is_some_and(|origin| {
                    agent_doc_document::queue_projection::operator_request_origin_item(queue_item)
                        == origin
                });
                if open_todo_ids.contains(&request_id)
                    && (direct_match || group_match)
                    && !action_ids.contains(&request_id)
                {
                    action_ids.push(request_id);
                }
            }
            // `#waitingselectboundary`: the Waiting-on-you tree is a
            // binary-owned view of Todo state, not operator-authored run
            // selection. Keep its parent explicitly gated by the matching
            // open Todo so lifecycle settling cannot synthesize a runnable
            // "Complete the remaining work" child and dispatch it.
            let waiting_id = prompt
                .text
                .contains(crate::queue_consume::WAITING_ON_YOU_ITEM_MARKER)
                .then(|| {
                    ids.first()
                        .or_else(|| action_ids.first())
                        .cloned()
                        .or_else(|| {
                            match agent_doc_element_queue::queue_head_identity(&prompt.text) {
                                agent_doc_element_queue::QueueItemIdentity::Id(id) => Some(id),
                                agent_doc_element_queue::QueueItemIdentity::FreeText(_) => None,
                            }
                        })
                        // A legacy text-led waiting head carries its ids after
                        // the work text (`... <!-- agent-doc:waiting-item -->
                        // [#todo-id] [#subagent-operator-request-x]`). Read
                        // them there, request id first, so the bare and the
                        // `🙋` renderings take the same gate branch.
                        .or_else(|| {
                            let ids = queue_prompt_reference_ids(
                                agent_doc_element_queue::strip_attempt_projection_prefix(
                                    &prompt.text,
                                ),
                            )
                            .into_iter()
                            .filter(|id| open_todo_ids.contains(id))
                            .collect::<Vec<_>>();
                            ids.iter()
                                .find(|id| {
                                    agent_doc_document::queue_projection::is_reserved_operator_action_id(id)
                                })
                                .or_else(|| ids.first())
                                .cloned()
                        })
                })
                .flatten();
            if let Some(id) = waiting_id
                && open_todo_ids.contains(&id)
            {
                let operator_replied = waiting_item_has_operator_reply(entries, index);
                let attempt_started =
                    agent_doc_document::queue_projection::has_lifecycle_marker(&prompt.text);
                if operator_replied && !attempt_started {
                    // The reply selects this waiting item for one attempt. Do
                    // not leave the pre-answer gate on it or dispatch cannot
                    // claim the intended parent identity.
                    ids.retain(|candidate| candidate != &id);
                    waiting_answer_selected = true;
                } else if !ids.contains(&id) {
                    // Before an answer, and again after an attempt has started,
                    // the still-open Todo keeps the selector explicitly
                    // waiting. It may be struck only when the Todo closes.
                    ids.push(id);
                }
            }
            for request_id in action_ids {
                if !ids.contains(&request_id) {
                    ids.push(request_id);
                }
            }
            // `#dupetags`: `🙋` is the projection of the row's open request
            // todos. A work row whose trailing request run still names an open
            // todo keeps (or regains) the glyph even when this pass carries no
            // closeout actions and the glyph was dropped. Waiting-on-you items
            // own their own gate above.
            if !waiting_answer_selected
                && !prompt
                    .text
                    .contains(crate::queue_consume::WAITING_ON_YOU_ITEM_MARKER)
            {
                for request_id in
                    agent_doc_document::queue_projection::unmarked_operator_request_run_ids(
                        &prompt.text,
                    )
                {
                    if open_todo_ids.contains(&request_id) && !ids.contains(&request_id) {
                        ids.push(request_id);
                    }
                }
            }
        } else {
            ids.clear();
        }
        let mut projected = if waiting_answer_selected {
            clear_waiting_item_operator_gate(&prompt.text)
        } else if let Some(gated) = waiting_item_identity_gate(&prompt.text, &ids) {
            gated
        } else {
            agent_doc_document::queue_projection::apply_operator_action_ids(&prompt.text, &ids)
        };
        // `#opverifyrest`: a bare `🙋` on an `[operator-verify]` row is the
        // operator wait, not a request annotation. Clearing it here would
        // let the next pending paint put the row back in the agent inbox.
        if ids.is_empty()
            && let Some(rested) = crate::queue_continuation::rest_operator_verify_text(&projected)
        {
            projected = rested;
        }
        if projected != prompt.text {
            prompt.text = projected;
            changed = true;
        }
    }
    changed.then_some(updated)
}

/// Render the open-Todo gate on a waiting item that already carries its only
/// gate id: the bare `🙋` glyph before the row, the id left where it is.
///
/// The general renderer reads `🙋 [#id] work` as the legacy
/// request-prefix spelling and moves the id to the row's tail. On a waiting
/// head that id is the item's own identity, so the next pass found a
/// different first token and moved it again: `🙋 [#id] work` and
/// `🙋 work [#id]` alternated forever.
fn waiting_item_identity_gate(text: &str, ids: &[String]) -> Option<String> {
    if !text.contains(crate::queue_consume::WAITING_ON_YOU_ITEM_MARKER) {
        return None;
    }
    let [id] = ids else {
        return None;
    };
    let leading_len = text.len() - text.trim_start().len();
    let (leading, rest) = text.split_at(leading_len);
    let marker = agent_doc_document::queue_projection::operator_action_marker();
    let ungated = rest
        .strip_prefix(marker)
        .or_else(|| rest.strip_prefix("🙋"))
        .unwrap_or(rest)
        .trim_start();
    // The gate id is already one of the row's own ids (its leading Todo id,
    // or the id a legacy text-led head carries after its work text).
    let carried = queue_prompt_reference_ids(ungated)
        .iter()
        .any(|carried| carried.eq_ignore_ascii_case(id));
    if !carried {
        return None;
    }
    // Same spacing as the shared projection renderer: the glyph abuts a
    // lifecycle marker and is separated from anything else.
    let abuts = agent_doc_document::queue_projection::has_lifecycle_marker(ungated)
        && !ungated.starts_with('[');
    let separator = if abuts { "" } else { " " };
    Some(format!("{leading}{marker}{separator}{ungated}"))
}

/// Remove only the visible operator gate from a waiting item whose response
/// edge selected it. Unlike the general legacy-annotation normalizer, this
/// preserves the leading `[#todo-id]` as the durable node identity.
fn clear_waiting_item_operator_gate(text: &str) -> String {
    let leading_len = text.len() - text.trim_start().len();
    let (leading, rest) = text.split_at(leading_len);
    let marker = agent_doc_document::queue_projection::operator_action_marker();
    let after = rest
        .strip_prefix(marker)
        .or_else(|| rest.strip_prefix("🙋"));
    match after {
        Some(after) => format!("{leading}{}", after.trim_start()),
        None => text.to_string(),
    }
}

/// Drop a bare session invocation that is not the queue's only live wake.
///
/// GH #591: `agent-doc <file>` starts the session. Beside other live work, or
/// once the row has been completed, it is not a task. The row, a binary
/// follow-up under it (`Complete the remaining work for the parent item.`),
/// and generated response metadata go away. A real nested prompt is promoted.
/// A lone live invocation stays so an empty queue can still wake the
/// supervisor, and any follow-up under that lone row is removed. A second
/// live copy of that same invocation is dropped.
pub fn retire_session_invocation_rows(entries: &mut Vec<QueueEntry>) -> bool {
    let mut changed = false;
    let mut index = 0;
    while index < entries.len() {
        if session_invocation_prompt(&entries[index]).is_none() {
            index += 1;
            continue;
        }
        let end = invocation_subtree_end(entries, index);
        let other_live = entries
            .iter()
            .enumerate()
            .any(|(i, entry)| (i < index || i >= end) && is_other_live_queue_work(entry));
        let has_promotable = entries[index + 1..end]
            .iter()
            .any(is_promotable_invocation_descendant);
        let invocation_key = session_invocation_prompt(&entries[index])
            .and_then(|prompt| crate::session_trigger::session_invocation_key(&prompt.text));
        let duplicate_wake = invocation_key.as_ref().is_some_and(|key| {
            entries[..index].iter().any(|entry| {
                session_invocation_prompt(entry).is_some_and(|prompt| {
                    crate::session_trigger::session_invocation_key(&prompt.text).as_ref()
                        == Some(key)
                })
            })
        });
        let keep_wake = matches!(entries[index], QueueEntry::Prompt(_))
            && !other_live
            && !has_promotable
            && !duplicate_wake;
        let trigger_indent = entry_indent(&entries[index]).unwrap_or(0);
        let shift = entries[index + 1..end]
            .iter()
            .filter(|entry| is_promotable_invocation_descendant(entry))
            .filter_map(entry_indent)
            .min()
            .map(|indent| indent.saturating_sub(trigger_indent))
            .unwrap_or(0);
        let span: Vec<QueueEntry> = entries.drain(index..end).collect();
        let mut rebuilt = Vec::with_capacity(span.len());
        for (offset, entry) in span.into_iter().enumerate() {
            if offset == 0 {
                if keep_wake {
                    rebuilt.push(entry);
                } else {
                    changed = true;
                }
                continue;
            }
            if keep_wake || !is_promotable_invocation_descendant(&entry) {
                changed = true;
                continue;
            }
            rebuilt.push(outdent_queue_entry(entry, shift));
            changed = true;
        }
        let rebuilt_len = rebuilt.len();
        entries.splice(index..index, rebuilt);
        if rebuilt_len == 0 {
            continue;
        }
        index += rebuilt_len;
    }
    changed
}

/// [`retire_session_invocation_rows`] as a copy-on-write projection.
pub fn without_retired_session_invocations(entries: &[QueueEntry]) -> Option<Vec<QueueEntry>> {
    let mut updated = entries.to_vec();
    retire_session_invocation_rows(&mut updated).then_some(updated)
}

fn session_invocation_prompt(entry: &QueueEntry) -> Option<&QueuePrompt> {
    match entry {
        QueueEntry::Prompt(prompt) | QueueEntry::Completed(prompt)
            if crate::session_trigger::is_session_trigger_prompt(&prompt.text) =>
        {
            Some(prompt)
        }
        _ => None,
    }
}

fn is_other_live_queue_work(entry: &QueueEntry) -> bool {
    match entry {
        QueueEntry::Prompt(prompt) => {
            !crate::session_trigger::is_session_trigger_prompt(&prompt.text)
                && !crate::waiting_packet::is_binary_follow_up(&prompt.text)
        }
        _ => false,
    }
}

fn is_promotable_invocation_descendant(entry: &QueueEntry) -> bool {
    match entry {
        QueueEntry::Prompt(prompt) | QueueEntry::Completed(prompt) => {
            !crate::session_trigger::is_session_trigger_prompt(&prompt.text)
                && !crate::waiting_packet::is_binary_follow_up(&prompt.text)
                && generated_response_structure_indent(entry).is_none()
        }
        _ => false,
    }
}

fn invocation_subtree_end(entries: &[QueueEntry], index: usize) -> usize {
    let Some(own_indent) = entry_indent(&entries[index]) else {
        return index + 1;
    };
    entries[index + 1..]
        .iter()
        .position(|entry| entry_indent(entry).is_some_and(|indent| indent <= own_indent))
        .map_or(entries.len(), |offset| index + 1 + offset)
}

fn outdent_queue_entry(entry: QueueEntry, shift: usize) -> QueueEntry {
    if shift == 0 {
        return entry;
    }
    match entry {
        QueueEntry::Prompt(mut prompt) => {
            prompt.indent = prompt.indent.saturating_sub(shift);
            QueueEntry::Prompt(prompt)
        }
        QueueEntry::Completed(mut prompt) => {
            prompt.indent = prompt.indent.saturating_sub(shift);
            QueueEntry::Completed(prompt)
        }
        other => other,
    }
}

/// Settle a nested context row after every executable descendant has reached a
/// terminal presentation (`#queueactionablecontext`). A context row without
/// unresolved runtime evidence is history and closes with its children. When
/// lifecycle or operator-action evidence still says work remains, move that
/// evidence to one concrete child so the queue never ends at an inert parent.
///
/// A bare session invocation is retired first (`#sessiontriggerretire`, GH #591)
/// so settlement cannot complete it or mint a follow-up under it.
///
/// Process deepest parents first. A synthesized child then also makes every
/// ancestor executable through that leaf, avoiding duplicate follow-ups at
/// each level of one nested lineage.
///
/// An answered question under a row that is work of its own does not finish
/// that row (`#answeredquestionparent`, [`crate::answered_question`]). An agent
/// row gets one completion child, so it stays dispatchable; a row that waits on
/// a person or on an open prompt blocker is left as it is.
pub fn settle_inert_group_parents(
    entries: &[QueueEntry],
    open_todo_ids: &std::collections::HashSet<String>,
) -> Option<Vec<QueueEntry>> {
    settle_inert_group_parents_with(entries, open_todo_ids, &|_| false)
}

/// [`settle_inert_group_parents`] with the claim ledger: a row with open work of
/// its own that a live worker holds gets no completion child, which would
/// dispatch the same work twice.
pub fn settle_inert_group_parents_with(
    entries: &[QueueEntry],
    open_todo_ids: &std::collections::HashSet<String>,
    is_claimed: &dyn Fn(&str) -> bool,
) -> Option<Vec<QueueEntry>> {
    use agent_doc_document::queue_projection::{
        QueueLifecycleMarker, apply_lifecycle_marker_with_blockers, apply_operator_action_ids,
        apply_owner_projection, blocked_marker_ids, lifecycle_marker, operator_action_ids,
        owner_projection, remove_operator_action_ids,
    };

    let mut updated = entries.to_vec();
    // `#followupchain`: heal the nested copies of one follow-up an older
    // binary minted every cycle before the guard below, so one row remains.
    let mut changed = crate::follow_up_chain::collapse_follow_up_chains(&mut updated);
    // `#reconcilerowverify`: the reconcile child closes with its item.
    changed |= crate::follow_up_chain::close_reconciled_children(&mut updated);
    changed |= retire_session_invocation_rows(&mut updated);
    let group_indexes = updated
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| {
            matches!(entry, QueueEntry::Prompt(_))
                .then_some(index)
                .filter(|index| entry_is_group_parent(&updated, *index))
        })
        .collect::<Vec<_>>();

    for index in group_indexes.into_iter().rev() {
        // `#waitingpacketowner`: a waiting item and its packet are a binary
        // view of open Todo state. Settling must never synthesize a runnable
        // follow-up child inside it (`Complete the remaining work ...`).
        if crate::waiting_packet::waiting_owner(&updated, index).is_some() {
            continue;
        }
        let own_indent = entry_indent(&updated[index]).unwrap_or(0);
        let end = updated[index + 1..]
            .iter()
            .position(|entry| entry_indent(entry).is_some_and(|indent| indent <= own_indent))
            .map_or(updated.len(), |offset| index + 1 + offset);
        // `#followupchain`: a follow-up row that keeps its own evidence under
        // its response is still the live end of this lineage.
        let has_live_leaf = (index + 1..end).any(|descendant| match &updated[descendant] {
            QueueEntry::Prompt(prompt) => {
                !entry_is_group_parent(&updated, descendant)
                    || crate::follow_up_chain::holds_follow_up_evidence(prompt)
                    || crate::answered_question::parent_work_open(&updated, descendant)
            }
            _ => false,
        });
        if has_live_leaf {
            continue;
        }

        let QueueEntry::Prompt(parent) = &updated[index] else {
            continue;
        };
        let marker = lifecycle_marker(&parent.text);
        let owner = owner_projection(&parent.text);
        let blockers = blocked_marker_ids(&parent.text);
        let action_ids = operator_action_ids(&parent.text)
            .into_iter()
            .filter(|id| open_todo_ids.contains(id))
            .collect::<Vec<_>>();
        // Terminal context history keeps the work and any resolved request id,
        // never the runtime projection that used to gate it. In particular,
        // `strip_in_progress_marker_for_display` does not remove the orthogonal
        // `🙋` glyph, so using it here left a resolved decision visibly blocked
        // after every descendant had already completed. The shared strike
        // normalizer removes lifecycle, owner, and operator-action prefixes
        // while preserving a trailing resolved `[#request-id]` as provenance.
        let mut parent_text = struck_work_text(&parent.text).to_string();
        parent_text = remove_operator_action_ids(&parent_text, &action_ids);

        // `#answeredquestionparent`
        let work_open = crate::answered_question::parent_work_open(&updated, index);
        if work_open
            && (crate::answered_question::holds_blocker_next(&updated, index)
                || (marker.is_none()
                    && action_ids.is_empty()
                    && (crate::answered_question::waits_on_person(&parent.text)
                        || is_claimed(&parent_text))))
        {
            continue;
        }

        if marker.is_none() && action_ids.is_empty() && !work_open {
            let mut completed = parent.clone();
            completed.text = parent_text;
            updated[index] = QueueEntry::Completed(completed);
            changed = true;
            continue;
        }

        let follow_up_text = if !action_ids.is_empty() {
            "Resolve the open operator action to complete the parent item."
        } else {
            match marker {
                Some(QueueLifecycleMarker::Blocked) => {
                    "Resolve the blockers and complete the remaining work for the parent item."
                }
                Some(
                    QueueLifecycleMarker::Lost
                    | QueueLifecycleMarker::LostClaimed
                    | QueueLifecycleMarker::LostRunning,
                ) => "Retry the lost work and complete the parent item.",
                Some(QueueLifecycleMarker::Claimed | QueueLifecycleMarker::Running) => {
                    "Complete the in-progress work for the parent item."
                }
                Some(
                    QueueLifecycleMarker::Reported
                    | QueueLifecycleMarker::LostReported
                    | QueueLifecycleMarker::Reconciling,
                ) => crate::waiting_packet::RECONCILE_REPORTED_SENTENCE,
                Some(QueueLifecycleMarker::Unknown) => {
                    "Diagnose the conflicting work state, then complete the parent item."
                }
                Some(QueueLifecycleMarker::Skipped) => {
                    "Resume or explicitly close the skipped work for the parent item."
                }
                Some(QueueLifecycleMarker::AwaitingOperator) => {
                    "Resolve the operator decision needed to complete the parent item."
                }
                Some(QueueLifecycleMarker::Pending | QueueLifecycleMarker::Seen) | None => {
                    "Complete the remaining work for the parent item."
                }
            }
        };
        // `#followupchain`: a row that already is this follow-up keeps its
        // evidence. Its own response child makes it inert structure, but
        // moving the evidence to a nested copy of the same sentence would
        // repeat on that copy's response next cycle: one more level, and the
        // marker hopping down, every pass.
        if crate::waiting_packet::binary_follow_up_sentence(&parent_text) == Some(follow_up_text) {
            continue;
        }
        if parent_text != parent.text {
            let mut clean_parent = parent.clone();
            clean_parent.text = parent_text;
            updated[index] = QueueEntry::Prompt(clean_parent);
        }
        let mut child_text = apply_operator_action_ids(follow_up_text, &action_ids);
        if let Some(marker) = marker {
            child_text = apply_lifecycle_marker_with_blockers(&child_text, marker, &blockers);
        }
        child_text = apply_owner_projection(&child_text, owner.as_ref());
        updated.insert(
            end,
            QueueEntry::Prompt(QueuePrompt {
                note: None,
                text: child_text,
                multiline: false,
                indent: own_indent + 2,
                ordered_marker: None,
            }),
        );
        changed = true;
    }

    changed.then_some(updated)
}

fn without_lifecycle_marker(entry: &QueueEntry) -> QueueEntry {
    let mut normalized = entry.clone();
    match &mut normalized {
        QueueEntry::Prompt(prompt) | QueueEntry::Completed(prompt) => {
            if let Some(stripped) = strip_in_progress_marker_for_display(&prompt.text) {
                prompt.text = stripped;
            }
        }
        _ => {}
    }
    normalized
}

/// Return the active marker targets when `after_body` differs from `before_body`
/// only by queue lifecycle markers. Structural queue maintenance returns `None`.
pub fn in_progress_marker_only_targets(
    before_body: &str,
    after_body: &str,
) -> Result<Option<Vec<String>>> {
    let before = parse(before_body)?;
    let after = parse(after_body)?;
    let carries_skip_marker = before.iter().chain(&after).any(|entry| match entry {
        QueueEntry::Prompt(prompt) | QueueEntry::Completed(prompt) => {
            agent_doc_document::queue_projection::has_skip_marker(&prompt.text)
                || agent_doc_document::queue_projection::has_awaiting_operator_marker(&prompt.text)
                || agent_doc_document::queue_projection::lifecycle_marker(&prompt.text)
                    == Some(agent_doc_document::queue_projection::QueueLifecycleMarker::Blocked)
        }
        _ => false,
    });
    // The skip (`⏭️`), awaiting-operator (`⏳`) and blocked (`⛔`,
    // `#queueblocked`) projections have their own id-backed target sets. Do
    // not reinterpret a mixed update as an in-progress-only projection during
    // rebase.
    if before.len() != after.len()
        || carries_skip_marker
        || before
            .iter()
            .map(without_lifecycle_marker)
            .ne(after.iter().map(without_lifecycle_marker))
    {
        return Ok(None);
    }
    validate_in_progress_marker_projection(&before, &after)?;
    Ok(Some(
        after
            .iter()
            .filter_map(|entry| match entry {
                QueueEntry::Prompt(prompt)
                    if agent_doc_document::queue_projection::has_in_progress_marker(
                        &prompt.text,
                    ) =>
                {
                    Some(strip_in_progress_marker(&prompt.text))
                }
                _ => None,
            })
            .collect(),
    ))
}

/// `#queueskip`: stamp the visible `⏭️` skip marker on every live prompt whose
/// `#id` is in `skipped_ids`, and remove a stale `⏭️` from any prompt no longer
/// skipped. Run AFTER [`set_prompts_in_progress`] (which stamps `🚧` on the
/// selected head and strips markers elsewhere), so a skipped head that was left
/// bare gets its marker back and a head that stopped being skipped loses it.
/// Returns `Some(new_entries)` when any marker changed, `None` otherwise.
pub fn set_prompts_skipped(
    entries: &[QueueEntry],
    skipped_ids: &std::collections::HashSet<String>,
) -> Option<Vec<QueueEntry>> {
    set_prompts_lifecycle_markers(entries, skipped_ids, &std::collections::HashSet::new())
}

/// Reconcile the id-backed lifecycle projections that follow the `🚧` pass:
/// `⏳` on heads in `awaiting_ids` (`#queueawaitop`), `🙋` on a head whose own
/// text carries `[operator-verify]` with no inline verdict
/// (`#humanfollowupowner`, `#opverifyrest`), and `⏭️` on heads in
/// `skipped_ids` (`#queueskip`), clearing a stale `⏳` or `⏭️` from every
/// other head. The inline tag rests as `🙋`, not `📥` and not `⏳`: `📥` is
/// the agent inbox and holds the turn.
///
/// A head that already carries `🚧` is left untouched (`#claimskipmarker`):
/// `🚧` is the in-flight projection (the inline head or a worker's live claim),
/// and a later pass must never re-label work that is running. Awaiting wins
/// over skipped, because a head waiting on the operator was never dispatched,
/// so it cannot have "come back unconsumed".
pub fn set_prompts_lifecycle_markers(
    entries: &[QueueEntry],
    skipped_ids: &std::collections::HashSet<String>,
    awaiting_ids: &std::collections::HashSet<String>,
) -> Option<Vec<QueueEntry>> {
    use agent_doc_document::queue_projection as qp;
    let mut changed = false;
    let out = entries
        .iter()
        .map(|entry| match entry {
            QueueEntry::Prompt(prompt)
                if !matches!(
                    qp::lifecycle_marker(&prompt.text),
                    Some(
                        qp::QueueLifecycleMarker::Blocked
                            | qp::QueueLifecycleMarker::Claimed
                            | qp::QueueLifecycleMarker::Running
                            | qp::QueueLifecycleMarker::Reported
                            | qp::QueueLifecycleMarker::Lost
                            | qp::QueueLifecycleMarker::LostClaimed
                            | qp::QueueLifecycleMarker::LostRunning
                            | qp::QueueLifecycleMarker::LostReported
                            | qp::QueueLifecycleMarker::Reconciling
                            | qp::QueueLifecycleMarker::Unknown
                    )
                ) =>
            {
                let mut next = prompt.clone();
                // `#gatedheadpending`: a `do [#subagent-operator-request-…]`
                // head's reserved id reads as an annotation, not its id.
                let id = do_prompt_id(&next.text)
                    .or_else(|| crate::queue_continuation::reserved_request_head_id(&next.text));
                // `#humanfollowupowner` / `#opverifyrest`: a row whose own text
                // gates it on the operator (`[operator-verify]`, no inline
                // verdict) rests as `🙋`, whatever id the scan finds. A
                // free-text follow-up row's first `#` may be a pull request
                // number. An id-backed head with no inline tag still uses `⏳`.
                let inline_operator =
                    crate::queue_continuation::head_awaits_operator_inline(&next.text);
                let awaiting =
                    id.as_ref().is_some_and(|id| awaiting_ids.contains(id)) || inline_operator;
                let skipped = !awaiting && id.as_ref().is_some_and(|id| skipped_ids.contains(id));
                let has_awaiting = qp::has_awaiting_operator_marker(&next.text);
                let has_skip = qp::has_skip_marker(&next.text);
                let text = if inline_operator {
                    crate::queue_continuation::rest_operator_verify_text(&next.text)
                } else if awaiting {
                    (!has_awaiting).then(|| qp::apply_awaiting_operator_marker(&next.text))
                } else if skipped {
                    (!has_skip).then(|| qp::apply_skip_marker(&next.text))
                } else if has_awaiting || has_skip {
                    qp::strip_in_progress_marker_for_display(&next.text)
                } else {
                    None
                };
                if let Some(text) = text {
                    next.text = text;
                    changed = true;
                }
                QueueEntry::Prompt(next)
            }
            _ => entry.clone(),
        })
        .collect::<Vec<_>>();
    changed.then_some(out)
}

/// Apply the canonical operator pin to a head **idempotently** (`#pushpinaccum`).
///
/// A queue head carries exactly **one** leading priority marker. This strips any
/// existing leading operator/agent pin marker(s) (`:pushpin:` / `:round_pushpin:`
/// in any spelling) plus surrounding whitespace, then prefixes a single
/// `:pushpin:`. Two accumulation bugs are closed:
/// - **Promotion dedup:** promoting a `:round_pushpin:` (agent) head to a
///   `:pushpin:` (operator) head REPLACES the marker instead of stacking it, so
///   the result is `:pushpin: do [#x]`, never `:pushpin: :round_pushpin: do [#x]`.
/// - **Re-pin no-op:** re-pinning an already-`:pushpin:` head yields the same
///   text (idempotent), never `:pushpin: :pushpin: do [#x]`.
fn apply_operator_pin(text: &str) -> String {
    format!("{} {}", prioritized_marker(), strip_priority_markers(text))
}

pub fn annotate_operator_priority_reorders(
    snapshot: &[QueueEntry],
    current: &[QueueEntry],
) -> Option<Vec<QueueEntry>> {
    let snapshot_prompts: Vec<String> = snapshot
        .iter()
        .filter_map(|entry| match entry {
            QueueEntry::Prompt(prompt) => Some(strip_priority_markers(&prompt.text)),
            _ => None,
        })
        .collect();
    if snapshot_prompts.is_empty() {
        return None;
    }

    // Match each current prompt to its snapshot slot (first unused identical
    // identity). Freshly added lines have no slot and never pin here (`#7r2s`).
    let mut used = vec![false; snapshot_prompts.len()];
    // (index into `out`, current prompt slot, snapshot slot)
    let mut matched: Vec<(usize, usize, usize)> = Vec::new();
    let mut prompt_slot = 0usize;
    for (idx, entry) in current.iter().enumerate() {
        let QueueEntry::Prompt(prompt) = entry else {
            continue;
        };
        let identity = strip_priority_markers(&prompt.text);
        if let Some(slot) = snapshot_prompts
            .iter()
            .enumerate()
            .find_map(|(slot, snap)| (!used[slot] && snap == &identity).then_some(slot))
        {
            used[slot] = true;
            matched.push((idx, prompt_slot, slot));
        }
        prompt_slot += 1;
    }

    // `#queuemovepinneighbors`: only the line the operator actually MOVED is a
    // promotion. The old rule pinned every prompt whose slot index fell, so
    // moving ONE line down shifted each line beneath it up a slot and stamped a
    // 📌 the operator never typed on all of them (observed 2026-09-30 when the
    // operator parked `#release` at the queue tail). The lines that kept their
    // relative order form the longest increasing run of snapshot slots; a line
    // outside it that now sits above a line it used to follow, AND whose slot
    // actually rose, moved UP. Ties pick the run ending on the smallest slot, so
    // in a two-line swap the line that rose is the one pinned.
    let n = matched.len();
    let mut len = vec![1usize; n];
    let mut prev: Vec<Option<usize>> = vec![None; n];
    for i in 0..n {
        for j in 0..i {
            if matched[j].2 < matched[i].2
                && (len[j] + 1 > len[i]
                    || (len[j] + 1 == len[i]
                        && prev[i].is_some_and(|p| matched[j].2 < matched[p].2)))
            {
                len[i] = len[j] + 1;
                prev[i] = Some(j);
            }
        }
    }
    let mut kept = vec![false; n];
    let mut cursor = (0..n).max_by(|&a, &b| {
        len[a]
            .cmp(&len[b])
            .then_with(|| matched[b].2.cmp(&matched[a].2))
    });
    while let Some(i) = cursor {
        kept[i] = true;
        cursor = prev[i];
    }

    let mut changed = false;
    let mut out = current.to_vec();
    for i in 0..n {
        let (idx, current_slot, slot) = matched[i];
        let moved_up = !kept[i]
            && current_slot < slot
            && matched[i + 1..].iter().any(|&(_, _, later)| later < slot);
        if !moved_up {
            continue;
        }
        if let QueueEntry::Prompt(prompt) = &mut out[idx]
            && !is_prioritized(&prompt.text)
        {
            // Idempotent promotion: drop any existing agent pin so an operator
            // reorder of a `:round_pushpin:` head yields a single `:pushpin:`,
            // not `:pushpin: :round_pushpin:` (`#pushpinaccum`).
            prompt.text = apply_operator_pin(&prompt.text);
            changed = true;
        }
    }

    changed.then_some(out)
}

/// Stable prompt identities for freshly operator-added queue prompts (`#7r2s`).
///
/// `annotate_operator_priority_reorders` only handles an *existing* prompt that
/// moved earlier. A brand-new line the operator just typed into the queue is
/// absent from `snapshot`; when it is also not one the binary just appended from
/// the backlog this cycle (`synced_ids`), treat its pin-independent text as an
/// operator-authored identity. Priority/DAG sorting can then position-lock that
/// identity at its authored slot without mutating visible prompt text with a
/// synthetic `:pushpin:`.
pub fn operator_authored_prompt_identities(
    snapshot: &[QueueEntry],
    current: &[QueueEntry],
    synced_ids: &std::collections::HashSet<String>,
) -> std::collections::HashSet<String> {
    let snapshot_identities: std::collections::HashSet<String> = snapshot
        .iter()
        .filter_map(|entry| match entry {
            QueueEntry::Prompt(prompt) => Some(strip_priority_markers(&prompt.text)),
            _ => None,
        })
        .collect();
    let synced_lc: std::collections::HashSet<String> = synced_ids
        .iter()
        .map(|id| id.to_ascii_lowercase())
        .collect();
    let mut identities = std::collections::HashSet::new();
    for entry in current {
        let do_id = entry_do_id(entry);
        let QueueEntry::Prompt(prompt) = entry else {
            continue;
        };
        let identity = strip_priority_markers(&prompt.text);
        if identity.trim().is_empty() {
            continue;
        }
        if snapshot_identities.contains(&identity) {
            continue; // not new this cycle
        }
        if do_id
            .as_deref()
            .is_some_and(|id| synced_lc.contains(&id.to_ascii_lowercase()))
        {
            continue; // binary appended it from the backlog, not an operator add
        }
        if is_prioritized(&prompt.text) || is_agent_prioritized(&prompt.text) {
            continue; // already carries an explicit priority marker
        }
        identities.insert(identity);
    }
    identities
}

/// Pin tier of a prompt's text: `0` = operator pin, `1` = agent pin, `2` =
/// unpinned. Tier 0 (operator pin) is position-locked by
/// `sort_prompts_by_priority` (`#queue-operator-pin-position-lock`); among the
/// reorderable remainder, agent pins (tier 1) sort before unpinned (tier 2).
fn priority_tier(text: &str) -> u8 {
    if is_prioritized(text) {
        0
    } else if is_agent_prioritized(text) {
        1
    } else {
        2
    }
}

fn entry_priority_tier(entry: &QueueEntry) -> u8 {
    match entry {
        QueueEntry::Prompt(p) | QueueEntry::Completed(p) => priority_tier(&p.text),
        _ => 2,
    }
}

/// True when `entry` is a `do [#id]` prompt whose id is in `backlog_sourced`
/// (the active-backlog ids the binary syncs into the queue this cycle via the
/// `queue` attribute). Such prompts are **append-stable**
/// (`#backlog-queue-append-stable`): the `priority` sort holds them in a tier
/// AFTER the pre-existing unpinned movable prompts (manual operator lines and
/// free-text prompts that were already in the queue), instead of interleaving
/// them by backlog rank. Operator/agent pins are unaffected — a pinned backlog
/// item is not held to the tail. The set is keyed off the *active backlog id*
/// (not a per-cycle "new this cycle" diff) so a previously-synced item stays
/// append-stable on later cycles instead of floating up once it is no longer
/// "fresh".
fn entry_is_backlog_sourced(
    entry: &QueueEntry,
    backlog_sourced: &std::collections::HashSet<String>,
) -> bool {
    if backlog_sourced.is_empty() {
        return false;
    }
    // Pinned prompts are never held to the tail — an operator/agent pin is an
    // explicit position signal that outranks append-stability.
    if entry_priority_tier(entry) != 2 {
        return false;
    }
    entry_do_id(entry).is_some_and(|id| backlog_sourced.contains(&id))
}

fn entry_identity(entry: &QueueEntry) -> Option<String> {
    match entry {
        QueueEntry::Prompt(p) | QueueEntry::Completed(p) => Some(strip_priority_markers(&p.text)),
        _ => None,
    }
}

fn entry_is_operator_authored(
    entry: &QueueEntry,
    operator_authored: &std::collections::HashSet<String>,
) -> bool {
    !operator_authored.is_empty()
        && entry_identity(entry).is_some_and(|identity| operator_authored.contains(&identity))
}

/// A visible in-progress marker is queue-lifecycle evidence that this prompt is
/// the active head. Priority and dependency maintenance may order future work,
/// but must never promote it over work the current turn is already executing.
fn entry_is_in_progress(entry: &QueueEntry) -> bool {
    match entry {
        QueueEntry::Prompt(prompt) | QueueEntry::Completed(prompt) => {
            agent_doc_document::queue_projection::has_in_progress_marker(&prompt.text)
        }
        _ => false,
    }
}

/// True when the `priority` sort has nothing to rank `entry` by
/// (`#queuerankless-anchor`): an unpinned prompt whose id is neither
/// backlog-sourced nor present in the backlog rank. A bare `#release` preset
/// reference is the observed case — it is not free text (so `#qauthorder`'s
/// free-text lock missed it), it has no backlog item, and its only sort key was
/// the "pre-existing" append-stable group, which floated it above every
/// backlog-sourced head on EVERY maintenance pass. An operator who parked it at
/// the tail watched it jump back up each cycle (2026-09-30,
/// `tasks/agent-doc/agent-doc-bugs.md`). A prompt with no priority signal has
/// no reason to move, so it holds its authored slot.
fn entry_has_no_priority_rank(
    entry: &QueueEntry,
    rank: &std::collections::HashMap<String, u8>,
    backlog_sourced: &std::collections::HashSet<String>,
) -> bool {
    entry_priority_tier(entry) == 2
        && !entry_is_backlog_sourced(entry, backlog_sourced)
        && !entry_do_id(entry).is_some_and(|id| rank.contains_key(&id))
}

pub fn sort_prompts_by_priority(
    entries: &[QueueEntry],
    rank: &std::collections::HashMap<String, u8>,
    backlog_sourced: &std::collections::HashSet<String>,
) -> Option<Vec<QueueEntry>> {
    sort_prompts_by_priority_with_operator_authored(
        entries,
        rank,
        backlog_sourced,
        &std::collections::HashSet::new(),
    )
}

pub fn sort_prompts_by_priority_with_operator_authored(
    entries: &[QueueEntry],
    rank: &std::collections::HashMap<String, u8>,
    backlog_sourced: &std::collections::HashSet<String>,
    operator_authored: &std::collections::HashSet<String>,
) -> Option<Vec<QueueEntry>> {
    // Nested/ordered lists are an operator-authored tree, not interchangeable
    // flat prompt slots. Their ordered edges are enforced by the shared DAG
    // projection; never flatten the visible grouping to restate that order.
    if has_nested_or_ordered_list(entries) {
        return None;
    }
    let positions: Vec<usize> = entries
        .iter()
        .enumerate()
        .filter_map(|(i, e)| matches!(e, QueueEntry::Prompt(_)).then_some(i))
        .collect();
    if positions.len() < 2 {
        return None;
    }
    let prompts: Vec<QueueEntry> = positions.iter().map(|&i| entries[i].clone()).collect();
    let n = prompts.len();
    // Operator pins (`__prioritized__` / `:pushpin:`, tier 0) are POSITION-LOCKED
    // (`#queue-operator-pin-position-lock`): the `priority` attribute must never
    // move an operator-pinned prompt — it stays at the exact slot where the
    // operator placed it. Only agent pins (`_prioritized_`, tier 1) and the
    // unpinned tail (tier 2) are reordered, and they fill *only the slots not
    // held by an operator pin*, agent pins first then unpinned in backlog rank
    // order. A constant secondary key for agent pins keeps their document order.
    //
    // `#backlog-queue-append-stable`: backlog-sourced unpinned prompts (ids in
    // `backlog_sourced`) get an extra group key (`1`) so they sort AFTER the
    // pre-existing unpinned prompts (group `0`) instead of interleaving by
    // backlog rank. Within the backlog-sourced group, backlog-priority rank then
    // document order are preserved. The default `queue` append therefore stays
    // appended even under `priority` — a freshly-scheduled item never floats
    // above a non-annotated free-text prompt that was already in the queue.
    let key = |idx: usize| -> (u8, u8, u8) {
        let e = &prompts[idx];
        let tier = entry_priority_tier(e); // 1 (agent pin) or 2 (unpinned) here
        if tier < 2 {
            (tier, 0, 0)
        } else {
            let group = u8::from(entry_is_backlog_sourced(e, backlog_sourced));
            let r = entry_do_id(e)
                .and_then(|id| rank.get(&id).copied())
                .unwrap_or(u8::MAX);
            (2, group, r)
        }
    };
    // Anchored slots are position-locked: operator pins (tier 0),
    // operator-authored identities (`#qauthorderpin`), free-text operator
    // lines (`#qauthorder`), and prompts with no priority rank
    // (`#queuerankless-anchor`). Only the remaining movable prompts reorder,
    // filling the slots not held by an anchor.
    let is_anchored = |idx: usize| {
        entry_priority_tier(&prompts[idx]) == 0
            || entry_is_in_progress(&prompts[idx])
            || entry_is_operator_authored(&prompts[idx], operator_authored)
            || is_free_text_prompt(&prompts[idx])
            || entry_has_no_priority_rank(&prompts[idx], rank, backlog_sourced)
    };
    let mut movable: Vec<usize> = (0..n).filter(|&i| !is_anchored(i)).collect();
    movable.sort_by_key(|&i| key(i));
    // Reassemble: walk the prompt slots in document order. An anchored slot keeps
    // its own prompt; every other slot draws the next entry from the reordered
    // `movable` queue.
    let mut mv = movable.into_iter();
    let mut order: Vec<usize> = Vec::with_capacity(n);
    for (i, _prompt) in prompts.iter().enumerate() {
        if is_anchored(i) {
            order.push(i);
        } else {
            order.push(
                mv.next()
                    .expect("movable slot count matches non-anchored prompts"),
            );
        }
    }
    if order.iter().enumerate().all(|(slot, &i)| slot == i) {
        return None;
    }
    let mut out = entries.to_vec();
    for (slot, &pos) in positions.iter().enumerate() {
        out[pos] = prompts[order[slot]].clone();
    }
    Some(out)
}

/// Priority-weighted topological sort of queue prompts (`#queue-auto-dag-priority`).
///
/// `deps` maps an item id to the ids it must be ordered *after* (`after=#id`,
/// from a backlog item's tokens); inline `after=` tokens on a queue prompt's own
/// text are merged in. Ordering is Kahn's algorithm with a priority-ordered ready
/// set: among prompts whose dependencies are already emitted, the next is chosen
/// by the same tie-break as [`sort_prompts_by_priority`] — operator pin, then
/// agent pin, then append-stable group (pre-existing before backlog-sourced),
/// then backlog-priority rank, then document order. Dependencies
/// therefore always precede their dependents, so a blocker outranks a pin (the
/// operator's stated exception), while an edge-free queue comes out identical to
/// the plain pin+priority sort. A dependency cycle is broken by emitting the
/// remaining prompts in priority order (never dropped). Returns `None` when there
/// are no resolvable edges (caller falls back to [`sort_prompts_by_priority`]) or
/// when the prompts are already in the computed order (idempotent).
pub fn sort_prompts_by_dag(
    entries: &[QueueEntry],
    rank: &std::collections::HashMap<String, u8>,
    deps: &std::collections::HashMap<String, Vec<String>>,
    backlog_sourced: &std::collections::HashSet<String>,
) -> Option<Vec<QueueEntry>> {
    sort_prompts_by_dag_with_operator_authored(
        entries,
        rank,
        deps,
        backlog_sourced,
        &std::collections::HashSet::new(),
    )
}

pub fn sort_prompts_by_dag_with_operator_authored(
    entries: &[QueueEntry],
    rank: &std::collections::HashMap<String, u8>,
    deps: &std::collections::HashMap<String, Vec<String>>,
    backlog_sourced: &std::collections::HashSet<String>,
    operator_authored: &std::collections::HashSet<String>,
) -> Option<Vec<QueueEntry>> {
    if has_nested_or_ordered_list(entries) {
        return None;
    }
    let positions: Vec<usize> = entries
        .iter()
        .enumerate()
        .filter_map(|(i, e)| matches!(e, QueueEntry::Prompt(_)).then_some(i))
        .collect();
    if positions.len() < 2 {
        return None;
    }
    let prompts: Vec<QueueEntry> = positions.iter().map(|&i| entries[i].clone()).collect();
    let n = prompts.len();

    // id -> prompt slot (first occurrence wins).
    let mut id_to_idx: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for (i, e) in prompts.iter().enumerate() {
        if let Some(id) = entry_do_id(e) {
            id_to_idx.entry(id).or_insert(i);
        }
    }
    // `#17jk`: free-text leaves are addressable too, keyed by the SAME
    // content-derived identity convergence and dedup already use
    // (`free_text_queue_head_identity`). Without this an ordered list of id-less
    // free-text prompts cannot compile to dependency edges at all, because
    // `after=` resolves only through this map.
    //
    // Deliberately NOT by minting a visible `[#id]` into the line. These are
    // operator-authored lines, and `#qauthorder` forbids mutating their visible
    // text to hold a slot — it says to key off the line's stable identity
    // instead, which is exactly what this does. Registered second and with
    // `or_insert`, so a real `#id` always wins a collision and existing
    // id-backed resolution is unchanged.
    for (i, e) in prompts.iter().enumerate() {
        if entry_do_id(e).is_some() {
            continue;
        }
        if let QueueEntry::Prompt(p) | QueueEntry::Completed(p) = e {
            let identity = crate::queue_heads::free_text_queue_head_identity(&p.text);
            if !identity.is_empty() {
                id_to_idx.entry(identity).or_insert(i);
            }
        }
    }

    // prereq[i] = prompt slots that must precede slot i (resolvable present nodes).
    let mut prereq: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut any_edge = false;
    for (i, e) in prompts.iter().enumerate() {
        let mut dep_ids: Vec<String> = Vec::new();
        if let Some(id) = entry_do_id(e)
            && let Some(d) = deps.get(&id)
        {
            dep_ids.extend(d.iter().cloned());
        }
        if let QueueEntry::Prompt(p) | QueueEntry::Completed(p) = e {
            dep_ids.extend(agent_doc_element_backlog::backlog::item_after_deps(&p.text));
        }
        for dep in dep_ids {
            if let Some(&j) = id_to_idx.get(&dep)
                && j != i
                && !prereq[i].contains(&j)
            {
                prereq[i].push(j);
                any_edge = true;
            }
        }
    }
    if !any_edge {
        return None;
    }

    // Movable (agent-pin/unpinned) priority key: agent pins (tier 1) before
    // unpinned (tier 2), then — for unpinned prompts — the append-stable group
    // (`#backlog-queue-append-stable`: pre-existing `0` before backlog-sourced
    // `1`), then backlog-priority rank, then document order. The dependency
    // topological pass still always wins, so a blocker that is backlog-sourced
    // can still precede a pre-existing dependent; append-stability only governs
    // the tie-break among edge-free / ready prompts.
    let movable_key = |idx: usize| -> (u8, u8, u8, usize) {
        let e = &prompts[idx];
        let tier = entry_priority_tier(e);
        if tier < 2 {
            (tier, 0, 0, idx)
        } else {
            let group = u8::from(entry_is_backlog_sourced(e, backlog_sourced));
            let r = entry_do_id(e)
                .and_then(|id| rank.get(&id).copied())
                .unwrap_or(u8::MAX);
            (tier, group, r, idx)
        }
    };
    // Anchored slots are position-locked in the DAG order: operator pins (tier 0),
    // operator-authored identities (`#qauthorderpin`), free-text operator
    // lines (`#qauthorder`), and prompts with no priority rank
    // (`#queuerankless-anchor`). An `after=` edge is itself an ordering signal,
    // so a rankless prompt on either end of an edge stays movable. Only movable
    // prompts reorder around the anchors, in dependency-respecting priority order.
    let mut on_edge = vec![false; n];
    for (i, pre) in prereq.iter().enumerate() {
        if !pre.is_empty() {
            on_edge[i] = true;
        }
        for &j in pre {
            on_edge[j] = true;
        }
    }
    let is_anchored = |idx: usize| {
        entry_priority_tier(&prompts[idx]) == 0
            || entry_is_in_progress(&prompts[idx])
            || entry_is_operator_authored(&prompts[idx], operator_authored)
            || is_free_text_prompt(&prompts[idx])
            || (!on_edge[idx] && entry_has_no_priority_rank(&prompts[idx], rank, backlog_sourced))
    };

    // Plain priority-weighted topological order over ALL prompts (Kahn). Used for
    // the no-operator-pin path and as the blocker-outranks-pin fallback. A
    // dependency cycle emits the remaining prompts in priority order (never
    // dropped).
    let plain_order = || -> Vec<usize> {
        let mut done = vec![false; n];
        let mut order: Vec<usize> = Vec::with_capacity(n);
        for _ in 0..n {
            let mut best: Option<usize> = None;
            for idx in 0..n {
                if done[idx] || prereq[idx].iter().any(|&j| !done[j]) {
                    continue;
                }
                if best.is_none_or(|b| movable_key(idx) < movable_key(b)) {
                    best = Some(idx);
                }
            }
            match best {
                Some(pick) => {
                    done[pick] = true;
                    order.push(pick);
                }
                None => {
                    let mut leftover: Vec<usize> = (0..n).filter(|&i| !done[i]).collect();
                    leftover.sort_by_key(|&i| movable_key(i));
                    order.extend(leftover);
                    break;
                }
            }
        }
        order
    };

    // `#queue-operator-pin-position-lock-dag`: operator pins are position-locked
    // in the DAG order exactly as in `sort_prompts_by_priority` — they keep their
    // document slot while only the movable (agent-pin/unpinned) prompts reorder
    // around them. The earlier DAG tie-break treated an operator pin as tier 0 in
    // the ready set, floating it ahead of earlier prompts whenever `after=#id`
    // edges existed. Anchor operator pins to their slots and fill the remaining
    // slots with the movable prompts in dependency-respecting priority order. If
    // anchoring would violate a dependency edge, the blocker outranks the pin and
    // we fall back to the plain dependency topo so a dependency is never broken.
    let order: Vec<usize> = if !(0..n).any(is_anchored) {
        plain_order()
    } else {
        let movable: Vec<usize> = (0..n).filter(|&i| !is_anchored(i)).collect();
        let movable_set: std::collections::HashSet<usize> = movable.iter().copied().collect();
        // Topological order over the movable prompts only; operator-pin
        // prerequisites are placed separately at their anchor slots, so treat
        // them as already satisfied here.
        let mut done_m: std::collections::HashSet<usize> = std::collections::HashSet::new();
        let mut movable_seq: Vec<usize> = Vec::with_capacity(movable.len());
        for _ in 0..movable.len() {
            let mut best: Option<usize> = None;
            for &idx in &movable {
                if done_m.contains(&idx) {
                    continue;
                }
                if prereq[idx]
                    .iter()
                    .any(|&j| movable_set.contains(&j) && !done_m.contains(&j))
                {
                    continue;
                }
                if best.is_none_or(|b| movable_key(idx) < movable_key(b)) {
                    best = Some(idx);
                }
            }
            match best {
                Some(pick) => {
                    done_m.insert(pick);
                    movable_seq.push(pick);
                }
                None => {
                    let mut leftover: Vec<usize> = movable
                        .iter()
                        .copied()
                        .filter(|i| !done_m.contains(i))
                        .collect();
                    leftover.sort_by_key(|&i| movable_key(i));
                    movable_seq.extend(leftover);
                    break;
                }
            }
        }
        // Fill: anchored slots (operator pins + free-text) keep their document
        // slot; movable prompts fill the rest in `movable_seq` order.
        let mut anchored: Vec<usize> = Vec::with_capacity(n);
        let mut mv = movable_seq.into_iter();
        for slot in 0..n {
            if is_anchored(slot) {
                anchored.push(slot);
            } else {
                anchored.push(
                    mv.next()
                        .expect("movable prompts fill every non-anchored slot"),
                );
            }
        }
        // Validate every dependency edge against the anchored order; if any is
        // violated, the blocker outranks the pin → use the plain dependency topo.
        let mut pos = vec![0usize; n];
        for (p, &i) in anchored.iter().enumerate() {
            pos[i] = p;
        }
        let deps_ok = (0..n).all(|i| {
            prereq[i].iter().all(|&j| {
                pos[j] < pos[i]
                    || entry_is_in_progress(&prompts[i])
                    || entry_is_in_progress(&prompts[j])
            })
        });
        if deps_ok { anchored } else { plain_order() }
    };

    if order.iter().enumerate().all(|(slot, &i)| slot == i) {
        return None;
    }
    let mut out = entries.to_vec();
    for (slot, &pos) in positions.iter().enumerate() {
        out[pos] = prompts[order[slot]].clone();
    }
    Some(out)
}

pub(crate) fn parse_completed_inline(text: &str) -> Option<&str> {
    parse_completed_inline_with_note(text).map(|(inner, _)| inner)
}

/// [`parse_completed_inline`] plus the struck row's outside-the-wrapper note
/// (`~~text~~ — auto-struck: <note>`), returned without the separator
/// (`#strucknotekeep`). The `~~~~text~~ — auto-struck: note~~` restrike
/// artifact yields the inner note, so render heals the row to the canonical
/// shape without losing it.
pub(crate) fn parse_completed_inline_with_note(text: &str) -> Option<(&str, Option<&str>)> {
    let trimmed = text.trim();
    let (inner, outer_note) = parse_completed_inline_once(trimmed)?;
    let (inner, note) = match parse_completed_inline_once(inner) {
        Some((inner, inner_note)) => (inner, outer_note.or(inner_note)),
        None => (inner, outer_note),
    };
    let inner = inner.trim();
    (!inner.is_empty()).then_some((inner, note))
}

fn parse_completed_inline_once(trimmed: &str) -> Option<(&str, Option<&str>)> {
    if let Some(inner) = trimmed
        .strip_prefix("~~")
        .and_then(|s| s.strip_suffix("~~"))
    {
        let inner = inner.trim();
        return (!inner.is_empty()).then_some((inner, None));
    }
    if let Some(inner) = trimmed.strip_prefix('~').and_then(|s| s.strip_suffix('~')) {
        let inner = inner.trim();
        return (!inner.is_empty()).then_some((inner, None));
    }
    let rest = trimmed.strip_prefix("~~")?;
    let needle = format!(
        "~~{}",
        agent_doc_markdown_ast::overlay::STRUCK_ANNOTATION_SEPARATOR
    );
    let close = rest.find(&needle)?;
    let inner = rest[..close].trim();
    let note = rest[close + needle.len()..].trim_end();
    (!inner.is_empty()).then_some((inner, (!note.trim().is_empty()).then_some(note)))
}

fn is_start_fence(line: &str) -> bool {
    line == "--- start" || line.starts_with("--- start ") || line == "~~~start"
}

fn parse_start_datetime(line: &str) -> Option<String> {
    if line == "--- start" || line == "~~~start" {
        return None;
    }
    let rest = line.strip_prefix("--- start ")?;
    let rest = rest.strip_prefix("at ").unwrap_or(rest);
    let trimmed = rest.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn is_stop_fence(line: &str) -> bool {
    line == "--- stop" || line == "~~~stop"
}

fn is_prompt_fence_open(line: &str) -> bool {
    line == "~~~prompt"
}

fn is_completed_fence_open(line: &str) -> bool {
    line == "~~~done"
}

fn fence_closer(_open: &str) -> &'static str {
    "~~~"
}

fn is_bare_fence_open(line: &str) -> bool {
    line == "---" && !line.starts_with("--- ")
}

pub fn has_auto_attr(attrs: &std::collections::HashMap<String, String>) -> bool {
    attrs.contains_key("auto")
}

/// Detect a marker-side queue control (`start`/`go`/`stop`) on the
/// `<!-- agent:queue ... -->` opening tag (`#queue-state-unify`). These are the
/// marker spelling of the canonical `queue:` frontmatter control; preflight
/// migrates a present control into frontmatter and strips it from the tag, so
/// activation then flows through the normal persisted/frontmatter path. `auto`
/// is handled separately via [`has_auto_attr`] as the legacy alias. `stop` wins
/// over `start`/`go` if both are (erroneously) present, on a repeating queue
/// too (`#heldloopstophook`).
pub fn marker_control(
    attrs: &std::collections::HashMap<String, String>,
) -> Option<agent_doc_frontmatter::frontmatter::QueueControl> {
    // `pause` is the operator's hold, and legacy `stop` is its spelling on
    // every queue (`#heldloopstophook`).
    if attrs.contains_key("pause") || crate::control_binding::legacy_marker_stop_holds(attrs) {
        return Some(agent_doc_frontmatter::frontmatter::QueueControl::Pause);
    }
    if attrs.contains_key("start") || attrs.contains_key("go") {
        return Some(agent_doc_frontmatter::frontmatter::QueueControl::Start);
    }
    None
}

/// Reconstruct an `<!-- agent:queue -->` opening tag without any marker-side
/// control token (`start` / `go` / `stop`). Mirrors [`strip_auto_from_tag`].
pub fn strip_control_from_tag(tag: &str) -> String {
    rewrite_queue_tag_attrs(tag, |token| {
        !matches!(token, "start" | "go" | "stop" | "pause")
    })
}

/// Reconstruct an `<!-- agent:queue -->` opening tag with exactly one optional
/// marker-side control token (`start` / `go`). `None` strips marker-side queue
/// control, which is the stopped marker spelling.
pub fn set_control_in_tag(tag: &str, control: Option<&str>) -> String {
    let tag = strip_control_from_tag(tag);
    let Some(control) = control
        .map(str::trim)
        .filter(|control| matches!(*control, "start" | "go"))
    else {
        return tag;
    };
    let Some(close_idx) = tag.find("-->") else {
        return tag;
    };
    let inner = tag[..close_idx].trim_start_matches("<!--").trim();
    let tail = &tag[close_idx + 3..];
    format!("<!-- {inner} {control} -->{tail}")
}

/// Normalize malformed boolean marker attributes on an `agent:queue` opening tag.
///
/// Bare queue flags (`priority`, `go`, `start`, `stop`, `auto`) must render as
/// tokens, not as `key=true`. Some editor/HTML serializers represent boolean
/// attrs that way, and one malformed form has also appeared as
/// `preset="#name"=true`. Normalize those spellings while preserving token order
/// and quoted preset values.
pub fn normalize_queue_tag_attrs(tag: &str) -> String {
    rewrite_queue_tag_attrs(tag, |_| true)
}

fn rewrite_queue_tag_attrs(tag: &str, keep: impl Fn(&str) -> bool) -> String {
    let Some((tokens, tail)) = agent_doc_element::element::normalized_queue_tag_tokens(tag) else {
        return tag.to_string();
    };
    // `#a2zx`: dedup repeated BOOLEAN flags while rebuilding.
    //
    // Normalization turns `key=true` into a bare `key`, but nothing collapsed a
    // flag that was already present, so any writer appending an existing flag
    // accumulated it permanently — the live document grew
    // `<!-- agent:queue priority preset="..." priority go -->` and
    // `<!-- agent:backlog priority priority queue -->`. A boolean flag is
    // idempotent by definition: a repeat carries no information, so keep the
    // first occurrence and drop later ones.
    //
    // Only bare flags are deduped. A repeated `key=value` may be a real
    // conflict (two different values), so those are left alone rather than
    // silently resolved to the first.
    let mut seen_flags = std::collections::HashSet::new();
    let tokens = tokens
        .into_iter()
        .filter(|token| {
            keep(queue_tag_token_key(token))
                && (token.contains('=') || seen_flags.insert(token.clone()))
        })
        .collect::<Vec<_>>();
    format!("<!-- {} -->{}", tokens.join(" "), tail)
}

fn queue_tag_token_key(token: &str) -> &str {
    token.split_once('=').map(|(key, _)| key).unwrap_or(token)
}

pub fn prompts(entries: &[QueueEntry]) -> Vec<&QueuePrompt> {
    executable_prompt_indexes(entries)
        .into_iter()
        .filter_map(|idx| match entries.get(idx) {
            Some(QueueEntry::Prompt(prompt)) => Some(prompt),
            _ => None,
        })
        .collect()
}

/// Whether the row at `idx` is a binary follow-up
/// (`Complete the remaining work for the parent item.` and its variants) whose
/// parent is a pull-request title comment (`%% <title> %% <!--
/// agent-doc:pr-title -->`). Older binaries claimed that comment, wrote a
/// response tree under it, and then synthesized this follow-up for the "open"
/// parent. The comment is not a prompt, so the follow-up names no work: it is
/// never executable and owes no closeout transition.
pub fn is_title_comment_debris(entries: &[QueueEntry], idx: usize) -> bool {
    let Some(QueueEntry::Prompt(prompt)) = entries.get(idx) else {
        return false;
    };
    if prompt.indent == 0 || !crate::waiting_packet::is_binary_follow_up(&prompt.text) {
        return false;
    }
    let own = prompt.indent;
    for earlier in entries[..idx].iter().rev() {
        let Some(indent) = entry_indent(earlier) else {
            continue;
        };
        if indent >= own {
            continue;
        }
        return match earlier {
            QueueEntry::Freeform(raw) => split_list_item(raw).is_some_and(|(_, _, content)| {
                agent_doc_element_queue::change_status::comment_is_title_marker(content.trim())
            }),
            _ => false,
        };
    }
    false
}

/// `#opdonereply` on a row the operator already closed with `~~done~~`.
fn prompt_carries_operator_done(prompt: &QueuePrompt) -> bool {
    let marker = crate::finished_duplicate::OPERATOR_DONE_MARKER;
    prompt
        .note
        .as_deref()
        .is_some_and(|note| note.contains(marker))
        || prompt.text.contains(marker)
}

/// A nested completion reply (`done`, `~~done~~`) directly under an
/// `[operator-verify]` row. It closes that row; it is not itself a head.
fn nested_operator_completion_reply(
    entries: &[QueueEntry],
    idx: usize,
    prompt: &QueuePrompt,
) -> bool {
    if prompt.indent == 0
        || prompt.multiline
        || !crate::finished_duplicate::is_completion_reply(&prompt.text)
    {
        return false;
    }
    let Some(own) = entries.get(idx).and_then(entry_indent) else {
        return false;
    };
    for earlier in entries[..idx].iter().rev() {
        if response_metadata_row_indent(earlier).is_some() {
            continue;
        }
        let Some(indent) = entry_indent(earlier) else {
            continue;
        };
        if indent >= own {
            continue;
        }
        let Some(parent) = prompt_of(earlier) else {
            return false;
        };
        return crate::queue_continuation::head_awaits_operator_inline(&parent.text);
    }
    false
}

/// Indexes of live executable rows, in queue order.
///
/// Group labels are omitted. The index stays valid in `entries`, so a nested
/// leaf can still see its parents (`#nestlistlineage`).
pub fn executable_prompt_indexes(entries: &[QueueEntry]) -> Vec<usize> {
    entries
        .iter()
        .enumerate()
        .filter_map(|(idx, entry)| match entry {
            // `#waitingselectboundary`: the binary-owned Waiting-on-you tree
            // mirrors open Todo state inside `agent:run`; it is not a second
            // authored work tree. Its completed Response/Summary/Action rows
            // and the operator's answer descendants are context/evidence, not
            // independent queue leaves. Once the operator supplies an answer,
            // the waiting ITEM is the one selectable identity. This keeps
            // claim, dispatch, steering and drainability on `[#todo-id]`
            // instead of inventing a nested `parent: metadata: answer` head.
            QueueEntry::Prompt(_)
                if waiting_item_origin_index(entries, idx).is_some_and(|origin| origin != idx)
                    || crate::waiting_packet::is_packet_row(entries, idx) =>
            {
                None
            }
            // `#waitingheadingpending`: the Waiting-on-you heading is the
            // tree's container, never a head, even with no item under it and
            // whatever marker a stale projection painted on it.
            QueueEntry::Prompt(prompt)
                if crate::waiting_packet::is_waiting_on_you_root_text(&prompt.text) =>
            {
                None
            }
            // `#waitingpacketowner`: while a row in the item's packet still
            // carries a worker attempt of its own (an older binary dispatched
            // a choice or a reply separately), that work must be reconciled
            // before the item is selected for another attempt.
            QueueEntry::Prompt(prompt)
                if waiting_item_has_operator_reply(entries, idx)
                    && !crate::waiting_packet::awaits_reconciliation(entries, idx)
                    && agent_doc_document::queue_projection::operator_action_ids(&prompt.text)
                        .is_empty() =>
            {
                Some(idx)
            }
            // A generated Waiting-on-you item is a selector, not work, until
            // an operator-authored response edge selects the durable parent.
            QueueEntry::Prompt(prompt)
                if prompt
                    .text
                    .contains(crate::queue_consume::WAITING_ON_YOU_ITEM_MARKER) =>
            {
                None
            }
            // A follow-up an older binary synthesized under
            // a pull-request title comment is not work. The comment was never
            // a prompt, so there is no parent item to complete.
            QueueEntry::Prompt(_) if is_title_comment_debris(entries, idx) => None,
            // `#reconcilerowverify`: the item is struck, so its generated
            // reconcile child names no work.
            QueueEntry::Prompt(_)
                if crate::follow_up_chain::reconciled_parent_closed(entries, idx) =>
            {
                None
            }
            // `#prtitleinert`: a title note that parsed as a prompt (the mark
            // sits in a continuation, or the row is a projected `%% %%` note)
            // is still not a head.
            QueueEntry::Prompt(prompt)
                if agent_doc_markdown_ast::overlay::is_ignored_list_comment(&prompt.text)
                    || prompt
                        .text
                        .contains(agent_doc_element_queue::change_status::PR_TITLE_MARK) =>
            {
                None
            }
            // `#opdonereply`: `done` under an `[operator-verify]` row is the
            // operator closing that row, not a head to dispatch.
            QueueEntry::Prompt(prompt)
                if nested_operator_completion_reply(entries, idx, prompt) =>
            {
                None
            }
            // `#queuenest` / `#f1s3`: leaf-only execution. A parent item is the
            // epic/group LABEL and is never executable, so it must not surface
            // as a runnable head. A row whose only children are comments is
            // not a group label, but it is not claimable either
            // (`#commentonlyoutbox`).
            QueueEntry::Prompt(_)
                if !entry_is_group_parent(entries, idx)
                    && !entry_has_nested_parked_comment(entries, idx)
                    && !entry_has_only_comment_children(entries, idx) =>
            {
                Some(idx)
            }
            _ => None,
        })
        .collect()
}

/// Nearest binary-owned Waiting-on-you item that owns `idx`, including itself.
fn waiting_item_origin_index(entries: &[QueueEntry], idx: usize) -> Option<usize> {
    let own_indent = entries.get(idx).and_then(entry_indent)?;
    for (candidate, entry) in entries[..=idx].iter().enumerate().rev() {
        let Some(indent) = entry_indent(entry) else {
            continue;
        };
        if candidate != idx && indent >= own_indent {
            continue;
        }
        if prompt_of(entry).is_some_and(|prompt| {
            prompt
                .text
                .contains(crate::queue_consume::WAITING_ON_YOU_ITEM_MARKER)
        }) {
            return Some(candidate);
        }
        if candidate != idx && indent == 0 {
            break;
        }
    }
    None
}

/// Whether a generated waiting item has live operator-authored decision text.
///
/// All binary metadata is marker-tagged. A live prompt in the item's descendant
/// range without that marker is therefore operator evidence.
///
/// `#waitingpacketowner`: only rows this item owns count. A nested waiting
/// item and its packet belong to that nested item; an offered choice, a bare
/// legacy follow-up row, or another attempt's row is not an answer. The item's
/// own attempt projected onto a child keeps it selected so its claim is live.
fn waiting_item_has_operator_reply(entries: &[QueueEntry], item_idx: usize) -> bool {
    let Some(QueueEntry::Prompt(item)) = entries.get(item_idx) else {
        return false;
    };
    if !item
        .text
        .contains(crate::queue_consume::WAITING_ON_YOU_ITEM_MARKER)
    {
        return false;
    }
    crate::waiting_packet::is_selected(entries, item_idx)
}

/// `#pipeprompt` ` |>`: whether the row at `idx` is a live hand-off row whose
/// own stage (stage 1) has not finished: it ends in ` |>`, is not struck and
/// does not carry the binary `✅`.
///
/// Such a row is a runnable leaf: its children are later stages, held until
/// it finishes ([`ordered_step_waits`]), never its group members.
pub fn entry_is_open_hand_off_head(entries: &[QueueEntry], idx: usize) -> bool {
    let Some(QueueEntry::Prompt(prompt)) = entries.get(idx) else {
        return false;
    };
    prompt_is_open_hand_off_head(prompt)
}

fn prompt_is_open_hand_off_head(prompt: &QueuePrompt) -> bool {
    let first = prompt.text.lines().next().unwrap_or("");
    first.contains("|>")
        && agent_doc_element_queue::pipe::ends_with_hand_off(first)
        && !agent_doc_element_queue::pipe::hand_off_stage_done(&strip_in_progress_marker(
            first.trim(),
        ))
}

/// Whether the row at `idx` is a ` |>` row whose stage 1 finished
/// (`✅ row |>`): a container of its open later stages.
pub fn entry_is_finished_hand_off_head(entries: &[QueueEntry], idx: usize) -> bool {
    matches!(
        entries.get(idx),
        Some(QueueEntry::Prompt(prompt))
            if agent_doc_element_queue::pipe::hand_off_stage_done(prompt.text.lines().next().unwrap_or(""))
    )
}

/// The entries after `idx`, in order, as the structural scans of the row at
/// `idx` read them.
///
/// For an open ` |>` row ([`entry_is_open_hand_off_head`]) its stage rows and
/// their subtrees are left out: they are later stages, not the row's
/// children, so the row stays a leaf. Its own response tree (generated rows
/// at its child depth) is kept. Every other row reads every later entry.
fn later_entries(entries: &[QueueEntry], idx: usize) -> impl Iterator<Item = &QueueEntry> {
    let head_indent = entry_is_open_hand_off_head(entries, idx)
        .then(|| entries.get(idx).and_then(entry_indent))
        .flatten();
    let mut stage_indent: Option<usize> = None;
    let mut past_subtree = false;
    entries.iter().skip(idx + 1).filter(move |entry| {
        let Some(own) = head_indent else {
            return true;
        };
        if past_subtree {
            return true;
        }
        match entry_indent(entry) {
            Some(indent) if indent <= own => {
                past_subtree = true;
                true
            }
            Some(indent) => {
                if stage_indent.is_some_and(|stage| indent > stage) {
                    return false;
                }
                if matches!(entry, QueueEntry::Prompt(_) | QueueEntry::Completed(_)) {
                    stage_indent = Some(indent);
                    false
                } else {
                    stage_indent = None;
                    true
                }
            }
            None => stage_indent.is_none(),
        }
    })
}

/// `true` when the entry at `idx` is a nesting PARENT — it has at least one
/// more-deeply-indented item beneath it before the list returns to its own depth
/// (`#queuenest` / `#f1s3`).
///
/// Parents are descriptive group labels, never executable units. Scanning
/// forward from the entry is what makes this positional rather than a property
/// of the prompt itself: the same text is a leaf in a flat queue and a parent
/// once a child is indented under it.
///
/// A flat queue has every `indent == 0`, so no entry is ever a parent and this
/// is a no-op — the pre-nesting behaviour is preserved exactly.
pub fn entry_is_group_parent(entries: &[QueueEntry], idx: usize) -> bool {
    // Compatibility: an older caller may still pass a pre-folded in-memory
    // entry. Canonical document parsing never creates this shape; every list
    // row is separate and the indentation scan below decides parenthood.
    if let Some(QueueEntry::Prompt(prompt) | QueueEntry::Completed(prompt)) = entries.get(idx)
        && agent_doc_element_queue::subprompts::has_subprompts(&prompt.text)
    {
        return false;
    }
    let Some(own_indent) = entries.get(idx).and_then(entry_indent) else {
        return false;
    };
    for later in later_entries(entries, idx) {
        // A deeper list comment or reference row is annotation, not an
        // executable descendant. Keep scanning through it so a real child
        // below it still makes this prompt row a group parent. Comment-only
        // children do not: that row stays out of the claimable heads
        // (`entry_has_only_comment_children`). A reference-only child leaves
        // its prompt parent runnable. At this depth or shallower the row is a
        // sibling that heads its own rows, so it ends the subtree
        // (`#queuelineageparent`, `#commentsiblingclose`).
        if let Some((indent, _)) =
            list_comment_context_row(later).or_else(|| reference_context_row(later))
        {
            if indent > own_indent {
                continue;
            }
            return false;
        }
        // `#blockerfront`: a row that carries a `**Blocker:**` response stays
        // claimable after the ⛔ marker clears (resume, requeue). On every
        // other row, generated response metadata is still nested structure, so
        // an operator-gated origin stays inert. A real prompt under the
        // blocker response still makes that row a group.
        if let Some(indent) = response_metadata_row_indent(later) {
            if indent > own_indent {
                if subtree_has_blocker_response(entries, idx) {
                    continue;
                }
                return true;
            }
            return false;
        }
        match entry_indent(later) {
            // Deeper than us before we returned to our own depth: we are a parent.
            Some(indent) if indent > own_indent => return true,
            // Back to our depth or shallower: our subtree ended without a child.
            Some(_) => return false,
            // Non-item entries (fences, presets, freeform) neither open nor close
            // a subtree; keep scanning past them.
            None => continue,
        }
    }
    false
}

/// Whether a deeper prompt or completed row sits in this row's subtree.
///
/// Response metadata, response-detail copies, comments, and reference rows
/// are not work. A struck leaf whose only nested rows are generated response
/// blocks is not a structural parent, so its claim is released instead of
/// retained as context.
///
/// A struck reconcile child of a reported item is not work either
/// (`#reconcilerowverify`): it was a view of the item's own attempt, so the
/// item keeps its claim identity and stays the live row of that claim.
pub fn entry_has_work_descendant(entries: &[QueueEntry], idx: usize) -> bool {
    let Some(own_indent) = entries.get(idx).and_then(entry_indent) else {
        return false;
    };
    for later in later_entries(entries, idx) {
        if let Some(indent) = response_metadata_row_indent(later)
            .or_else(|| generated_response_structure_indent(later))
        {
            if indent <= own_indent {
                return false;
            }
            continue;
        }
        if let Some((indent, _)) =
            list_comment_context_row(later).or_else(|| reference_context_row(later))
        {
            if indent <= own_indent {
                return false;
            }
            continue;
        }
        match entry_indent(later) {
            Some(indent)
                if indent > own_indent
                    && matches!(
                        later,
                        QueueEntry::Completed(child)
                            if crate::follow_up_chain::is_reconcile_view(child)
                    ) =>
            {
                continue;
            }
            Some(indent) if indent > own_indent => return true,
            Some(_) => return false,
            None => continue,
        }
    }
    false
}

/// Indent of a generated response-structure row, including a detail bullet
/// copied from a hand-back (`<!-- agent-doc:response-detail -->`).
fn generated_response_structure_indent(entry: &QueueEntry) -> Option<usize> {
    let (indent, content) = match entry {
        QueueEntry::Freeform(raw) => {
            let (indent, _, content) = split_list_item(raw)?;
            (indent, content)
        }
        QueueEntry::Prompt(prompt) | QueueEntry::Completed(prompt) => {
            (prompt.indent, prompt.text.as_str())
        }
        _ => return None,
    };
    agent_doc_markdown_ast::overlay::is_generated_response_structure_row(content.trim())
        .then_some(indent)
}

/// Whether a row has a deeper list-comment annotation in its tree.
///
/// Comment-only children keep the row out of the claimable heads
/// (`entry_has_only_comment_children`) without making it a context group, so
/// settlement does not strike it or synthesize a follow-up. The reserved
/// `%% parked %%` child is handled separately by
/// `entry_has_nested_parked_comment`. Comments still carry operator context
/// that a heuristic completion matcher cannot prove resolved. Callers that
/// perform semantic auto-strike use this predicate to fail closed.
pub fn entry_has_nested_list_comment(entries: &[QueueEntry], idx: usize) -> bool {
    let Some(own_indent) = entries.get(idx).and_then(entry_indent) else {
        return false;
    };
    for later in entries.iter().skip(idx + 1) {
        match later {
            QueueEntry::Prompt(prompt) | QueueEntry::Completed(prompt) => {
                if prompt.indent <= own_indent {
                    return false;
                }
            }
            QueueEntry::Freeform(raw) => {
                for line in raw.lines() {
                    // `#blanksubitem`: a blank subitem is a comment leaf.
                    if agent_doc_element_queue::subprompts::is_blank_subitem_line(line) {
                        if line.len() - line.trim_start_matches(' ').len() <= own_indent {
                            return false;
                        }
                        return true;
                    }
                    let Some((indent, _, rest)) = split_list_item(line) else {
                        continue;
                    };
                    if indent <= own_indent {
                        return false;
                    }
                    if agent_doc_markdown_ast::overlay::is_ignored_list_comment(rest) {
                        return true;
                    }
                }
            }
            _ => {}
        }
    }
    false
}

/// Whether a live row is explicitly held by a nested `%% parked %%` comment.
///
/// The exact `parked` sentinel holds the parent out of every executable-head
/// projection until the comment is removed, including when a real prompt child
/// is also present. Keeping this separate from `entry_is_group_parent` prevents
/// inert-group settlement from striking a deliberately parked row.
pub fn entry_has_nested_parked_comment(entries: &[QueueEntry], idx: usize) -> bool {
    let Some(own_indent) = entries.get(idx).and_then(entry_indent) else {
        return false;
    };
    for later in later_entries(entries, idx) {
        match later {
            QueueEntry::Prompt(prompt) | QueueEntry::Completed(prompt) => {
                if prompt.indent <= own_indent {
                    return false;
                }
            }
            QueueEntry::Freeform(raw) => {
                for line in raw.lines() {
                    let Some((indent, _, rest)) = split_list_item(line) else {
                        continue;
                    };
                    if indent <= own_indent {
                        return false;
                    }
                    if is_parked_list_comment(rest) {
                        return true;
                    }
                }
            }
            _ => {}
        }
    }
    false
}

/// Whether `idx` is a live prompt whose subtree records a blocker reason.
///
/// The reason stays under the row after resume and requeue. It is evidence,
/// not a nested work tree. A completed row and a choice-only response do not
/// qualify: those keep the ordinary group rule.
fn subtree_has_blocker_response(entries: &[QueueEntry], idx: usize) -> bool {
    let Some(QueueEntry::Prompt(prompt)) = entries.get(idx) else {
        return false;
    };
    let own_indent = prompt.indent;
    for later in later_entries(entries, idx) {
        if let Some(indent) = entry_indent(later)
            && indent <= own_indent
        {
            break;
        }
        if let QueueEntry::Freeform(raw) = later
            && raw.contains("**Blocker:**")
        {
            return true;
        }
    }
    false
}

fn is_parked_list_comment(content: &str) -> bool {
    let mut text = content.trim();
    for _ in 0..4 {
        let unstruck = agent_doc_element_queue::subprompts::unwrap_struck_parent(text).trim();
        let stripped = agent_doc_element_queue::strip_attempt_projection_prefix(unstruck).trim();
        if stripped.len() == text.len() {
            text = stripped;
            break;
        }
        text = stripped;
    }
    text.strip_prefix("%%")
        .and_then(|body| body.strip_suffix("%%"))
        .is_some_and(|body| body.trim() == "parked")
}

/// Whether `idx` has at least one descendant and every descendant is a list
/// comment (`#commentonlyoutbox`).
///
/// The comments are notes, not work. The row stays in the document and is not
/// settled as a context group, but it is not a claimable head and it does not
/// take the pending outbox marker. A nested `%% parked %%` comment is also a
/// hold: the row stays unclaimable through `entry_has_nested_parked_comment`,
/// while claim projection may still paint `📥` so a stale running glyph
/// clears. A real prompt child, any other non-comment descendant, or a row
/// with no children keeps the ordinary leaf and group rules.
pub fn entry_has_only_comment_children(entries: &[QueueEntry], idx: usize) -> bool {
    let Some(own_indent) = entries.get(idx).and_then(entry_indent) else {
        return false;
    };
    if !matches!(
        entries.get(idx),
        Some(QueueEntry::Prompt(_) | QueueEntry::Completed(_))
    ) {
        return false;
    }
    let mut saw_comment = false;
    for later in later_entries(entries, idx) {
        if let Some((indent, _)) = list_comment_context_row(later) {
            if indent <= own_indent {
                break;
            }
            saw_comment = true;
            continue;
        }
        match entry_indent(later) {
            Some(indent) if indent > own_indent => return false,
            Some(_) => break,
            None => {
                if freeform_has_deeper_content(later, own_indent) {
                    return false;
                }
            }
        }
    }
    saw_comment
}

/// A live `☑️`/`⚠️☑️` row whose generated response tree made it a context
/// parent (`#orphanreportedrow`).
///
/// `report-complete` keeps a worker's response tree under its row while the
/// response waits on the operator (`**State:** Waiting on operator input.`,
/// `**Choices:**` with a `**Request**: [#subagent-operator-request-…]` row).
/// That tree makes the row a group parent, so it is not an executable leaf and
/// leaf-addressed closeout (`queue consume --ack-id`/`--ack-text`) never saw it.
/// With no live prompt beneath it there is also nothing to dispatch: the row
/// is a finished report whose only remaining question belongs to the
/// operator, and once that request is answered the agent strikes the row.
/// A hand-back display with no operator request (`#reportedrowresponse`) is
/// not this origin: the row still owes integration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportedResponseOrigin {
    /// Reserved operator-request ids the row carries or its response tree
    /// offers (`**Request**: [#id]`), lowercased, first-seen order.
    pub request_ids: Vec<String>,
}

impl ReportedResponseOrigin {
    /// The request ids whose `agent:todo` action is still open.
    pub fn open_request_ids(
        &self,
        open_todo_ids: &std::collections::HashSet<String>,
    ) -> Vec<String> {
        self.request_ids
            .iter()
            .filter(|id| open_todo_ids.contains(*id))
            .cloned()
            .collect()
    }
}

/// [`ReportedResponseOrigin`] for the row at `idx`, or `None` when it is not
/// a reported context parent whose subtree holds no live prompt.
///
/// A live prompt under the row (an operator's `pick`, a follow-up, a worker
/// attempt on a choice) is work with its own close path, so such a row is not
/// an origin. Binary-owned Waiting-on-you items and their packets are not
/// origins either: they mirror open Todo state.
pub fn reported_response_origin(
    entries: &[QueueEntry],
    idx: usize,
) -> Option<ReportedResponseOrigin> {
    use agent_doc_document::queue_projection::{
        QueueLifecycleMarker, is_reserved_operator_action_id, lifecycle_marker,
        operator_request_annotation_ids,
    };
    let QueueEntry::Prompt(prompt) = entries.get(idx)? else {
        return None;
    };
    if !matches!(
        lifecycle_marker(&prompt.text),
        Some(QueueLifecycleMarker::Reported | QueueLifecycleMarker::LostReported)
    ) || prompt
        .text
        .contains(crate::queue_consume::WAITING_ON_YOU_ITEM_MARKER)
        || crate::waiting_packet::waiting_owner(entries, idx).is_some()
        || !entry_is_group_parent(entries, idx)
    {
        return None;
    }
    let own_indent = prompt.indent;
    let mut request_ids = operator_request_annotation_ids(&prompt.text);
    for later in later_entries(entries, idx) {
        match later {
            QueueEntry::Prompt(child) => {
                if child.indent <= own_indent {
                    break;
                }
                return None;
            }
            QueueEntry::Completed(child) => {
                if child.indent <= own_indent {
                    break;
                }
            }
            QueueEntry::Freeform(raw) => {
                let Some((indent, _, rest)) = raw.lines().next().and_then(split_list_item) else {
                    continue;
                };
                if indent <= own_indent {
                    break;
                }
                if let Some(id) = rest
                    .trim()
                    .strip_prefix("**Request**: [#")
                    .and_then(|tail| tail.split_once(']'))
                    .map(|(id, _)| id.trim().to_ascii_lowercase())
                    .filter(|id| is_reserved_operator_action_id(id))
                    && !request_ids.contains(&id)
                {
                    request_ids.push(id);
                }
            }
            _ => {}
        }
    }
    // `#reportedrowresponse`: the hand-back under a live `☑️` row is evidence.
    // It does not replace integration debt unless the tree offers a request.
    if request_ids.is_empty() && reported_display_tree_only(entries, idx) {
        return None;
    }
    Some(ReportedResponseOrigin { request_ids })
}

/// Whether every child of `idx` is generated response structure (or a list
/// comment). A struck descendant or any other row is nested work.
fn reported_display_tree_only(entries: &[QueueEntry], idx: usize) -> bool {
    let Some(own_indent) = entries.get(idx).and_then(entry_indent) else {
        return false;
    };
    let mut saw_response = false;
    for later in later_entries(entries, idx) {
        match later {
            QueueEntry::Prompt(child) | QueueEntry::Completed(child) => {
                if child.indent <= own_indent {
                    break;
                }
                return false;
            }
            QueueEntry::Freeform(raw) => {
                let Some((indent, _, rest)) = raw.lines().next().and_then(split_list_item) else {
                    continue;
                };
                if indent <= own_indent {
                    break;
                }
                let rest = rest.trim();
                // `#blanksubitem`: a blank subitem is a comment leaf.
                if rest.is_empty() {
                    continue;
                }
                if response_metadata_row_indent(later).is_some()
                    || agent_doc_markdown_ast::overlay::is_generated_response_structure_row(rest)
                    || agent_doc_markdown_ast::overlay::canonical_response_row(rest).is_some()
                    || rest.starts_with("**Closed by:**")
                {
                    saw_response = true;
                    continue;
                }
                if agent_doc_markdown_ast::overlay::is_ignored_list_comment(rest) {
                    continue;
                }
                return false;
            }
            _ => {}
        }
    }
    saw_response
}

/// `#parentstrike`: a live row that is a group parent only through closed
/// structure: struck rows, response trees, comments. No live prompt is under
/// it, so nothing under it is dispatchable work. An explicit agent
/// acknowledgement may strike it (it never becomes an executable leaf, and
/// dispatch never selects it). Binary-owned Waiting-on-you items, their
/// packets and the tree's heading are not such rows.
pub fn closed_subtree_parent(entries: &[QueueEntry], idx: usize) -> bool {
    let Some(QueueEntry::Prompt(prompt)) = entries.get(idx) else {
        return false;
    };
    if prompt
        .text
        .contains(crate::queue_consume::WAITING_ON_YOU_ITEM_MARKER)
        || crate::waiting_packet::is_waiting_on_you_root_text(&prompt.text)
        || crate::waiting_packet::waiting_owner(entries, idx).is_some()
        || crate::waiting_packet::is_packet_row(entries, idx)
        || !entry_is_group_parent(entries, idx)
    {
        return false;
    }
    let own_indent = prompt.indent;
    for later in later_entries(entries, idx) {
        match later {
            QueueEntry::Prompt(child) => {
                if child.indent <= own_indent {
                    break;
                }
                return false;
            }
            QueueEntry::Completed(child) => {
                if child.indent <= own_indent {
                    break;
                }
            }
            QueueEntry::Freeform(raw) => {
                let Some((indent, _, _)) = raw.lines().next().and_then(split_list_item) else {
                    continue;
                };
                if indent <= own_indent {
                    break;
                }
            }
            _ => {}
        }
    }
    true
}

/// A GitHub pull-request URL or a GitLab merge-request URL whose only
/// descendants are list comments (`#prurlcommentnote`).
///
/// The comments are notes. They are not completion of the request and
/// not a prompt to act on it, so the row is not executable, not admitted a
/// queue id, and not struck. A real prompt child, or a request URL with
/// no children, keeps the ordinary leaf and group rules. Production admission
/// and strike use [`comment_only_pull_request_at`]; claimability of every
/// comment-only row, including this one, is [`entry_has_only_comment_children`].
/// Tree status reads it as a navigation heading, not queued work.
pub fn entry_is_comment_only_pull_request(entries: &[QueueEntry], idx: usize) -> bool {
    let Some(text) = entries.get(idx).and_then(queue_entry_prompt_text) else {
        return false;
    };
    is_bare_pull_request_url(text) && entry_has_only_comment_children(entries, idx)
}

fn freeform_has_deeper_content(entry: &QueueEntry, own_indent: usize) -> bool {
    let QueueEntry::Freeform(raw) = entry else {
        return false;
    };
    raw.lines().any(|line| {
        let indent = line.len() - line.trim_start_matches(' ').len();
        indent > own_indent && !line.trim().is_empty()
    })
}

/// Source form of [`entry_is_comment_only_pull_request`] for callers that see
/// mutation nodes, which omit list comments and would otherwise treat the URL
/// as a leaf.
pub(crate) fn comment_only_pull_request_at(
    content: &str,
    item_start_byte: usize,
    work_text: &str,
) -> bool {
    if item_start_byte > content.len() || !is_bare_pull_request_url(work_text) {
        return false;
    }
    let line_end = content[item_start_byte..]
        .find('\n')
        .map_or(content.len(), |relative| item_start_byte + relative);
    let line = &content[item_start_byte..line_end];
    let own_indent = line.len() - line.trim_start_matches(' ').len();
    let after = content.get(line_end + 1..).unwrap_or("");
    following_lines_are_only_comments(after, own_indent)
}

fn following_lines_are_only_comments(after: &str, own_indent: usize) -> bool {
    let lines: Vec<&str> = after.lines().collect();
    let mut index = 0usize;
    let mut saw_comment = false;
    while index < lines.len() {
        let line = lines[index];
        if line.trim().is_empty() {
            index += 1;
            continue;
        }
        // `#blanksubitem`: a blank subitem is a comment leaf.
        if agent_doc_element_queue::subprompts::is_blank_subitem_line(line) {
            if line.len() - line.trim_start_matches(' ').len() <= own_indent {
                break;
            }
            saw_comment = true;
            index += 1;
            continue;
        }
        let Some((indent, _, rest)) = split_list_item(line) else {
            let indent = line.len() - line.trim_start_matches(' ').len();
            if indent > own_indent {
                return false;
            }
            break;
        };
        if indent <= own_indent {
            break;
        }
        if let Some(end) =
            agent_doc_markdown_ast::overlay::multiline_list_comment_end(&lines, index, indent)
        {
            saw_comment = true;
            index = end;
            continue;
        }
        if agent_doc_markdown_ast::overlay::is_ignored_list_comment(rest) {
            saw_comment = true;
            index += 1;
            continue;
        }
        return false;
    }
    saw_comment
}

pub(crate) fn is_bare_pull_request_url(text: &str) -> bool {
    let work = bare_heading_work(text);
    let work = work.trim();
    work.split_whitespace().count() == 1
        && (github_pull_request_url(work) || gitlab_merge_request_url(work))
}

/// `http(s)://<host>/<group>/…/-/merge_requests/<iid>` with no query or
/// fragment. The host is not github.com, the project prefix is non-empty,
/// and `<iid>` is the last segment and is not zero.
fn gitlab_merge_request_url(token: &str) -> bool {
    let token = token.strip_suffix('/').unwrap_or(token);
    if token.contains('?') || token.contains('#') {
        return false;
    }
    let Some(rest) = token
        .strip_prefix("https://")
        .or_else(|| token.strip_prefix("http://"))
    else {
        return false;
    };
    let Some((host, path)) = rest.split_once('/') else {
        return false;
    };
    let host = host.split('@').next_back().unwrap_or(host);
    let host = host.split(':').next().unwrap_or(host);
    let host = host.strip_prefix("www.").unwrap_or(host);
    if host.is_empty() || host.eq_ignore_ascii_case("github.com") {
        return false;
    }
    let segments: Vec<&str> = path
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();
    if segments.len() < 4 {
        return false;
    }
    let iid = segments[segments.len() - 1];
    let kind = segments[segments.len() - 2];
    let dash = segments[segments.len() - 3];
    if dash != "-" || kind != "merge_requests" {
        return false;
    }
    let Ok(number) = iid.parse::<u64>() else {
        return false;
    };
    number > 0
}

/// The GitHub pull request or issue a URL heading row names, normalized to
/// `https://github.com/<owner>/<repo>/<pull|issues>/<n>` with a lowercase
/// owner and repo (`#operatorshouldnneed`): the row's whole work text, after the `### `
/// heading, a strike wrapper, attempt projection and a generated `[#q-…]` id
/// are stripped, is that one URL. Anything else is `None`.
pub fn bare_github_artifact_url(text: &str) -> Option<String> {
    let work = bare_heading_work(text);
    let work = work.trim();
    if work.split_whitespace().count() != 1 {
        return None;
    }
    let token = work.strip_suffix('/').unwrap_or(work);
    let rest = token
        .strip_prefix("https://github.com/")
        .or_else(|| token.strip_prefix("http://github.com/"))
        .or_else(|| token.strip_prefix("https://www.github.com/"))
        .or_else(|| token.strip_prefix("http://www.github.com/"))?;
    let mut parts = rest.split('/');
    let (owner, repo, kind, number) = (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
    (parts.next().is_none()
        && matches!(kind, "pull" | "issues")
        && github_slug(owner)
        && github_slug(repo)
        && !number.is_empty()
        && number.bytes().all(|byte| byte.is_ascii_digit()))
    .then(|| {
        format!(
            "https://github.com/{}/{}/{kind}/{number}",
            owner.to_ascii_lowercase(),
            repo.to_ascii_lowercase()
        )
    })
}

/// The one pull-request heading above the row `item` names (`#mergedprgoal`).
///
/// A pipe stage that agent-doc nested under a finished `✅ … |>` row is only
/// the later preset (`#adversarial-pr`). The pull request is the heading
/// above it. Several ancestor pull requests, or none, is `None`.
pub fn sole_ancestor_pull_request_url(content: &str, item: &str) -> Option<String> {
    let components = agent_doc_element::element::parse(content).ok()?;
    let mut found = Vec::new();
    for component in components
        .iter()
        .filter(|component| matches!(component.name.as_str(), "queue" | "run" | "loop"))
    {
        let Ok(entries) = parse(component.content(content)) else {
            continue;
        };
        let Some(index) = (0..entries.len()).find(|&index| {
            matches!(entries[index], QueueEntry::Prompt(_))
                && row_matches_head_text(&entries, index, item)
        }) else {
            continue;
        };
        let Some(prompt) = prompt_of(&entries[index]) else {
            continue;
        };
        let mut indent = prompt.indent;
        let mut urls = Vec::new();
        for prior in (0..index).rev() {
            let Some(parent) = prompt_of(&entries[prior]) else {
                continue;
            };
            if parent.indent >= indent {
                continue;
            }
            indent = parent.indent;
            if let Some(url) = bare_github_artifact_url(&parent.text)
                && url.contains("/pull/")
            {
                urls.push(url);
            }
            if indent == 0 {
                break;
            }
        }
        match urls.len() {
            1 => found.push(urls.remove(0)),
            0 => {}
            _ => return None,
        }
    }
    (found.len() == 1).then(|| found.remove(0))
}

/// A heading row's work text with its presentation wrappers removed.
fn bare_heading_work(text: &str) -> String {
    let mut work = text.trim().to_string();
    for _ in 0..4 {
        let trimmed = work.trim();
        let without_heading = strip_top_level_queue_heading(trimmed).trim();
        let unstruck = unwrap_nest_strike(without_heading).trim();
        let without_projection =
            agent_doc_element_queue::strip_attempt_projection_prefix(unstruck).trim();
        let next =
            agent_doc_element_queue::strip_generated_queue_prompt_id_annotation(without_projection);
        let next = next.trim().to_string();
        if next == work {
            break;
        }
        work = next;
    }
    work
}

fn github_pull_request_url(token: &str) -> bool {
    let token = token.strip_suffix('/').unwrap_or(token);
    let rest = token
        .strip_prefix("https://github.com/")
        .or_else(|| token.strip_prefix("http://github.com/"))
        .or_else(|| token.strip_prefix("https://www.github.com/"))
        .or_else(|| token.strip_prefix("http://www.github.com/"));
    let Some(rest) = rest else {
        return false;
    };
    let mut parts = rest.split('/');
    let (Some(owner), Some(repo), Some(kind), Some(number)) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    parts.next().is_none()
        && kind == "pull"
        && github_slug(owner)
        && github_slug(repo)
        && !number.is_empty()
        && number.bytes().all(|byte| byte.is_ascii_digit())
}

fn github_slug(part: &str) -> bool {
    let mut chars = part.chars();
    chars.next().is_some_and(|ch| ch.is_ascii_alphanumeric())
        && part
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
        && !part.ends_with('.')
        && !part.contains("..")
}

/// Work text of a queue row for nest-vector display and identity compare.
///
/// Projection (`📥`, pins, owner annotations) and a `~~strike~~` wrapper are
/// not part of the row. A `do [#id]` leaf stays `do [#id]`; only an ancestor
/// collapses to `#id`.
fn nest_row_work_text(text: &str) -> String {
    // A pure function of the row text, asked for the same rows once per other
    // row and once per dispatched item (`#incrementalreconcile`): memoized per
    // thread for row-sized texts.
    const MAX_TEXT: usize = 4096;
    const MAX_ENTRIES: usize = 16384;
    thread_local! {
        static MEMO: std::cell::RefCell<std::collections::HashMap<Box<str>, String>> =
            std::cell::RefCell::new(std::collections::HashMap::new());
    }
    if text.len() > MAX_TEXT {
        return nest_row_work_text_uncached(text);
    }
    if let Some(hit) = MEMO.with(|memo| memo.borrow().get(text).cloned()) {
        return hit;
    }
    let work = nest_row_work_text_uncached(text);
    MEMO.with(|memo| {
        let mut memo = memo.borrow_mut();
        if memo.len() >= MAX_ENTRIES {
            memo.clear();
        }
        memo.insert(text.into(), work.clone());
    });
    work
}

fn nest_row_work_text_uncached(text: &str) -> String {
    let unstruck = unwrap_nest_strike(text.trim());
    let projected = agent_doc_element_queue::strip_attempt_projection_prefix(unstruck);
    // `#pipeprompt` ` |>`: a finished stage 1's `✅` is bookkeeping.
    let projected =
        agent_doc_element_queue::pipe::strip_hand_off_done_glyph(projected).unwrap_or(projected);
    strip_queue_effect_annotation(&strip_priority_markers(unwrap_nest_strike(
        projected.trim(),
    )))
}

fn unwrap_nest_strike(text: &str) -> &str {
    let trimmed = text.trim();
    if let Some(inner) = trimmed
        .strip_prefix("~~")
        .and_then(|rest| rest.strip_suffix("~~"))
    {
        let inner = inner.trim();
        if !inner.is_empty() {
            return inner;
        }
    }
    trimmed
}

fn same_prompt(left: &str, right: &str) -> bool {
    let left = nest_row_work_text(left);
    let right = nest_row_work_text(right);
    !left.is_empty() && left == right
}

/// Work after a leading checklist box, when `line` is one.
///
/// `[ ] [#alpha] title` and `[/release] [#alpha] title` yield the text after
/// the box so an id-backed ancestor can collapse to `#id`. Anything else is
/// `None` and the row's own line stays the label.
fn checkbox_ancestor_work(line: &str) -> Option<&str> {
    let rest = line.trim_start();
    let after = if let Some(rest) = rest
        .strip_prefix("[ ]")
        .or_else(|| rest.strip_prefix("[x]"))
        .or_else(|| rest.strip_prefix("[X]"))
        .or_else(|| rest.strip_prefix("[/]"))
        .or_else(|| rest.strip_prefix("[~]"))
    {
        rest
    } else {
        let inner = rest.strip_prefix("[/")?;
        let close = inner.find(']')?;
        let gate = &inner[..close];
        if gate.is_empty()
            || !gate
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
        {
            return None;
        }
        &inner[close + 1..]
    };
    let after = after.trim_start();
    (!after.is_empty()).then_some(after)
}

/// Label of one ancestor row in a nest vector (`#nestvector`).
///
/// An id-backed row (`[#vscodecodersmoke]`, `do [#id]`, or the same id behind
/// a checklist box) contributes `#id`. A free-text row contributes its own
/// first line, not a lowercased key.
fn ancestor_label(prompt: &QueuePrompt) -> String {
    let work = nest_row_work_text(&prompt.text);
    let head = agent_doc_element_queue::subprompts::head_without_subprompts(&work);
    let first = head.lines().next().unwrap_or("").trim();
    let identity_line = checkbox_ancestor_work(first)
        .filter(|work| {
            matches!(
                agent_doc_element_queue::queue_head_identity(work),
                agent_doc_element_queue::QueueItemIdentity::Id(_)
            )
        })
        .unwrap_or(first);
    match agent_doc_element_queue::queue_head_identity(identity_line) {
        agent_doc_element_queue::QueueItemIdentity::Id(id) => format!("#{id}"),
        agent_doc_element_queue::QueueItemIdentity::FreeText(_) => first.to_string(),
    }
}

/// Status glyphs a generated Remaining entry carries; they change as the
/// entry's work progresses and are never part of its identity.
const RESPONSE_DETAIL_STATUS_GLYPHS: [&str; 3] = ["✅", "⏳", "🙋"];

/// The lineage label of a generated response-detail list row
/// (`- ⏳ agent: move ownership … <!-- agent-doc:response-detail -->`) that an
/// answer row sits directly under (`#parentscopedanswer`): its text without
/// the marker or status glyph, whitespace collapsed. `None` for any other row.
fn response_detail_parent_label(entry: &QueueEntry) -> Option<(usize, String)> {
    let QueueEntry::Freeform(raw) = entry else {
        return None;
    };
    if raw.lines().filter(|line| !line.trim().is_empty()).count() != 1 {
        return None;
    }
    let (indent, _, content) = split_list_item(raw.trim_end_matches(['\n', '\r']))?;
    let body = content
        .trim()
        .strip_suffix(agent_doc_markdown_ast::overlay::RESPONSE_DETAIL_MARKER)?
        .trim();
    let body = RESPONSE_DETAIL_STATUS_GLYPHS
        .iter()
        .find_map(|glyph| body.strip_prefix(glyph))
        .map_or(body, str::trim_start);
    if body.is_empty() || body.starts_with("**") {
        return None;
    }
    Some((
        indent,
        body.split_whitespace().collect::<Vec<_>>().join(" "),
    ))
}

fn prefix_nest_vector(ancestors: &str, item_text: &str) -> String {
    let trailing_newline = item_text.ends_with('\n');
    let body = item_text.trim_end_matches(['\n', '\r']);
    let mut lines = body.lines();
    let first = lines.next().unwrap_or("");
    let mut out = format!("{ancestors}: {first}");
    for line in lines {
        out.push('\n');
        out.push_str(line);
    }
    if trailing_newline {
        out.push('\n');
    }
    out
}

fn prompt_of(entry: &QueueEntry) -> Option<&QueuePrompt> {
    match entry {
        QueueEntry::Prompt(prompt) | QueueEntry::Completed(prompt) => Some(prompt),
        _ => None,
    }
}

/// Indentation of one binary-owned structured response row.
///
/// These rows shape the prompt-context packet, but they are metadata rather
/// than executable queue ancestry. In particular, their generated summary,
/// choice, and action prose must not become part of a descendant's claim key or
/// submitted task text.
fn response_metadata_row_indent(entry: &QueueEntry) -> Option<usize> {
    let QueueEntry::Freeform(raw) = entry else {
        return None;
    };
    let (indent, _, item_content) = split_list_item(raw)?;
    let content = item_content.trim();
    if matches!(content, "**Choices:**" | "**Next actions:**") || is_response_context_row(content) {
        return Some(indent);
    }
    if agent_doc_markdown_ast::overlay::canonical_response_row(content).is_some() {
        return Some(indent);
    }
    if content
        .strip_prefix("**Action:** ")
        .is_some_and(|action| !action.trim().is_empty())
    {
        return Some(indent);
    }
    let choice = content.strip_prefix("**")?;
    let (label, effect) = choice.split_once("**: ")?;
    (!label.trim().is_empty() && !effect.trim().is_empty()).then_some(indent)
}

/// A `re [#id]` reference row that supplies lineage (`#queuelineageparent`).
///
/// The parser keeps a reference row inert (`Freeform`) so it never runs, but
/// it is still a list item with depth. An operator types one as a reply
/// container (`- ### re [#decisionidstamp] response`) and nests answers
/// beneath it, so it must be the parent of those rows and must close the
/// preceding sibling's subtree. The label is the row text without its
/// navigation heading.
fn reference_context_row(entry: &QueueEntry) -> Option<(usize, String)> {
    let QueueEntry::Freeform(raw) = entry else {
        return None;
    };
    if raw.contains('\n') {
        return None;
    }
    let (indent, _, item_content) = split_list_item(raw)?;
    let content = if indent == 0 {
        strip_top_level_queue_heading(item_content)
    } else {
        item_content
    };
    let content = content.trim();
    is_reference_directive(content).then(|| (indent, content.to_string()))
}

/// A complete list comment that can supply lineage to executable descendants.
///
/// The markdown overlay deliberately keeps these rows out of typed prompts.
/// Retaining their structural indent and a compact label here lets a child
/// below a comment execute independently without discarding the operator's
/// note. Comment-only children remain annotations on their runnable prompt
/// parent; [`entry_is_group_parent`] skips deeper comments when looking for
/// executable descendants, and a comment at the row's depth or shallower ends
/// its subtree.
fn list_comment_context_row(entry: &QueueEntry) -> Option<(usize, String)> {
    let QueueEntry::Freeform(raw) = entry else {
        return None;
    };
    // `#blanksubitem`: an indented empty marker (`  - `, or `  -` once an
    // editor strips the trailing space) is a comment leaf the operator left
    // for agent-doc to fill, not work.
    if !raw.contains('\n') && agent_doc_element_queue::subprompts::is_blank_subitem_line(raw) {
        return Some((raw.len() - raw.trim_start_matches(' ').len(), String::new()));
    }
    let (indent, _, item_content) = split_list_item(raw)?;
    let content = item_content.trim();
    if agent_doc_markdown_ast::overlay::is_ignored_list_comment(content) {
        if !content.contains('\n') {
            return Some((indent, content.to_string()));
        }
        let body = content
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && *line != "%%")
            .collect::<Vec<_>>()
            .join(" ");
        let label = if body.is_empty() {
            "%% … %%".to_string()
        } else {
            format!("%% {body} %%")
        };
        return Some((indent, label));
    }
    if content != "%%"
        || agent_doc_markdown_ast::overlay::multiline_list_comment_ranges(raw).is_empty()
    {
        return None;
    }

    let body = raw
        .lines()
        .skip(1)
        .map(str::trim)
        .filter(|line| !line.is_empty() && *line != "%%")
        .collect::<Vec<_>>()
        .join(" ");
    let label = if body.is_empty() {
        "%% … %%".to_string()
    } else {
        format!("%% {body} %%")
    };
    Some((indent, label))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum StructuredResponseContext {
    Container,
    Response {
        response_id: String,
        summary: String,
    },
    Choice {
        label: String,
        effect: String,
    },
    Action(String),
}

fn structured_response_context(entry: &QueueEntry) -> Option<(usize, StructuredResponseContext)> {
    let QueueEntry::Freeform(raw) = entry else {
        return None;
    };
    let (indent, _, item_content) = split_list_item(raw)?;
    let content = item_content.trim();
    if matches!(content, "**Choices:**" | "**Next actions:**") || is_response_context_row(content) {
        return Some((indent, StructuredResponseContext::Container));
    }
    if let Some(body) = content.strip_prefix("**Response ")
        && let Some((response_id, summary)) = body.split_once(":** ")
        && agent_doc_markdown_ast::exchange_tree::is_compact_response_id(response_id)
        && !summary.trim().is_empty()
    {
        return Some((
            indent,
            StructuredResponseContext::Response {
                response_id: response_id.to_string(),
                summary: summary.trim().to_string(),
            },
        ));
    }
    if let Some(action) = content.strip_prefix("**Action:** ")
        && !action.trim().is_empty()
    {
        return Some((
            indent,
            StructuredResponseContext::Action(action.trim().to_string()),
        ));
    }
    let choice = content.strip_prefix("**")?;
    let (label, effect) = choice.split_once("**: ")?;
    (!label.trim().is_empty() && !effect.trim().is_empty()).then(|| {
        (
            indent,
            StructuredResponseContext::Choice {
                label: label.trim().to_string(),
                effect: effect
                    .replace(crate::operator_request_packet::RECOMMENDED_CHOICE_MARK, "")
                    .trim()
                    .to_string(),
            },
        )
    })
}

/// `#recommendationinrow`, `#choicecontextinrow`: the row is response context.
/// A reason or context fact that happens to contain `**: ` must not read as an
/// offered choice.
fn is_response_context_row(content: &str) -> bool {
    [
        crate::operator_request_packet::RECOMMENDATION_ROW_LABEL,
        crate::operator_request_packet::CONTEXT_ROW_LABEL,
    ]
    .into_iter()
    .filter_map(|label| content.strip_prefix(label))
    .any(|value| !value.trim().is_empty())
}

/// Bounded ancestry for the executable prompt at `index`.
///
/// Only the strict structural ancestor chain is inspected. Prior siblings and
/// cousins are deliberately invisible even when they contain response rows.
pub fn prompt_context_packet_at(
    entries: &[QueueEntry],
    index: usize,
) -> Option<agent_doc_prompt_context::lineage::PromptContextPacket> {
    use agent_doc_prompt_context::lineage::{
        ClaimLineage, PromptContextPacket, PromptOrigin, PromptProducer, PromptProducerKind,
        PromptSelection, PromptSelectionKind, ResponseLineage,
    };

    let leaf = match entries.get(index)? {
        QueueEntry::Prompt(prompt) => prompt,
        _ => return None,
    };
    let mut chain = vec![index];
    let mut depth = leaf.indent;
    for (candidate_index, entry) in entries[..index].iter().enumerate().rev() {
        let Some(indent) = entry_indent(entry) else {
            continue;
        };
        if indent < depth {
            chain.push(candidate_index);
            depth = indent;
            if depth == 0 {
                break;
            }
        }
    }
    chain.reverse();

    let origin_index = if entries
        .get(index)
        .and_then(prompt_of)
        .is_some_and(|prompt| {
            prompt
                .text
                .contains(crate::queue_consume::WAITING_ON_YOU_ITEM_MARKER)
        }) {
        // The binary Waiting-on-you root is presentation, not the durable work
        // node that owns the operator's response edges.
        index
    } else {
        chain
            .iter()
            .copied()
            .find(|candidate| prompt_of(&entries[*candidate]).is_some())
            .unwrap_or(index)
    };
    let origin_prompt = prompt_of(&entries[origin_index])?;
    let origin_text = nest_row_work_text(&origin_prompt.text);
    let origin_head = origin_text.lines().next().unwrap_or("").trim();
    let item_id = match agent_doc_element_queue::queue_head_identity(origin_head) {
        agent_doc_element_queue::QueueItemIdentity::Id(id) => Some(id),
        agent_doc_element_queue::QueueItemIdentity::FreeText(_) => None,
    };

    let mut response = None;
    let mut selection = None;
    let mut decision_evidence = Vec::new();
    for candidate in chain.iter().copied() {
        match structured_response_context(&entries[candidate]).map(|(_, context)| context) {
            Some(StructuredResponseContext::Response {
                response_id,
                summary,
            }) => {
                response = Some(ResponseLineage {
                    response_id: Some(response_id),
                    summary,
                });
            }
            Some(StructuredResponseContext::Choice { label, effect }) => {
                selection = Some(PromptSelection {
                    kind: PromptSelectionKind::Choice,
                    label: Some(label),
                    text: effect,
                });
            }
            Some(StructuredResponseContext::Action(action)) => {
                selection = Some(PromptSelection {
                    kind: PromptSelectionKind::Action,
                    label: None,
                    text: action,
                });
            }
            Some(StructuredResponseContext::Container) | None => {}
        }
        if candidate != origin_index
            && let Some(prompt) = prompt_of(&entries[candidate])
            && !prompt
                .text
                .contains(crate::queue_consume::WAITING_ON_YOU_ROOT_MARKER)
        {
            let evidence = nest_row_work_text(&prompt.text);
            if !evidence.trim().is_empty() {
                decision_evidence.push(evidence);
            }
        }
    }

    // Waiting-on-you answer rows are response edges attached to the durable
    // Todo/action node, never work nodes of their own. The parent is the
    // selectable identity, so attach its live descendants as bounded decision
    // evidence instead of manufacturing a nested executable lineage.
    if waiting_item_has_operator_reply(entries, index) {
        for member in crate::waiting_packet::packet_member_indexes(entries, index) {
            let entry = &entries[member];
            // An answer typed beneath generated metadata parses inert; it is
            // still the operator's decision evidence for this item.
            if let QueueEntry::Freeform(_) = entry
                && let Some(answer) = crate::waiting_packet::operator_freeform_text(entries, member)
            {
                let answer = answer.to_string();
                if !decision_evidence.contains(&answer) {
                    decision_evidence.push(answer);
                }
                continue;
            }
            let Some(prompt) = prompt_of(entry) else {
                continue;
            };
            if crate::waiting_packet::is_agent_doc_reply_entry(entries, member) {
                continue;
            }
            let evidence = nest_row_work_text(&prompt.text);
            if !evidence.trim().is_empty() && !decision_evidence.contains(&evidence) {
                decision_evidence.push(evidence);
            }
        }
    }

    // `#nestedreplyfollowup`: a top-level row moved out of a response tree
    // keeps that response as its context; the link row left in its place
    // names the row.
    if response.is_none()
        && leaf.indent == 0
        && let Some((response_id, summary)) =
            crate::nested_reply_followup::linked_response_context(entries, &leaf.text)
    {
        response = Some(ResponseLineage {
            response_id: Some(response_id),
            summary,
        });
    }

    let (claim_owner, claim_generation) = projected_claim(&leaf.text)
        .or_else(|| projected_claim(&origin_prompt.text))
        .map(|(owner, generation)| (Some(owner), Some(generation)))
        .unwrap_or_default();
    let response_child = response.is_some()
        || selection.is_some()
        || waiting_item_has_operator_reply(entries, index);
    let producer = if response_child {
        PromptProducer {
            kind: PromptProducerKind::Operator,
            identity: Some("operator".to_string()),
        }
    } else if claim_owner.is_some() {
        PromptProducer {
            kind: PromptProducerKind::SubagentReturn,
            identity: claim_owner.clone(),
        }
    } else {
        PromptProducer {
            kind: PromptProducerKind::Queue,
            identity: item_id.clone(),
        }
    };
    Some(
        PromptContextPacket {
            origin: PromptOrigin {
                item_id,
                item_text: origin_text,
            },
            response,
            selection,
            decision_evidence,
            producer,
            claim: claim_generation.map(|generation| ClaimLineage {
                generation: Some(generation),
                worker: None,
            }),
            ..PromptContextPacket::default()
        }
        .bounded(),
    )
}

fn projected_claim(text: &str) -> Option<(String, u64)> {
    let claim = agent_doc_document::queue_projection::owner_projection(text)?;
    claim
        .owner
        .starts_with("subagent:")
        .then_some((claim.owner, claim.generation))
}

/// Index of the first prompt or completed row whose work text is `prompt_text`.
pub fn prompt_index_for_text(entries: &[QueueEntry], prompt_text: &str) -> Option<usize> {
    entries.iter().position(|entry| {
        prompt_of(entry).is_some_and(|prompt| same_prompt(&prompt.text, prompt_text))
    })
}

/// Nest vector of the row at `index`, or `None` when that row is top-level.
///
/// Ancestors are the nearest strictly shallower rows, root first, joined with
/// `: `. `item_text` is the leaf body (its work text, not an id collapse), so
/// a struck child still echoes the operator's item. A multi-line leaf keeps
/// every line after the first unchanged.
pub fn nest_vector_at(entries: &[QueueEntry], index: usize, item_text: &str) -> Option<String> {
    nest_vector_at_with_work(entries, index, &nest_row_work_text(item_text))
}

/// Nest vector used by claim/receipt identity (`#queueeffectidentity`).
///
/// Structural queue comparisons intentionally erase `⟦effect:N⟧` through
/// [`nest_vector_at`]. A claim is a row effect, however, so its lineage must
/// retain that suffix or repeated nested commands collapse onto one attempt.
fn nest_vector_claim_at(entries: &[QueueEntry], index: usize, item_text: &str) -> Option<String> {
    let unstruck = unwrap_nest_strike(item_text.trim());
    let projected = agent_doc_element_queue::strip_attempt_projection_prefix(unstruck);
    let work = strip_priority_markers(unwrap_nest_strike(projected.trim()));
    nest_vector_at_with_work(entries, index, &work)
}

/// Nest vector for a parked-row resume (`#externalblockerhandback`).
///
/// [`lineage_claim_text`] drops ancestors of a tracked directive. The backlog
/// quote keeps the parent pull request, so a prompt or completed row matches
/// on this vector.
pub(crate) fn resume_nest_text(entries: &[QueueEntry], index: usize) -> Option<String> {
    let prompt = prompt_of(entries.get(index)?)?;
    if let Some(nested) = nest_vector_claim_at(entries, index, &prompt.text) {
        return Some(nested);
    }
    let work = nest_row_work_text(&prompt.text);
    (!work.trim().is_empty()).then_some(work)
}

fn nest_vector_at_with_work(entries: &[QueueEntry], index: usize, shown: &str) -> Option<String> {
    if shown.trim().is_empty() {
        return None;
    }
    let ancestors = nest_ancestor_path(entries, index)?;
    Some(prefix_nest_vector(&ancestors, shown))
}

/// Ancestor labels above the row at `index`, joined with `: ` (the default
/// context edge). `None` for a top-level row or a row with no labeled parent.
fn nest_ancestor_path(entries: &[QueueEntry], index: usize) -> Option<String> {
    nest_ancestor_path_with(entries, index, ancestor_label)
}

fn nest_ancestor_path_with(
    entries: &[QueueEntry],
    index: usize,
    label: impl Fn(&QueuePrompt) -> String,
) -> Option<String> {
    let own_indent = entries.get(index).and_then(entry_indent)?;
    if own_indent == 0 {
        return None;
    }
    let mut depth = own_indent;
    let mut labels = Vec::new();
    for earlier in entries[..index].iter().rev() {
        let detail_parent = response_detail_parent_label(earlier);
        let Some(indent) = entry_indent(earlier).or(detail_parent.as_ref().map(|(at, _)| *at))
        else {
            continue;
        };
        if indent < depth {
            if let Some((_, label)) =
                list_comment_context_row(earlier).or_else(|| reference_context_row(earlier))
            {
                labels.push(label);
                depth = indent;
                if depth == 0 {
                    break;
                }
                continue;
            }
            if let Some((_, label)) = detail_parent {
                // `#parentscopedanswer`: an answer row under a generated
                // response-detail row (a Remaining entry, an Action item) is
                // that entry's answer. Two `#justdoit` answers under two
                // entries of one tree are different rows; without the entry
                // in the vector they shared one claim key, one response id
                // and one ack-text target.
                labels.push(label);
                depth = indent;
                continue;
            }
            if response_metadata_row_indent(earlier).is_some() {
                // Generated response rows are transparent to executable
                // ancestry. Keep searching at the same depth for the nearest
                // real queue parent; structured context is carried separately
                // by `prompt_context_packet_at`.
                continue;
            }
            let Some(prompt) = prompt_of(earlier) else {
                continue;
            };
            labels.push(label(prompt));
            depth = indent;
            if depth == 0 {
                break;
            }
        }
    }
    if labels.is_empty() {
        return None;
    }
    labels.reverse();
    Some(labels.join(": "))
}

/// Nest vector of the row whose work text is `prompt_text`.
///
/// `None` for a top-level row, a compatibility-era folded entry, or text that
/// is not in `entries`. Completed rows match too: the echo is embedded after
/// the leaf is struck.
pub fn nest_vector_for_prompt_text(entries: &[QueueEntry], prompt_text: &str) -> Option<String> {
    let index = prompt_index_for_text(entries, prompt_text)?;
    nest_vector_at(entries, index, prompt_text)
}

/// A tracked directive keeps its id when it is nested (`#nestlistlineage`).
///
/// `do [#id]`, `[#id]`, and `do #id` (including behind an intent tag) name
/// tracked work. A bare `#tag` such as `#rebase` does not: under a parent it
/// is that parent's leaf, not a document-wide id.
fn row_is_tracked_directive(text: &str) -> bool {
    let work = nest_row_work_text(text);
    let head = agent_doc_element_queue::subprompts::head_without_subprompts(&work);
    let first = head.lines().next().unwrap_or("").trim();
    let stripped = agent_doc_element_queue::strip_intent_tags(first);
    let lower = stripped.to_ascii_lowercase();
    if let Some(topic) = lower.strip_prefix("do ") {
        let topic = topic.trim_start();
        return topic.starts_with("[#") || topic.starts_with('#');
    }
    if let Some(rest) = lower.strip_prefix("[#")
        && let Some((_, tail)) = rest.split_once(']')
    {
        return !tail.starts_with(':')
            && !agent_doc_element_queue::is_followup_reference_tail(tail);
    }
    false
}

/// Claim and dispatch key for the row at `index` (`#nestlistlineage`).
///
/// A nested executable leaf that is not a tracked directive keys as the nest
/// vector of its parent head (`head_without_subprompts`), so the same bare
/// `#tag` under different parents is different work. Folded sub-prompts stay
/// out of the key. A tracked directive, a group label, and a top-level row
/// keep the marker-stripped row text.
pub fn lineage_claim_text(entries: &[QueueEntry], index: usize) -> Option<String> {
    if index >= entries.len() {
        return None;
    }
    let derived = entries_derived(entries);
    if let Some(Some(hit)) = derived.borrow().lineages.get(index) {
        return hit.clone();
    }
    // Derived outside the borrow: a lineage reads other rows' identities.
    let lineage = lineage_claim_text_uncached(entries, index);
    if let Some(slot) = derived.borrow_mut().lineages.get_mut(index) {
        *slot = Some(lineage.clone());
    }
    lineage
}

fn lineage_claim_text_uncached(entries: &[QueueEntry], index: usize) -> Option<String> {
    let prompt = prompt_of(entries.get(index)?)?;
    let bare = strip_in_progress_marker(prompt.text.trim());
    // `#pipeprompt` ` |>`: a finished stage 1's `✅` is bookkeeping.
    let bare = match agent_doc_element_queue::pipe::strip_hand_off_done_glyph(&bare) {
        Some(work) => work.to_string(),
        None => bare,
    };
    if bare.trim().is_empty() {
        return None;
    }
    // A generated stable q-id is an occurrence annotation, not authored
    // tracked-work syntax. Classifying the full projected row after stripping
    // its leading intent tag can expose only the trailing `[#q-*]` and make a
    // nested leaf look tracked. That bypasses parent lineage and causes the
    // durable claim repair to restore a duplicate row under the same parent.
    let authored_for_directive_classification =
        agent_doc_element_queue::strip_generated_queue_prompt_id_annotation(&bare);
    // `#pipeprompt` ` |>`: a finished stage 1 becomes the container of its
    // stages, but it is still the work its worker ran; it keeps the leaf
    // identity it was claimed under.
    // `#childanswertree`: a response tree under a nested leaf makes that leaf
    // a group parent, but the response is not a new child prompt. Keep the
    // nest vector so the reported closeout still names the claimed row.
    let structural_parent = entry_is_group_parent(entries, index)
        && entry_has_work_descendant(entries, index)
        && !entry_is_finished_hand_off_head(entries, index);
    if structural_parent || row_is_tracked_directive(&authored_for_directive_classification) {
        return Some(bare);
    }
    // A generated q-id normally remains part of a leaf's durable identity. It
    // identifies the physical markdown node, however, when another nested row
    // projects the same canonical effect. Canonicalize only that alias set so
    // its rows share lifecycle without changing singleton nested-head policy.
    // Explicit effect ids remain in `canonical`, keeping intentional repeats
    // distinct.
    let is_projection_alias = generated_alias_is_shared(entries, index);
    let canonical = if is_projection_alias {
        agent_doc_element_queue::strip_queue_prompt_stable_id_annotation(&bare)
    } else {
        bare.clone()
    };
    let work = nest_row_work_text(&canonical);
    let head = agent_doc_element_queue::subprompts::head_without_subprompts(&work);
    let head = head.trim();
    if head.is_empty() {
        return Some(bare);
    }
    Some(nest_vector_claim_at(entries, index, &canonical).unwrap_or(canonical))
}

#[cfg(test)]
#[path = "reference_lineage_tests.rs"]
mod reference_lineage_tests;

#[cfg(test)]
#[path = "comment_sibling_tests.rs"]
mod comment_sibling_tests;

#[cfg(test)]
#[path = "pipe_prompt_tests.rs"]
mod pipe_prompt_tests;

#[cfg(test)]
mod unique_child_vector_regression_tests {
    use super::*;

    #[test]
    fn reported_equal_child_keeps_its_parent_vector_identity() {
        let entries = parse(concat!(
            "- https://github.com/haiven-dev/haiven-api/pull/822\n",
            "  - 📥 #adversarial-pr\n",
            "- https://github.com/haiven-dev/haiven-api/pull/823\n",
            "  - ☑️ [#subagent:adversarial-pr-823#1] #adversarial-pr\n",
        ))
        .unwrap();
        assert_eq!(
            lineage_claim_text(&entries, 3).as_deref(),
            Some("https://github.com/haiven-dev/haiven-api/pull/823: #adversarial-pr")
        );

        let projected = parse(concat!(
            "- ### https://github.com/haiven-dev/haiven-api/pull/822\n",
            "  - 📥 #adversarial-pr ⟦effect:1⟧ [#q-111111111111]\n",
            "- ### https://github.com/haiven-dev/haiven-api/pull/823\n",
            "  - ☑️ [#subagent:adversarial-pr-823#1] #adversarial-pr ⟦effect:2⟧ [#q-222222222222]\n",
        ))
        .unwrap();
        assert!(!entry_is_group_parent(&projected, 3));
        let projected_prompt = prompt_of(&projected[3]).unwrap();
        let projected_bare = strip_in_progress_marker(projected_prompt.text.trim());
        let projected_without_effect = strip_queue_effect_annotation(&projected_bare);
        let projected_canonical =
            agent_doc_element_queue::strip_generated_queue_prompt_id_annotation(
                &projected_without_effect,
            );
        assert_eq!(
            nest_vector_claim_at(&projected, 3, &projected_canonical).as_deref(),
            Some("https://github.com/haiven-dev/haiven-api/pull/823: #adversarial-pr")
        );
        assert_eq!(
            lineage_claim_text(&projected, 3).as_deref(),
            Some(
                "https://github.com/haiven-dev/haiven-api/pull/823: #adversarial-pr ⟦effect:2⟧ [#q-222222222222]"
            )
        );
    }

    #[test]
    fn mergedprgoal_a_nested_adversarial_stage_uses_the_pull_request_heading() {
        let content = concat!(
            "<!-- agent:run id=haiven-docs-prs subagents -->\n",
            "- ### https://github.com/haiven-dev/haiven-docs/pull/102\n",
            "  - ✅ #address |>\n",
            "    - #adversarial-pr\n",
            "<!-- /agent:run -->\n",
        );
        assert_eq!(
            sole_ancestor_pull_request_url(content, "#adversarial-pr").as_deref(),
            Some("https://github.com/haiven-dev/haiven-docs/pull/102")
        );
    }
}

/// Whether `entry` is still inside a subtree rooted at `parent_indent`.
///
/// Every deeper list row counts, including `%%` comments and generated
/// response lines. A non-list entry closes the subtree.
fn list_row_remains_in_subtree(entry: &QueueEntry, parent_indent: usize) -> bool {
    list_row_indent(entry).is_some_and(|indent| indent > parent_indent)
}

fn list_row_indent(entry: &QueueEntry) -> Option<usize> {
    if let Some(prompt) = prompt_of(entry) {
        return Some(prompt.indent);
    }
    let QueueEntry::Freeform(raw) = entry else {
        return None;
    };
    for line in raw.lines() {
        if line.trim().is_empty() {
            continue;
        }
        return split_list_item(line).map(|(indent, _, _)| indent);
    }
    None
}

/// A live prompt under `parent_index` is `claim_row` with more work appended
/// at a whitespace boundary, or with the cut inside a word (`off` / `offline`,
/// GH #465). Floors match a typed prefix: at least eight characters and an
/// internal space, so a short token cannot hide a missing sibling. The scan
/// stops at the parent's subtree, so the same sentence under another pull
/// stays a different row (`#dupesteer`). A live prompt that is `claim_row`
/// (or its continuation) behind leading `[#id]` tracked-work keys is the same
/// row re-keyed (`#syncreaddsclaimrow`); the floor does not apply to an exact
/// re-key.
fn parent_subtree_continues_claim_row(
    entries: &[QueueEntry],
    parent_index: usize,
    parent_indent: usize,
    claim_row: &str,
) -> bool {
    let previous = agent_doc_element_queue::strip_attempt_projection_prefix(claim_row.trim());
    if previous.is_empty() {
        return false;
    }
    // The floor guards only a typed-prefix continuation. A re-keyed row
    // carries the whole claim-time row, however short.
    let continuation_floor =
        previous.chars().count() >= 8 && previous.contains(char::is_whitespace);
    for entry in entries.iter().skip(parent_index + 1) {
        if !list_row_remains_in_subtree(entry, parent_indent) {
            break;
        }
        let QueueEntry::Prompt(prompt) = entry else {
            continue;
        };
        let current = agent_doc_element_queue::strip_attempt_projection_prefix(prompt.text.trim());
        let continues = |current: &str| {
            continuation_floor
                && current.strip_prefix(previous).is_some_and(|rest| {
                    !rest.is_empty()
                        && (rest.starts_with(char::is_whitespace)
                            || (previous
                                .chars()
                                .next_back()
                                .is_some_and(|before| before.is_alphanumeric())
                                && rest
                                    .chars()
                                    .next()
                                    .is_some_and(|after| after.is_alphanumeric())))
                })
        };
        if continues(current) {
            return true;
        }
        // `#syncreaddsclaimrow`: the operator re-keyed the row to tracked
        // work (`[#id] <row>`). The id changes its claim identity, but the
        // row is the same work, unchanged or steered.
        if let Some(rekeyed) = strip_leading_tracked_keys(current)
            && (rekeyed == previous || continues(rekeyed))
        {
            return true;
        }
    }
    false
}

/// `text` without its leading `[#id]` tracked-work keys, when it has any and
/// work remains after them. `[#a] [#b] work` and `[#a][#b] work` both give
/// `work`.
fn strip_leading_tracked_keys(text: &str) -> Option<&str> {
    let mut rest = text.trim_start();
    let mut stripped = false;
    while let Some(after_open) = rest.strip_prefix("[#") {
        let Some((id, after)) = after_open.split_once(']') else {
            break;
        };
        if id.is_empty()
            || !id
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | ':' | '.'))
        {
            break;
        }
        rest = after.trim_start();
        stripped = true;
    }
    (stripped && !rest.is_empty()).then_some(rest)
}

/// Restore one nested executable row from the durable claim that was created
/// while that row still existed (`#adnestedidenticalchildprojection`).
///
/// This is deliberately narrow: the claim must retain its exact authored row,
/// its nest-vector identity must be reproducible from that row, and exactly one
/// live parent in this queue body must match the vector's parent. The insertion
/// is text-local so unrelated Markdown and list-marker spelling stay byte-exact.
///
/// A steer of that row extends the same work at a whitespace boundary or
/// inside a word (`#dupesteer`, GH #465). When one live prompt in the parent's
/// subtree is that continuation, the claim-time spelling stays absent.
/// Restoring it would copy the previous state in as a second live row.
pub fn restore_missing_nested_claim_row(
    body: &str,
    claim: &crate::queue_claim::QueueClaim,
) -> Result<Option<String>> {
    let Some(row) = claim.claim_time_row.as_deref() else {
        return Ok(None);
    };
    let row = row.trim();
    if row.is_empty() || row.lines().count() != 1 {
        return Ok(None);
    }
    // A title note is not a prompt. Restoring the claim-time spelling would
    // put the same `[#q-…]` back, and the ensure below would fail the whole
    // projection once that note parses as a comment.
    if agent_doc_markdown_ast::overlay::is_ignored_list_comment(row) {
        return Ok(None);
    }
    let Some((parent_text, _)) = claim.item_text.rsplit_once(": ") else {
        return Ok(None);
    };
    let parent_text = parent_text.trim();
    if parent_text.is_empty()
        || crate::queue_claim::claim_identity(&format!("{parent_text}: {row}")) != claim.identity
    {
        return Ok(None);
    }

    let spans = parse_spans(body)?;
    let entries = spans
        .iter()
        .map(|(entry, _)| entry.clone())
        .collect::<Vec<_>>();
    if entries.iter().enumerate().any(|(index, entry)| {
        let Some(prompt) = prompt_of(entry) else {
            return false;
        };
        if crate::queue_claim::claim_identity_at(&entries, index).as_ref() == Some(&claim.identity)
        {
            return true;
        }
        // Preflight can assign a generated q-id after a nested row was claimed.
        // That annotation identifies the same physical row; it must not make
        // missing-row recovery append the claim-time spelling as a duplicate.
        let bare = strip_in_progress_marker(prompt.text.trim());
        // Effect and prompt-id annotations form one ordered projection. Strip
        // the effect first so its parser can recover the generated q-id, then
        // remove that q-id before comparing with the claim-time nest vector.
        let without_effect = strip_queue_effect_annotation(&bare);
        let canonical =
            agent_doc_element_queue::strip_generated_queue_prompt_id_annotation(&without_effect);
        if canonical == bare {
            return false;
        }
        let lineage = nest_vector_claim_at(&entries, index, &canonical).unwrap_or(canonical);
        crate::queue_claim::claim_identity(&lineage) == claim.identity
    }) {
        return Ok(None);
    }
    // `#parentscopedanswer`: a live row that carries this exact attempt's
    // owner annotation is the claimed row under edited text (the operator
    // changed `#justdoit1p` to `#justdoit`). Restoring the claim-time text
    // added a stray copy under the tree root and pinned the claim to it;
    // `follow_edits_in_view` carries the claim onto the edited row instead.
    if entries.iter().filter_map(prompt_of).any(|prompt| {
        agent_doc_document::queue_projection::owner_projection(&prompt.text)
            .is_some_and(|owner| owner.owner == claim.owner && owner.generation == claim.generation)
    }) {
        return Ok(None);
    }

    let parent_identity = crate::queue_claim::claim_identity(parent_text);
    let candidates = entries
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| {
            let QueueEntry::Prompt(prompt) = entry else {
                return None;
            };
            let lineage = lineage_claim_text(&entries, index)?;
            (crate::queue_claim::claim_identity(&lineage) == parent_identity)
                .then_some((index, prompt.indent))
        })
        .collect::<Vec<_>>();
    let [(parent_index, parent_indent)] = candidates.as_slice() else {
        return Ok(None);
    };
    if parent_subtree_continues_claim_row(&entries, *parent_index, *parent_indent, row) {
        return Ok(None);
    }
    // `#parentscopedanswer`: under a parent whose response lists entries an
    // operator answers under (Remaining, Action items), the missing row may
    // have been one of those answers (a claim keyed before the entry joined
    // the lineage). The restore can only append a direct child after the
    // tree, which would relocate that answer to the tree root.
    if (*parent_index + 1..entries.len())
        .take_while(|index| list_row_remains_in_subtree(&entries[*index], *parent_indent))
        .any(|index| response_detail_parent_label(&entries[index]).is_some())
    {
        return Ok(None);
    }

    // Freeform comment and response rows are not prompts. Treating the first
    // of them as the subtree end inserted the restored row ahead of operator
    // comments that were already the parent's first subitems.
    let insertion_index = (*parent_index + 1..entries.len())
        .find(|index| !list_row_remains_in_subtree(&entries[*index], *parent_indent))
        .unwrap_or(entries.len());
    let insertion_byte = spans
        .get(insertion_index)
        .map(|(_, range)| range.start)
        .unwrap_or(body.len());
    let mut insertion = String::new();
    if insertion_byte > 0 && !body[..insertion_byte].ends_with('\n') {
        insertion.push('\n');
    }
    insertion.push_str(&" ".repeat(*parent_indent + 2));
    insertion.push_str("- ");
    insertion.push_str(row);
    insertion.push('\n');

    let mut repaired = body.to_string();
    repaired.insert_str(insertion_byte, &insertion);
    let repaired_entries = parse(&repaired)?;
    anyhow::ensure!(
        repaired_entries.iter().enumerate().any(|(index, entry)| {
            matches!(entry, QueueEntry::Prompt(_) | QueueEntry::Completed(_))
                && crate::queue_claim::claim_identity_at(&repaired_entries, index).as_ref()
                    == Some(&claim.identity)
        }),
        "restored nested queue row did not reproduce its durable claim identity"
    );
    Ok(Some(repaired))
}

/// Whether row `index` is the live head named by `head_text`.
///
/// `head_text` may be the row's own work text or its nest-vector claim key.
pub fn row_matches_head_text(entries: &[QueueEntry], index: usize, head_text: &str) -> bool {
    let Some(prompt) = entries.get(index).and_then(prompt_of) else {
        return false;
    };
    if same_prompt(&prompt.text, head_text) {
        return true;
    }
    lineage_claim_text(entries, index).is_some_and(|lineage| same_prompt(&lineage, head_text))
}

/// Match a submitted head against either an executable leaf or a group parent used as context.
///
/// Group parents remain ineligible for execution, but their nested lineage can still identify the
/// queue block and render the prompt tree that accompanies a submitted leaf-only head.
pub fn row_matches_submitted_head_text(
    entries: &[QueueEntry],
    index: usize,
    head_text: &str,
) -> bool {
    if row_matches_head_text(entries, index, head_text) {
        return true;
    }
    let Some(prompt) = entries.get(index).and_then(prompt_of) else {
        return false;
    };
    let identity = strip_in_progress_marker(prompt.text.trim());
    // Submission/authorization treats the effect annotation as metadata;
    // durable claim identity remains exact in `lineage_claim_text`.
    nest_vector_at(entries, index, &identity).is_some_and(|lineage| {
        same_prompt(&lineage, head_text)
            // `#nestleafselect`: the submitted vector drops binary markers.
            || (lineage.contains("<!-- agent-doc:")
                && same_prompt(
                    &without_binary_markers(&lineage),
                    &without_binary_markers(head_text),
                ))
    })
}

/// `true` when `ancestor_idx` is on the nest chain above `leaf_idx`.
pub fn entry_is_ancestor_of(entries: &[QueueEntry], ancestor_idx: usize, leaf_idx: usize) -> bool {
    if ancestor_idx >= leaf_idx {
        return false;
    }
    let Some(ancestor_indent) = entries.get(ancestor_idx).and_then(entry_indent) else {
        return false;
    };
    let Some(leaf_indent) = entries.get(leaf_idx).and_then(entry_indent) else {
        return false;
    };
    if ancestor_indent >= leaf_indent {
        return false;
    }
    let mut depth = leaf_indent;
    for (idx, entry) in entries[..leaf_idx].iter().enumerate().rev() {
        let Some(indent) = entry_indent(entry) else {
            continue;
        };
        if indent < depth {
            if idx == ancestor_idx {
                return true;
            }
            if indent <= ancestor_indent {
                return false;
            }
            depth = indent;
        }
    }
    false
}

/// Work text submitted for the live executable row at `index` (`#nestsubmit`).
///
/// A nested leaf is its lineage ([`nest_vector_at`], `root parent: parent: item`)
/// plus the entire prompt tree of `entries`, rendered from the parsed AST.
/// A sibling branch is in that tree even though it is not on the lineage.
/// The tree is context for the leaf, not a second task. A top-level row is
/// the marker-stripped line, pins kept, with no tree. Group parents and
/// non-prompts return `None`. Slash commands are not special-cased here;
/// callers keep a slash head literal.
pub fn submitted_prompt_at(entries: &[QueueEntry], index: usize) -> Option<String> {
    submitted_prompt_at_with(entries, index, &|_| None)
}

fn submitted_prompt_at_with(
    entries: &[QueueEntry],
    index: usize,
    resolve_tracked: &impl Fn(&str) -> Option<String>,
) -> Option<String> {
    let prompt = match entries.get(index)? {
        QueueEntry::Prompt(prompt) if !entry_is_group_parent(entries, index) => prompt,
        _ => return None,
    };
    let identity = strip_in_progress_marker(prompt.text.trim());
    if identity.trim().is_empty() {
        return None;
    }
    if let Some(op) = edge_block_op(&identity) {
        return Some(submitted_edge_block(entries, index, &identity, op));
    }
    let pipeline = inline_pipe_submission_note(entries, index, &identity);
    let submitted = match nest_vector_at(entries, index, &identity) {
        Some(address) => {
            submitted_nested_prompt(entries, index, &identity, &address, resolve_tracked)
        }
        None => identity,
    };
    let submitted = match pipeline {
        Some(note) => format!("{submitted}\n{note}"),
        None => submitted,
    };
    Some(match hand_off_submission_note(entries, index) {
        Some(note) => format!("{submitted}\n{note}"),
        None => submitted,
    })
}

/// Line that follows a submitted inline pipe row (`#pipeprompt` inline form,
/// `- #review | #address`).
pub const INLINE_PIPE_PROMPT_HEADER: &str = "Inline pipe (`#pipeprompt`): this row is ONE task whose stages are its segments, split on ` | ` (and ` |> `), run in order; each stage takes the previous stage's result, and each segment's leading `#preset` is a directive of this row. Finish each stage before the next. Its pipeline:";

/// The inline-pipe note for the leaf at `index`: [`INLINE_PIPE_PROMPT_HEADER`]
/// and the row's pipeline after its ancestor lineage, when its first line is
/// an inline pipe row
/// ([`agent_doc_element_queue::pipe::inline_pipe_segments`]); else `None`.
/// A ` |> ` row reaches a worker only when an attempt held it before it
/// could be split into stage rows ([`crate::inline_pipe`]), so its stages run
/// in this one task.
fn inline_pipe_submission_note(
    entries: &[QueueEntry],
    index: usize,
    identity: &str,
) -> Option<String> {
    let first = identity.lines().next()?;
    let segments = agent_doc_element_queue::pipe::inline_pipe_segments(first)?;
    let mut pipeline = String::new();
    for (position, segment) in segments.iter().enumerate() {
        if position > 0 {
            pipeline.push_str(match segments[position - 1].next {
                agent_doc_element_queue::pipe::EdgeOp::HandOff => {
                    agent_doc_element_queue::pipe::INLINE_HAND_OFF_JOIN
                }
                _ => agent_doc_element_queue::pipe::INLINE_PIPE_JOIN,
            });
        }
        pipeline.push_str(&segment.text);
    }
    let prefix = nest_ancestor_path(entries, index)
        .map(|path| format!("{}: ", without_binary_markers(&path)))
        .unwrap_or_default();
    Some(format!(
        "{INLINE_PIPE_PROMPT_HEADER}\n- {prefix}{}",
        without_binary_markers(&pipeline)
    ))
}

/// Line that follows a submitted ` |>` row while its stage 1 runs
/// (`#pipeprompt` hand-off pipe).
pub const HAND_OFF_PROMPT_HEADER: &str = "Hand-off pipe (`#pipeprompt`, ` |>`): this task is stage 1, the row above only. Do that stage and hand back; do not start the stages nested under it. Each later stage runs as its own queue row in a NEW worker whose input is your hand-back, so put everything the next stage needs into it. Its stages:";

/// Line that follows a submitted stage of a ` |>` row (`#pipeprompt`).
pub const HAND_OFF_STAGE_HEADER: &str = "Hand-off stage (`#pipeprompt`, ` |>`): this task is one later stage of a hand-off pipe, run in a new worker. Its input is the previous stage's hand-back, quoted in the brief under \"Hand-off input\"; do only this stage and hand back. Its pipeline:";

/// `#agentownagent`: whether the row at `index` is nested under another
/// queue row (a sub-prompt, a stage, or a row inside a block) rather than a
/// top-level queue row. Binary-owned response metadata rows are not parents.
pub fn has_queue_parent(entries: &[QueueEntry], index: usize) -> bool {
    let Some(depth) = entries.get(index).and_then(entry_indent) else {
        return false;
    };
    (0..index).rev().any(|earlier| {
        response_metadata_row_indent(&entries[earlier]).is_none()
            && prompt_of(&entries[earlier]).is_some_and(|prompt| prompt.indent < depth)
    })
}

/// The nearest ` |>` row above the row at `index` (its stage parent or an
/// outer hand-off row), with the path from that row down to `index`.
pub fn hand_off_ancestor(entries: &[QueueEntry], index: usize) -> Option<(usize, Vec<usize>)> {
    let mut depth = entries.get(index).and_then(entry_indent)?;
    let mut path = vec![index];
    for earlier in (0..index).rev() {
        let Some(indent) = entry_indent(&entries[earlier]) else {
            continue;
        };
        if indent >= depth {
            continue;
        }
        if response_metadata_row_indent(&entries[earlier]).is_some() {
            continue;
        }
        let Some(prompt) = prompt_of(&entries[earlier]) else {
            depth = indent;
            if depth == 0 {
                return None;
            }
            continue;
        };
        if agent_doc_element_queue::pipe::ends_with_hand_off(
            prompt.text.lines().next().unwrap_or(""),
        ) {
            path.reverse();
            return Some((earlier, path));
        }
        path.push(earlier);
        depth = indent;
        if depth == 0 {
            return None;
        }
    }
    None
}

/// The hand-off note for the submitted row at `index`: the stage-1 header and
/// its stages for an open ` |>` row, the stage header and its pipeline for a
/// row under a ` |>` row, else `None`.
fn hand_off_submission_note(entries: &[QueueEntry], index: usize) -> Option<String> {
    use agent_doc_element_queue::pipe::{HAND_OFF_PATH_JOIN, row_work_text};
    let work = |at: usize| prompt_of(&entries[at]).map(|prompt| row_work_text(&prompt.text));
    if entry_is_open_hand_off_head(entries, index) {
        let head = work(index)?;
        let own = entries.get(index).and_then(entry_indent)?;
        let mut stage_depth = None;
        let mut stages = Vec::new();
        for later in &entries[index + 1..] {
            let Some(indent) = entry_indent(later) else {
                continue;
            };
            if indent <= own {
                break;
            }
            let QueueEntry::Prompt(stage) = later else {
                continue;
            };
            if *stage_depth.get_or_insert(indent) == indent {
                let marker = stage
                    .ordered_marker
                    .as_ref()
                    .map(|marker| format!("{marker} "))
                    .unwrap_or_default();
                stages.push(format!(
                    "- {head}{HAND_OFF_PATH_JOIN}{marker}{}",
                    row_work_text(&stage.text)
                ));
            }
        }
        if stages.is_empty() {
            return None;
        }
        return Some(format!("{HAND_OFF_PROMPT_HEADER}\n{}", stages.join("\n")));
    }
    let (head, path) = hand_off_ancestor(entries, index)?;
    let mut pipeline = work(head)?;
    for (position, at) in path.iter().enumerate() {
        pipeline.push_str(if position == 0 {
            HAND_OFF_PATH_JOIN
        } else {
            ": "
        });
        pipeline.push_str(&work(*at)?);
    }
    Some(format!("{HAND_OFF_STAGE_HEADER}\n- {pipeline}"))
}

/// Submit the resolved work while retaining the exact address for lifecycle
/// commands and response echoes. This projection never changes the queue AST.
fn submitted_nested_prompt(
    entries: &[QueueEntry],
    index: usize,
    identity: &str,
    address: &str,
    resolve_tracked: &impl Fn(&str) -> Option<String>,
) -> String {
    let address = without_binary_markers(address);
    let ancestors = nest_ancestor_path_with(entries, index, |parent| {
        let work = nest_row_work_text(&parent.text);
        let label = ancestor_label(parent);
        if let Some(text) = resolve_tracked(&work) {
            return text.lines().map(str::trim).collect::<Vec<_>>().join(" ");
        }
        if !parent.multiline && work.contains('\n') && work.lines().next() == Some(label.as_str()) {
            // Lazy Markdown wraps are part of the question, although the
            // compact queue address uses only the ancestor's first line.
            return work.lines().map(str::trim).collect::<Vec<_>>().join(" ");
        }
        label
    });
    let Some(ancestors) = ancestors else {
        return with_prompt_tree(entries, index, &address);
    };
    let leaf = nest_row_work_text(identity);
    let leaf = resolve_tracked(&leaf).unwrap_or(leaf);
    let lineage = without_binary_markers(&prefix_nest_vector(&ancestors, &leaf));
    let header = if lineage == address {
        lineage
    } else {
        format!("{lineage}\nQueue address for response echo: `{address}`")
    };
    with_prompt_tree(entries, index, &header)
}

/// [`submitted_prompt_at`] with the general prompt ancestry packet attached.
pub fn submitted_prompt_with_context_at(entries: &[QueueEntry], index: usize) -> Option<String> {
    submitted_prompt_in_document(entries, index, true, false, &|_| None)
}

/// Work text submitted when the selected continuation row is a group parent.
///
/// Group parents are not executable nested leaves, so the ordinary
/// [`submitted_prompt_at`] lookup deliberately excludes them. A direct queue
/// continuation can nevertheless select a tracked top-level directive that
/// owns nested operator answers. Submit that directive with the parsed prompt
/// tree so those answers reach the agent while the directive remains the work
/// identity.
pub fn submitted_group_prompt_at(entries: &[QueueEntry], index: usize) -> Option<String> {
    submitted_group_prompt_at_with(entries, index, &|_| None)
}

fn submitted_group_prompt_at_with(
    entries: &[QueueEntry],
    index: usize,
    resolve_tracked: &impl Fn(&str) -> Option<String>,
) -> Option<String> {
    let prompt = match entries.get(index)? {
        QueueEntry::Prompt(prompt) if entry_is_group_parent(entries, index) => prompt,
        _ => return None,
    };
    let identity = strip_in_progress_marker(prompt.text.trim());
    if identity.trim().is_empty() {
        return None;
    }
    Some(match nest_vector_at(entries, index, &identity) {
        Some(address) => {
            submitted_nested_prompt(entries, index, &identity, &address, resolve_tracked)
        }
        None => with_prompt_tree(entries, index, &identity),
    })
}

/// [`submitted_group_prompt_at`] with the general prompt ancestry packet attached.
pub fn submitted_group_prompt_with_context_at(
    entries: &[QueueEntry],
    index: usize,
) -> Option<String> {
    submitted_prompt_in_document(entries, index, true, true, &|_| None)
}

/// Document-aware projection used by inline, batch, and claim submissions.
pub(crate) fn submitted_prompt_in_document(
    entries: &[QueueEntry],
    index: usize,
    include_context: bool,
    group: bool,
    resolve_tracked: &impl Fn(&str) -> Option<String>,
) -> Option<String> {
    let prompt = if group {
        submitted_group_prompt_at_with(entries, index, resolve_tracked)
    } else {
        submitted_prompt_at_with(entries, index, resolve_tracked)
    }?;
    if !include_context {
        return Some(prompt);
    }
    let mut packet = prompt_context_packet_at(entries, index)?;
    if entries
        .get(index)
        .and_then(entry_indent)
        .is_some_and(|indent| indent > 0)
    {
        if let Some(text) = resolve_tracked(&packet.origin.item_text) {
            packet.origin.item_text = text;
        }
        for evidence in &mut packet.decision_evidence {
            if let Some(text) = resolve_tracked(evidence) {
                *evidence = text;
            }
        }
    }
    Some(agent_doc_prompt_context::lineage::attach(&packet, &prompt))
}

/// Line that follows a submitted ` |` statement (`#pipeprompt`). The
/// statement's children ARE the prompt, so it never carries the context-only
/// [`PROMPT_TREE_HEADER`].
pub const PIPE_PROMPT_HEADER: &str = "Structured prompt (`#pipeprompt`): a row ending in ` |` passes its result to the rows nested under it. Numbered children chain in order, each step taking the previous step's result; bulleted children each take the parent's result independently (apply each of these to the parent's result); a row ending in ` |+` chains its whole subtree. Evaluate the whole statement above as ONE task. Stage 1 is its top row and each later row is the next stage; as you start stage N, report it with `agent-doc queue claim <FILE> --item <ITEM> --owner <OWNER> --refresh --generation <GENERATION> --stage N` so the row shows ▶️. Its pipelines:";

/// Line added to a submitted block that holds numbered rows: inside one
/// task, numbering is procedure order, never separate `#orderedsteps` steps.
pub const ORDERED_PROCEDURE_NOTE: &str =
    "Numbered rows in it are steps to do in order, within this one task (a procedure).";

/// Line that follows a submitted ` >` fold (`#foldprompt`).
pub const FOLD_PROMPT_HEADER: &str = "Folded prompt (`#foldprompt`, ` >`): the row above and its whole nested list are ONE task; the list is that row's context.";

/// The explicit edge operator of a folded block's head (`#pipeprompt`,
/// `#foldprompt`): `Some` when the head row ends in ` |` or ` >` and owns a
/// nested block. `text` is the marker-stripped prompt text.
pub fn edge_block_op(text: &str) -> Option<agent_doc_element_queue::pipe::EdgeOp> {
    use agent_doc_element_queue::pipe::EdgeOp;
    let (head, block) = agent_doc_element_queue::subprompts::split_subprompt_block(text);
    block?;
    Some(EdgeOp::of_row(head)).filter(|op| op.folds())
}

/// Whether `text` (marker-stripped) is a ` |` statement: a folded block
/// whose head ends in ` |` / ` |+`, or an inline pipe row
/// (`#review | #address`, [`agent_doc_element_queue::pipe::inline_pipe_segments`]),
/// which is the same statement on one line.
pub fn is_pipe_statement_text(text: &str) -> bool {
    edge_block_op(text).is_some_and(agent_doc_element_queue::pipe::EdgeOp::pipes)
        || text
            .lines()
            .next()
            .is_some_and(agent_doc_element_queue::pipe::is_inline_pipe)
}

/// Whether the entry at `index` is a folded ` |` statement (`#pipeprompt`).
pub fn entry_is_pipe_statement(entries: &[QueueEntry], index: usize) -> bool {
    entries
        .get(index)
        .and_then(prompt_of)
        .is_some_and(|prompt| is_pipe_statement_text(&strip_in_progress_marker(prompt.text.trim())))
}

/// Whether the entry at `index` is a folded ` |` or ` >` block: one head
/// whose nested rows are its prompt, never separate leaves.
pub fn entry_is_edge_block(entries: &[QueueEntry], index: usize) -> bool {
    entries
        .get(index)
        .and_then(prompt_of)
        .is_some_and(|prompt| {
            edge_block_op(&strip_in_progress_marker(prompt.text.trim())).is_some()
        })
}

/// Work text submitted for a folded ` |` statement or ` >` fold.
///
/// The block is ONE task: its tree is submitted intact after any ancestor
/// lineage (joined with `: `, the default context edge). A ` |` statement
/// then gets [`PIPE_PROMPT_HEADER`] and the statement read as one pipeline,
/// whose rows join with ` | `; how children combine (chain vs fan-out) is
/// decided only by [`agent_doc_element_queue::pipe::statement_pipelines`]. A
/// ` >` fold gets [`FOLD_PROMPT_HEADER`].
fn submitted_edge_block(
    entries: &[QueueEntry],
    index: usize,
    identity: &str,
    op: agent_doc_element_queue::pipe::EdgeOp,
) -> String {
    let statement =
        agent_doc_element_queue::pipe::strip_stage_glyphs(&without_binary_markers(identity));
    let ancestors = nest_ancestor_path(entries, index).map(|path| without_binary_markers(&path));
    let tree = match &ancestors {
        Some(ancestors) => prefix_nest_vector(ancestors, &statement),
        None => statement.clone(),
    };
    // `#orderedsteps` never applies inside one task: numbered rows keep their
    // numbers verbatim. Under ` >` they read as a procedure; under a pipe the
    // pipelines below restate their chain order.
    if op == agent_doc_element_queue::pipe::EdgeOp::Fold {
        let ordered = statement.lines().skip(1).any(|line| {
            agent_doc_element_queue::ordered_list_marker_len(line.trim_start()).is_some()
        });
        let procedure = if ordered {
            format!("\n{ORDERED_PROCEDURE_NOTE}")
        } else {
            String::new()
        };
        return format!("{tree}\n{FOLD_PROMPT_HEADER}{procedure}");
    }
    let prefix = ancestors
        .as_ref()
        .map(|ancestors| format!("{ancestors}: "))
        .unwrap_or_default();
    let pipelines = agent_doc_element_queue::pipe::statement_pipelines(&statement)
        .into_iter()
        .map(|pipeline| format!("- {prefix}{pipeline}"))
        .collect::<Vec<_>>()
        .join("\n");
    format!("{tree}\n{PIPE_PROMPT_HEADER}\n{pipelines}")
}

pub const PROMPT_TREE_HEADER: &str =
    "Prompt tree (`#nestsubmit`, context only; run the lineage above):";

/// Label of the line that names an answered waiting item's newest reply.
pub const LATEST_REPLY_LABEL: &str =
    "Operator reply to act on (newest live reply under this item; earlier replies are context):";

/// Tree suffix of an answered waiting item's newest reply.
const LATEST_REPLY_SUFFIX: &str = " (latest reply)";

/// `text` without binary-owned `<!-- agent-doc:... -->` comment markers
/// (`#nestleafselect`).
///
/// The markers (`<!-- agent-doc:waiting-on-you -->`,
/// `<!-- agent-doc:waiting-item -->`) prove ownership in the document; they
/// are noise in an agent-facing nest vector. Operator-authored comments stay.
/// [`row_matches_submitted_head_text`] accepts the stripped vector, so a head
/// copied from the submitted prompt still resolves its row.
pub fn without_binary_markers(text: &str) -> String {
    if !text.contains("<!-- agent-doc:") {
        return text.to_string();
    }
    text.lines()
        .map(|line| {
            let mut out = String::with_capacity(line.len());
            let mut rest = line;
            while let Some(at) = rest.find("<!-- agent-doc:") {
                let Some(end) = rest[at..].find("-->") else {
                    break;
                };
                out.push_str(&rest[..at]);
                rest = &rest[at + end + 3..];
                // Only the spacing at the removed marker changes: no space
                // before `:`/`,`/end of line, one space before other text.
                let trimmed_len = out.trim_end().len();
                out.truncate(trimmed_len);
                let next = rest.trim_start();
                if !out.is_empty() && !next.is_empty() && !next.starts_with([':', ',', '.', ')']) {
                    out.push(' ');
                }
                rest = next;
            }
            out.push_str(rest);
            out
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Lineage plus the prompt tree. Quoted tree lines are context: scanners that
/// skip blockquotes do not treat a sibling `do [#id]` or question as more work.
///
/// `#nestleafselect`: an answered Waiting-on-you item stays the work identity
/// (`#waitingselectboundary`), and its newest live operator reply is named on
/// its own line after the lineage, so the agent acts on that reply rather
/// than on an earlier one in the tree.
fn with_prompt_tree(entries: &[QueueEntry], leaf_idx: usize, lineage: &str) -> String {
    let latest = waiting_item_has_operator_reply(entries, leaf_idx)
        .then(|| crate::waiting_packet::latest_operator_reply(entries, leaf_idx))
        .flatten();
    let lineage = match &latest {
        Some((_, reply)) => format!("{lineage}\n{LATEST_REPLY_LABEL} {reply}"),
        None => lineage.to_string(),
    };
    let tree = prompt_tree_outline(entries, leaf_idx, latest.as_ref().map(|(index, _)| *index));
    if tree.is_empty() {
        return lineage;
    }
    format!("{lineage}\n{PROMPT_TREE_HEADER}\n{tree}")
}

/// Indented prompt and completed rows from the parsed queue AST.
///
/// `leaf_idx` is marked `(this leaf)`. Completed rows are struck. Projection
/// markers are not part of the outline. Each line is a blockquote so it stays
/// context; a line that would end in `?` gains ` [context]` so it is not a
/// second prompt target. `latest_reply` marks a waiting item's newest reply;
/// an operator reply that parses inert under generated metadata is still in
/// the tree.
fn prompt_tree_outline(
    entries: &[QueueEntry],
    leaf_idx: usize,
    latest_reply: Option<usize>,
) -> String {
    let mut lines = Vec::new();
    let bounded_response_branch = entries.iter().enumerate().any(|(idx, entry)| {
        idx < leaf_idx
            && entry_is_ancestor_of(entries, idx, leaf_idx)
            && structured_response_context(entry).is_some_and(|(_, context)| {
                matches!(context, StructuredResponseContext::Response { .. })
            })
    });
    for (idx, entry) in entries.iter().enumerate() {
        if bounded_response_branch
            && idx != leaf_idx
            && !entry_is_ancestor_of(entries, idx, leaf_idx)
        {
            continue;
        }
        if let QueueEntry::Freeform(raw) = entry
            && list_comment_context_row(entry).is_some()
        {
            // A blank subitem is a placeholder with nothing to show.
            if !agent_doc_element_queue::subprompts::is_blank_subitem_line(raw) {
                lines.extend(raw.trim_end().lines().map(str::to_string));
            }
            continue;
        }
        if let QueueEntry::Freeform(_) = entry
            && crate::waiting_packet::is_packet_row(entries, idx)
            && let Some(reply) = crate::waiting_packet::operator_freeform_text(entries, idx)
        {
            let indent = crate::waiting_packet::entry_list_indent(entry).unwrap_or(0);
            let suffix = if latest_reply == Some(idx) {
                LATEST_REPLY_SUFFIX
            } else {
                ""
            };
            lines.push(context_quote(&format!(
                "{}- {reply}{suffix}",
                " ".repeat(indent)
            )));
            continue;
        }
        if let Some((indent, label)) = reference_context_row(entry) {
            lines.push(context_quote(&format!("{}- {label}", " ".repeat(indent))));
            continue;
        }
        let (prompt, completed) = match entry {
            QueueEntry::Prompt(prompt) => (prompt, false),
            QueueEntry::Completed(prompt) => (prompt, true),
            _ => continue,
        };
        let mut row = outline_row(prompt, completed, idx == leaf_idx);
        if latest_reply == Some(idx)
            && let Some(first) = row.first_mut()
        {
            first.push_str(LATEST_REPLY_SUFFIX);
        }
        lines.extend(row);
    }
    lines.join("\n")
}

fn outline_work_text(text: &str) -> String {
    let projected = agent_doc_element_queue::strip_attempt_projection_prefix(text.trim());
    strip_priority_markers(projected.trim())
}

fn outline_row(prompt: &QueuePrompt, completed: bool, running: bool) -> Vec<String> {
    let work = outline_work_text(&prompt.text);
    if work.trim().is_empty() {
        return Vec::new();
    }
    let marker = prompt.ordered_marker.as_deref().unwrap_or("-");
    let pad = " ".repeat(prompt.indent);
    let mut body_lines = work.lines();
    let mut first = body_lines.next().unwrap_or("").to_string();
    if completed && !first.contains("~~") {
        first = format!("~~{first}~~");
    }
    if running {
        first.push_str(" (this leaf)");
    }
    let mut lines = vec![context_quote(&format!("{pad}{marker} {first}"))];
    let cont_pad = " ".repeat(prompt.indent + marker.chars().count() + 1);
    for line in body_lines {
        lines.push(context_quote(&format!("{cont_pad}{line}")));
    }
    lines
}

fn context_quote(outline: &str) -> String {
    let mut line = format!("> {outline}");
    if line.trim_end().ends_with('?') {
        line.push_str(" [context]");
    }
    line
}

/// The `nth` live executable row (0-based) whose work text matches `head_text`,
/// skipping rows for which `skip` is true.
///
/// `skip` receives the row's raw text. A slash-command head is returned
/// unchanged. When no row matches, `head_text` is returned unchanged.
pub fn submitted_prompt_for_nth(
    entries: &[QueueEntry],
    head_text: &str,
    nth: usize,
    skip: impl Fn(&str) -> bool,
) -> String {
    if head_text.trim().is_empty() || crate::queue_command::slash_command_text(head_text).is_some()
    {
        return head_text.to_string();
    }
    locate_submitted_prompt(entries, head_text, nth, &skip).unwrap_or_else(|| head_text.to_string())
}

/// Like [`submitted_prompt_for_nth`], but `None` when no live row matches.
pub fn locate_submitted_prompt(
    entries: &[QueueEntry],
    head_text: &str,
    nth: usize,
    skip: &impl Fn(&str) -> bool,
) -> Option<String> {
    let mut seen = 0usize;
    for (idx, entry) in entries.iter().enumerate() {
        let QueueEntry::Prompt(prompt) = entry else {
            continue;
        };
        if entry_is_group_parent(entries, idx) || !row_matches_head_text(entries, idx, head_text) {
            continue;
        }
        if skip(prompt.text.as_str()) {
            continue;
        }
        if seen == nth {
            return submitted_prompt_at(entries, idx);
        }
        seen += 1;
    }
    None
}

/// Submitted prompts for `heads` in queue order (`#nestsubmit`).
///
/// Each head binds to the next live executable row at or after a cursor whose
/// work text matches, so a batch of identical leaves takes a different parent
/// each. A slash head and a head with no remaining row stay unchanged.
pub fn submitted_prompts_in_order(
    entries: &[QueueEntry],
    heads: &[String],
    skip: impl Fn(&str) -> bool,
) -> Vec<String> {
    let mut cursor = 0usize;
    heads
        .iter()
        .map(|head| {
            if head.trim().is_empty() || crate::queue_command::slash_command_text(head).is_some() {
                return head.clone();
            }
            for (idx, entry) in entries.iter().enumerate().skip(cursor) {
                let QueueEntry::Prompt(prompt) = entry else {
                    continue;
                };
                if entry_is_group_parent(entries, idx) || !row_matches_head_text(entries, idx, head)
                {
                    continue;
                }
                if skip(prompt.text.as_str()) {
                    continue;
                }
                cursor = idx + 1;
                return submitted_prompt_at(entries, idx).unwrap_or_else(|| head.clone());
            }
            head.clone()
        })
        .collect()
}

/// Compile nested ordered-list sibling groups into `after=` dependency edges.
///
/// List shape is ingress sugar, not a second scheduling authority: callers
/// merge this projection with explicit tracked-work `after=` metadata and all
/// downstream scheduling/drainability continues to consume one dependency map.
///
/// Group labels are never executable and need no ids. When an ordered sibling
/// is itself a group, every entry leaf in the following sibling subtree depends
/// on every terminal leaf in the preceding subtree. Unordered work *inside* a
/// group remains unordered; only the boundary between ordered sibling subtrees
/// gains edges.
pub fn ordered_list_after_deps(
    entries: &[QueueEntry],
) -> std::collections::HashMap<String, Vec<String>> {
    #[derive(Default)]
    struct Node {
        entry_idx: Option<usize>,
        children: Vec<usize>,
    }

    #[derive(Default)]
    struct Frontier {
        entries: Vec<String>,
        terminals: Vec<String>,
    }

    fn push_unique(items: &mut Vec<String>, value: String) {
        if !items.contains(&value) {
            items.push(value);
        }
    }

    fn visit(
        node_idx: usize,
        nodes: &[Node],
        entries: &[QueueEntry],
        deps: &mut std::collections::HashMap<String, Vec<String>>,
    ) -> Frontier {
        let children = &nodes[node_idx].children;
        if children.is_empty() {
            let Some(entry_idx) = nodes[node_idx].entry_idx else {
                return Frontier::default();
            };
            let Some(id) = entry_do_id(&entries[entry_idx]) else {
                return Frontier::default();
            };
            return Frontier {
                entries: vec![id.clone()],
                terminals: vec![id],
            };
        }

        // A childless reference row inside an ordered list is an annotation,
        // not a step; it must not break the sequence (`#queuelineageparent`).
        let steps = children
            .iter()
            .copied()
            .filter(|&child_idx| {
                !(nodes[child_idx].children.is_empty()
                    && nodes[child_idx].entry_idx.is_some_and(|entry_idx| {
                        reference_context_row(&entries[entry_idx]).is_some()
                    }))
            })
            .collect::<Vec<_>>();
        let ordered_siblings = node_idx != 0
            && steps.len() > 1
            && steps.iter().all(|&child_idx| {
                nodes[child_idx]
                    .entry_idx
                    .and_then(|entry_idx| match &entries[entry_idx] {
                        QueueEntry::Prompt(prompt) | QueueEntry::Completed(prompt) => {
                            Some(prompt.is_ordered())
                        }
                        _ => None,
                    })
                    .unwrap_or(false)
            });

        let mut frontiers = Vec::with_capacity(children.len());
        for &child_idx in children {
            frontiers.push(visit(child_idx, nodes, entries, deps));
        }

        if ordered_siblings {
            let mut combined = Frontier::default();
            let mut previous_terminals: Vec<String> = Vec::new();
            for frontier in frontiers
                .into_iter()
                .filter(|frontier| !frontier.entries.is_empty())
            {
                if combined.entries.is_empty() {
                    combined.entries = frontier.entries.clone();
                } else {
                    for entry in &frontier.entries {
                        let entry_deps = deps.entry(entry.clone()).or_default();
                        for terminal in &previous_terminals {
                            if terminal != entry && !entry_deps.contains(terminal) {
                                entry_deps.push(terminal.clone());
                            }
                        }
                    }
                }
                previous_terminals = frontier.terminals.clone();
                combined.terminals = frontier.terminals;
            }
            return combined;
        }

        let mut combined = Frontier::default();
        for frontier in frontiers {
            for entry in frontier.entries {
                push_unique(&mut combined.entries, entry);
            }
            for terminal in frontier.terminals {
                push_unique(&mut combined.terminals, terminal);
            }
        }
        combined
    }

    // Virtual root at index 0. The root is deliberately never ordered: the
    // documented queue shape is a top-level unordered list whose children may
    // contain ordered groups.
    let mut nodes = vec![Node::default()];
    let mut stack: Vec<(usize, usize)> = Vec::new();
    for (entry_idx, entry) in entries.iter().enumerate() {
        let Some(indent) = entry_indent(entry) else {
            continue;
        };
        while stack
            .last()
            .is_some_and(|(open_indent, _)| *open_indent >= indent)
        {
            stack.pop();
        }
        let parent_idx = stack.last().map(|(_, node_idx)| *node_idx).unwrap_or(0);
        let node_idx = nodes.len();
        nodes.push(Node {
            entry_idx: Some(entry_idx),
            children: Vec::new(),
        });
        nodes[parent_idx].children.push(node_idx);
        stack.push((indent, node_idx));
    }

    let mut deps = std::collections::HashMap::new();
    visit(0, &nodes, entries, &mut deps);
    deps
}

/// `#orderedsteps`: why a step of a nested numbered list may not run yet.
///
/// A numbered list under a row (`- PR\n  - steps\n    1. #rebase\n    2.
/// #address`) is a sequence: only its first unfinished step runs. Every later
/// step, with its whole subtree, waits on that step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderedStepWait {
    /// Entry index of the earliest unfinished earlier step.
    pub step_entry: usize,
    /// That step's number as the operator wrote it (`1` for `1.` / `1)`).
    /// For a hand-off hold, the waited stage's number (`1`, the ` |>` row).
    pub step_number: String,
    /// `#pipeprompt` ` |>`: the row waits on the hand-back of the ` |>` row
    /// above it (stage 1), not on an earlier numbered sibling.
    pub hand_off: bool,
}

impl OrderedStepWait {
    /// The blocker citation painted after `⛔` (`⟦blocked by step-1⟧`). The
    /// annotation keeps only `[a-z0-9_-]`, so the step is `step-N`; a
    /// hand-off stage waits on `stage-N`.
    pub fn citation(&self) -> String {
        if self.hand_off {
            format!("stage-{}", self.step_number)
        } else {
            format!("step-{}", self.step_number)
        }
    }

    /// Operator-facing hold reason.
    pub fn reason(&self) -> String {
        if self.hand_off {
            format!(
                "waits on the hand-back of stage {} (the ` |>` row above it)",
                self.step_number
            )
        } else {
            format!("waits on step {}", self.step_number)
        }
    }

    /// When the held row may run, for a refusal message.
    pub fn release_condition(&self) -> String {
        if self.hand_off {
            format!(
                "a ` |>` stage runs after the previous stage reports: claim it once stage {} shows ✅ (#pipeprompt)",
                self.step_number
            )
        } else {
            format!(
                "Steps of a numbered list run one at a time: claim it after step {} is struck (#orderedsteps)",
                self.step_number
            )
        }
    }
}

/// Blocker citations for a `⛔` row, plus the ordered step it waits on
/// (`⛔ ⟦blocked by step-1⟧ #address`).
pub fn with_step_wait_citation(
    mut citations: Vec<String>,
    wait: Option<&OrderedStepWait>,
) -> Vec<String> {
    if let Some(wait) = wait {
        let citation = wait.citation();
        if !citations.contains(&citation) {
            citations.push(citation);
        }
    }
    citations
}

/// `#orderedsteps`: the ordered-step hold of every entry, indexed like
/// `entries`.
///
/// Ordered siblings under a non-root row form one sequence, in document
/// order; unordered siblings beside them are not part of it. A step is
/// finished when it is struck and no live agent row (a follow-up nested under
/// it) remains in its subtree, or when it is an authored group label with no
/// attempt of its own whose subtree holds no live executable row. A row under
/// a step that waits on the operator (`[operator-verify]`, `🙋`) does not hold
/// the sequence. The first unfinished step runs; every later step and
/// everything nested under it is held with an [`OrderedStepWait`] naming that
/// step. Top-level numbered rows are not a sequence, matching
/// [`ordered_list_after_deps`]. Struck rows never need a hold, but a held
/// struck row is still reported so callers can treat a subtree uniformly.
pub fn ordered_step_waits(entries: &[QueueEntry]) -> Vec<Option<OrderedStepWait>> {
    let mut waits: Vec<Option<OrderedStepWait>> = vec![None; entries.len()];
    // `#pipeprompt` ` |>`: every stage under an open hand-off row waits on
    // it, whatever its list type. Set first: an outer hold wins.
    hand_off_stage_waits(entries, &mut waits);
    // Item-shaped entries in document order: (entry index, indent).
    let items: Vec<(usize, usize)> = entries
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| entry_indent(entry).map(|indent| (index, indent)))
        .collect();
    if !items
        .iter()
        .any(|(index, _)| prompt_of(&entries[*index]).is_some_and(QueuePrompt::is_ordered))
    {
        return waits;
    }
    // Exclusive entry end of each item's subtree, and each item's parent.
    let mut subtree_end = vec![entries.len(); items.len()];
    let mut parent: Vec<Option<usize>> = vec![None; items.len()];
    let mut stack: Vec<usize> = Vec::new();
    for (position, &(entry_index, indent)) in items.iter().enumerate() {
        while let Some(&open) = stack.last() {
            if items[open].1 >= indent {
                subtree_end[open] = entry_index;
                stack.pop();
            } else {
                break;
            }
        }
        parent[position] = stack.last().copied();
        stack.push(position);
    }
    let executable: std::collections::HashSet<usize> =
        executable_prompt_indexes(entries).into_iter().collect();
    // Live agent work under a step belongs to that step (its follow-ups nest
    // under it). A row that waits on the operator does not hold the sequence.
    let agent_work = |index: usize| -> bool {
        executable.contains(&index)
            && prompt_of(&entries[index]).is_some_and(|prompt| {
                !crate::queue_continuation::head_awaits_operator_inline(&prompt.text)
                    && agent_doc_document::queue_projection::operator_action_ids(&prompt.text)
                        .is_empty()
            })
    };
    let finished = |position: usize| -> bool {
        let (entry_index, _) = items[position];
        let subtree = entry_index + 1..subtree_end[position];
        let live_agent_work = subtree.clone().any(agent_work);
        match &entries[entry_index] {
            QueueEntry::Completed(_) => !live_agent_work,
            QueueEntry::Prompt(_) if executable.contains(&entry_index) => false,
            QueueEntry::Prompt(prompt) => {
                // A step a worker holds or reported is open, even once its
                // follow-ups nest under it and make it a parent.
                let attempt = agent_doc_document::queue_projection::owner_projection(&prompt.text)
                    .is_some()
                    || agent_doc_document::queue_projection::lifecycle_marker(&prompt.text)
                        .is_some_and(|marker| {
                            !matches!(
                                marker,
                                agent_doc_document::queue_projection::QueueLifecycleMarker::Pending
                                    | agent_doc_document::queue_projection::QueueLifecycleMarker::Seen
                                    | agent_doc_document::queue_projection::QueueLifecycleMarker::Blocked
                                    | agent_doc_document::queue_projection::QueueLifecycleMarker::Skipped
                            )
                        });
                let has_items = entries[subtree.clone()]
                    .iter()
                    .any(|e| prompt_of(e).is_some());
                !attempt && has_items && !subtree.clone().any(|index| executable.contains(&index))
            }
            _ => true,
        }
    };
    // Children of each non-root item, in document order.
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); items.len()];
    for (position, parent) in parent.iter().enumerate() {
        if let Some(parent) = parent {
            children[*parent].push(position);
        }
    }
    // Parents precede their children, so an outer hold is set first and an
    // inner sequence never overrides it.
    for siblings in &children {
        let steps: Vec<usize> = siblings
            .iter()
            .copied()
            .filter(|&position| {
                prompt_of(&entries[items[position].0]).is_some_and(QueuePrompt::is_ordered)
            })
            .collect();
        let Some(first_open) = steps.iter().position(|&position| !finished(position)) else {
            continue;
        };
        let waited = steps[first_open];
        let Some(number) = prompt_of(&entries[items[waited].0])
            .and_then(|prompt| prompt.ordered_marker.as_deref())
            .map(|marker| marker.trim_end_matches(['.', ')']).to_string())
        else {
            continue;
        };
        let wait = OrderedStepWait {
            step_entry: items[waited].0,
            step_number: number,
            hand_off: false,
        };
        // Two tracked steps (`1. do [#a]`, `2. do [#b]`) are already ordered by
        // the compiled `after=` edge, which also knows when `#a` closes in its
        // backlog; this structural hold covers every pair that edge cannot.
        let waited_tracked = prompt_of(&entries[items[waited].0])
            .is_some_and(|prompt| tracked_step_text(&prompt.text));
        for &held in &steps[first_open + 1..] {
            let (entry_index, _) = items[held];
            if waited_tracked
                && prompt_of(&entries[entry_index])
                    .is_some_and(|prompt| tracked_step_text(&prompt.text))
            {
                continue;
            }
            for slot in &mut waits[entry_index..subtree_end[held]] {
                if slot.is_none() {
                    *slot = Some(wait.clone());
                }
            }
        }
    }
    waits
}

/// `#pipeprompt` ` |>`: hold every row under an open hand-off row on that
/// row's stage (stage 1). Numbered stages under a finished (`✅`) row are
/// then ordered by the ordinary `#orderedsteps` sequence, and bulleted
/// stages run in parallel.
fn hand_off_stage_waits(entries: &[QueueEntry], waits: &mut [Option<OrderedStepWait>]) {
    for (index, entry) in entries.iter().enumerate() {
        let QueueEntry::Prompt(prompt) = entry else {
            continue;
        };
        if !prompt_is_open_hand_off_head(prompt) {
            continue;
        }
        let own = prompt.indent;
        let wait = OrderedStepWait {
            step_entry: index,
            step_number: "1".to_string(),
            hand_off: true,
        };
        for (later, slot) in entries.iter().zip(waits.iter_mut()).skip(index + 1) {
            match entry_indent(later) {
                Some(indent) if indent <= own => break,
                Some(_)
                    if matches!(later, QueueEntry::Prompt(_) | QueueEntry::Completed(_))
                        && slot.is_none() =>
                {
                    *slot = Some(wait.clone());
                }
                _ => {}
            }
        }
    }
}

/// Whether a step names tracked work by a bracketed id (`do [#a]`), as
/// opposed to free text or a preset (`#rebase`) or a generated `[#q-…]`.
fn tracked_step_text(text: &str) -> bool {
    match agent_doc_element_queue::queue_head_identity(text) {
        agent_doc_element_queue::QueueItemIdentity::Id(id) => {
            !id.starts_with("q-") && text.contains(&format!("[#{id}"))
        }
        _ => false,
    }
}

/// Structured list shape is operator-authored grouping and must not be flattened
/// by the legacy prompt-slot priority sort.
pub fn has_nested_or_ordered_list(entries: &[QueueEntry]) -> bool {
    entries.iter().any(|entry| match entry {
        QueueEntry::Prompt(prompt) | QueueEntry::Completed(prompt) => {
            prompt.is_nested() || prompt.is_ordered()
        }
        _ => false,
    })
}

/// Indentation of an item-shaped entry, or `None` for entries that carry no list
/// depth (fences, presets, dispatch, freeform).
fn entry_indent(entry: &QueueEntry) -> Option<usize> {
    match entry {
        QueueEntry::Prompt(p) | QueueEntry::Completed(p) => Some(p.indent),
        _ => response_metadata_row_indent(entry)
            .or_else(|| list_comment_context_row(entry).map(|(indent, _)| indent))
            .or_else(|| reference_context_row(entry).map(|(indent, _)| indent)),
    }
}

/// Collapse duplicate live `Prompt` entries that target the same queue identity,
/// keeping the first occurrence. We only collapse duplicates for explicit `do
/// [#id]`/`do #id` identity prompts because that pattern is expected from CRDT
/// merge replay and backlog sync, while still allowing user-authored duplicate
/// free-text prompts to remain.
///
/// `Completed`/`Preset`/fence entries are left untouched.
pub fn dedup_live_prompts(entries: &[QueueEntry]) -> Option<Vec<QueueEntry>> {
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut deduped = Vec::with_capacity(entries.len());
    let mut dropped = false;
    for entry in entries {
        if let QueueEntry::Prompt(prompt) = entry
            && let Some(key) = dedup_key_for_prompt(prompt)
            && !seen.insert(key)
        {
            dropped = true;
            continue;
        }
        deduped.push(entry.clone());
    }
    if dropped { Some(deduped) } else { None }
}

fn dedup_key_for_prompt(prompt: &QueuePrompt) -> Option<String> {
    // Strip a leading operator/agent pin marker (`:pushpin:` / `:round_pushpin:`,
    // any spelling) before testing the `do [#id]` identity prefix
    // (`#qdup-pin-prefix`). The pin is a priority annotation, not part of the
    // queue identity, so a pinned head (`:pushpin: do [#id]`) must dedupe against
    // its unpinned twin (`do [#id]`) — otherwise a re-pinned id-backed head
    // accumulates as a visible duplicate instead of being collapsed. A plain
    // capitalized `Do [#id]` already normalizes via `to_ascii_lowercase`; the pin
    // prefix was the sole gap.
    let trimmed = strip_priority_markers(&prompt.text).to_ascii_lowercase();
    if !(trimmed.starts_with("do [#") || trimmed.starts_with("do #")) {
        return None;
    }
    do_prompt_id(&trimmed)
}

/// Collapse duplicate **bare id-reference** queue heads (`[#id]` / `#id` with
/// nothing trailing — the pure reference form the backlog→queue mirror and CRDT
/// replay emit), keeping the first occurrence (#qdup-bare-id).
///
/// Unlike [`dedup_live_prompts`], this deliberately does NOT touch `do [#id]`
/// **directive** heads: a duplicate `do [#id]` can be intentional "run it twice"
/// user queue intent (`#queue-dedup-destroys-intentional-duplicates`), but a
/// duplicate bare reference head is always a mirror/replay artifact — the
/// operator-reported "agent-doc duplicated my queue items" bug (`[#sqedit-race]` /
/// `[#qpausemix-verify]` appearing twice). Free-text prompts — including a directive
/// that merely cites an id with trailing text (`#id continue the drain`) — are
/// preserved, as are multiline blocks. `Completed`/`Preset`/fence entries untouched.
pub fn dedup_bare_id_reference_heads(entries: &[QueueEntry]) -> Option<Vec<QueueEntry>> {
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut deduped = Vec::with_capacity(entries.len());
    let mut dropped = false;
    for entry in entries {
        if let QueueEntry::Prompt(prompt) = entry
            && let Some(key) = bare_id_reference_key(prompt)
            && !seen.insert(key)
        {
            dropped = true;
            continue;
        }
        deduped.push(entry.clone());
    }
    if dropped { Some(deduped) } else { None }
}

fn bare_id_reference_key(prompt: &QueuePrompt) -> Option<String> {
    if prompt.multiline {
        return None;
    }
    let trimmed = strip_priority_markers(&prompt.text)
        .trim()
        .to_ascii_lowercase();
    // ONLY a pure `[#id]` / `#id` head — nothing trailing. `do [#id]` is excluded
    // (it starts with `do`, so neither prefix matches) and a free-text directive
    // citing an id has trailing text that fails the `id == token` whole-match check.
    let token = trimmed
        .strip_prefix("[#")
        .and_then(|rest| rest.strip_suffix(']'))
        .or_else(|| trimmed.strip_prefix('#'))?
        .trim();
    let id: String = token
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    if !id.is_empty() && id == token {
        Some(id)
    } else {
        None
    }
}

/// Priority rank of a queue head's leading pin marker: operator pin
/// (`:pushpin:`) = 2 (highest) > agent pin (`:round_pushpin:`) = 1 > bare = 0.
/// Used to choose the surviving instance when collapsing pin-variant duplicates
/// of the same id (#qdedupsync).
fn do_head_priority_rank(text: &str) -> u8 {
    if is_prioritized(text) {
        2
    } else if is_agent_prioritized(text) {
        1
    } else {
        0
    }
}

/// Collapse same-id `do [#id]` / `do #id` directive heads that disagree **only**
/// on their leading priority marker — a `:pushpin:`-pinned head that accumulated
/// ALONGSIDE its bare twin (or two different marker spellings of the same id) —
/// into a single highest-priority instance kept at the group's earliest position
/// (#qdedupsync / #pushpinaccum).
///
/// The backlog→queue mirror and CRDT replay both emit the bare `do [#id]` form;
/// an operator/agent pin adds a *pinned copy* of the same id instead of replacing
/// the bare one, so the queue accumulates `:pushpin: do [#id]` AND `do [#id]`
/// (live repro: this very document held both `:pushpin: do [#6b5hwire]` and a
/// bare `do [#6b5hwire]`). Unlike [`dedup_live_prompts`], this deliberately
/// PRESERVES **textually identical** `do [#id]` duplicates — two bare or two
/// identically-pinned heads can be intentional "run it twice" queue intent
/// (`#queue-dedup-destroys-intentional-duplicates`). Only a same-id group whose
/// members are not all identical (they disagree on the pin prefix) is collapsed,
/// and the surviving entry keeps the strongest pin observed for that id.
/// `Completed`/`Preset`/fence entries are left untouched.
pub fn dedup_pin_variant_do_heads(entries: &[QueueEntry]) -> Option<Vec<QueueEntry>> {
    // Group prompt indices by their normalized `do [#id]` identity, preserving
    // first-seen order. `dedup_key_for_prompt` returns `Some(id)` only for
    // `do [#id]`/`do #id` heads (after stripping pins + lowercasing), so free-text
    // heads are never grouped.
    let mut groups: std::collections::HashMap<String, Vec<usize>> =
        std::collections::HashMap::new();
    let mut order: Vec<String> = Vec::new();
    for (idx, entry) in entries.iter().enumerate() {
        if let QueueEntry::Prompt(prompt) = entry
            && let Some(id) = dedup_key_for_prompt(prompt)
        {
            groups
                .entry(id.clone())
                .or_insert_with(|| {
                    order.push(id);
                    Vec::new()
                })
                .push(idx);
        }
    }

    let prompt_text = |idx: usize| match &entries[idx] {
        QueueEntry::Prompt(p) => p.text.as_str(),
        _ => unreachable!("grouped index always points at a Prompt entry"),
    };
    let logical_prompt_text = |idx: usize| strip_in_progress_marker(prompt_text(idx));

    // For each id group with >1 member that are NOT all textually identical:
    // keep the group's earliest position, but overwrite its text with the
    // strongest-pin variant (highest rank, earliest on tie); drop the rest.
    let mut drop: std::collections::HashSet<usize> = std::collections::HashSet::new();
    let mut keep_text: std::collections::HashMap<usize, String> = std::collections::HashMap::new();
    for id in &order {
        let idxs = &groups[id];
        if idxs.len() < 2 {
            continue;
        }
        let first_text = logical_prompt_text(idxs[0]);
        if idxs.iter().all(|&i| logical_prompt_text(i) == first_text) {
            // Intentional "run it twice" — identical heads, leave untouched.
            continue;
        }
        let earliest = idxs[0];
        let best = *idxs
            .iter()
            .max_by(|&&a, &&b| {
                do_head_priority_rank(prompt_text(a))
                    .cmp(&do_head_priority_rank(prompt_text(b)))
                    .then_with(|| b.cmp(&a))
            })
            .expect("group is non-empty");
        keep_text.insert(earliest, prompt_text(best).to_string());
        for &i in idxs {
            if i != earliest {
                drop.insert(i);
            }
        }
    }

    if drop.is_empty() {
        return None;
    }
    let deduped: Vec<QueueEntry> = entries
        .iter()
        .enumerate()
        .filter(|(i, _)| !drop.contains(i))
        .map(|(i, entry)| match (keep_text.get(&i), entry) {
            (Some(text), QueueEntry::Prompt(prompt)) => {
                let mut survivor = prompt.clone();
                survivor.text = text.clone();
                survivor.multiline = false;
                QueueEntry::Prompt(survivor)
            }
            _ => entry.clone(),
        })
        .collect();
    Some(deduped)
}

/// True when `entry` is a single-line **free-text operator prompt** — a `Prompt`
/// that is neither a `do [#id]`/`do #id` directive head nor a pure `[#id]`/`#id`
/// reference head (`#qauthorder`).
///
/// Free-text queue lines are only ever authored by the operator (the binary
/// emits `do [#id]` heads from the backlog, never prose), so they carry an
/// implicit position-lock: the priority/DAG sort anchors them at their authored
/// document slot — exactly like an operator pin (tier 0) — instead of bubbling
/// them to the top or sinking them under `queue`-attr backlog items. This holds
/// the slot WITHOUT mutating the line's visible text (no injected `:pushpin:`),
/// which is the mechanism the operator-authored-order convention requires.
/// Multiline blocks are excluded (their reordering semantics are unchanged).
fn is_free_text_prompt(entry: &QueueEntry) -> bool {
    match entry {
        QueueEntry::Prompt(p) => {
            !p.multiline && dedup_key_for_prompt(p).is_none() && bare_id_reference_key(p).is_none()
        }
        _ => false,
    }
}

/// Dedup key for a free-text operator queue line, or `None` when the entry is
/// not a single-line free-text prompt (`#qauthorder`).
///
/// The tuple's first element distinguishes live (`0`) from struck/`Completed`
/// (`1`) lines so a genuine "in progress" + "done" pair of the same text is
/// preserved; id-backed heads (`do [#id]` / pure `[#id]`) return `None` because
/// they are collapsed by the id-keyed dedups (`dedup_pin_variant_do_heads`,
/// `dedup_bare_id_reference_heads`). The cosmetic pin marker is stripped and the
/// text lowercased so a re-emit that only differs by an injected pin or case
/// still collapses.
fn free_text_dedup_key(entry: &QueueEntry) -> Option<(u8, String)> {
    let (variant, prompt) = match entry {
        QueueEntry::Prompt(p) => (0u8, p),
        QueueEntry::Completed(p) => (1u8, p),
        _ => return None,
    };
    if dedup_key_for_prompt(prompt).is_some() || bare_id_reference_key(prompt).is_some() {
        return None; // id-backed head — handled by the id-keyed dedups
    }
    let normalized = strip_priority_markers(&prompt.text);
    if normalized.is_empty() {
        return None;
    }
    // Multiline phantom pins (e.g. a `:round_pushpin:` actor-switch paste block
    // with a fenced route-error body) re-emit verbatim under a stale-CRDT /
    // supervisor convergence, flooding the queue with near-identical copies
    // (`#rt83qflood`). Key them on whitespace-collapsed lowercased text so an
    // exact re-paste — which may differ only in trailing/blank-line whitespace —
    // keys identically and collapses to its snapshot-authored multiplicity, just
    // like the single-line free-text case. Single-line keys keep their exact
    // normalization to avoid regressing the existing behavior.
    let key = if prompt.multiline {
        normalize_multiline_dedup_text(&normalized)
    } else {
        normalized.to_ascii_lowercase()
    };
    Some((variant, key))
}

/// Whitespace-collapsed, lowercased dedup key for a multiline free-text queue
/// pin so verbatim re-emits (differing only in insignificant whitespace) key
/// identically (`#rt83qflood`).
pub(crate) fn normalize_multiline_dedup_text(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

/// Collapse duplicate **free-text** operator queue lines that convergence
/// re-emitted beyond the authored count, keeping the earliest occurrences
/// (`#qauthorder`).
///
/// The id-keyed dedups above (`dedup_bare_id_reference_heads`,
/// `dedup_pin_variant_do_heads`) are free-text-blind, so a CRDT/backlog-sync
/// re-emit of an operator's free-text line accumulated as a visible duplicate
/// (live repro: an operator's "queue items ... not automatically bubbled to the
/// top" line emitted twice in a single preflight, once struck).
///
/// The discriminator between an intentional "run it twice" duplicate
/// (`#queue-dedup-destroys-intentional-duplicates`) and a convergence artifact
/// is the **snapshot**: `snapshot_entries` is the committed, operator-authored
/// queue. A free-text line may appear up to as many times as it does in the
/// snapshot (at least once is always allowed); any copies BEYOND that authored
/// multiplicity are a convergence artifact and are dropped. So two committed
/// `do deploy` lines stay two, but a single committed line re-emitted twice
/// collapses back to one. Lines are keyed after stripping the cosmetic pin
/// marker (case-insensitively) so a pin-injected re-emit still collapses; live
/// and struck (`Completed`) lines are keyed separately here so a genuine
/// in-progress vs done pair survives; the later unified lifecycle convergence
/// still lets struck snapshot evidence dominate stale live re-emits. Multiline
/// free-text pins (e.g. `:round_pushpin:` actor-switch paste blocks) are deduped
/// too, keyed on their whitespace-collapsed text so a verbatim phantom re-emit
/// converges to the authored count (`#rt83qflood`). `Preset`/`Dispatch`/fence/
/// `Freeform` entries and id-backed heads are left untouched.
pub fn dedup_free_text_heads(
    entries: &[QueueEntry],
    snapshot_entries: &[QueueEntry],
) -> Option<Vec<QueueEntry>> {
    // Authored multiplicity per free-text key (how many copies the operator
    // committed). A line may legitimately appear that many times; at least one
    // copy is always allowed even for a line absent from the snapshot.
    let mut authored: std::collections::HashMap<(u8, String), usize> =
        std::collections::HashMap::new();
    for entry in snapshot_entries {
        if let Some(key) = free_text_dedup_key(entry) {
            *authored.entry(key).or_insert(0) += 1;
        }
    }
    let mut kept: std::collections::HashMap<(u8, String), usize> = std::collections::HashMap::new();
    let mut deduped = Vec::with_capacity(entries.len());
    let mut dropped = false;
    for entry in entries {
        if let Some(key) = free_text_dedup_key(entry) {
            let allowed = authored.get(&key).copied().unwrap_or(0).max(1);
            let seen = kept.entry(key).or_insert(0);
            if *seen >= allowed {
                dropped = true;
                continue;
            }
            *seen += 1;
        }
        deduped.push(entry.clone());
    }
    if dropped { Some(deduped) } else { None }
}

/// Collapse superseded versions of one snapshot-authored free-text queue row
/// after a causally proven projection race (`#queue-edit-revision-fanout`).
///
/// A CRDT apply can observe several versions of one operator edit as separate
/// rows, with revisions of other rows interleaved between them. Ordinary
/// progressive collapse is intentionally adjacency-bound, so this repair uses
/// the committed snapshot as the lineage anchor instead: a unique, sufficiently
/// long snapshot row may own several live descendants when its normalized word
/// sequence survives in each descendant. The most complete descendant wins
/// (latest on equal length), but it is written at the family's earliest slot so
/// an edit never reorders the queue. Ambiguous descendants and snapshot-authored
/// duplicate families are left untouched.
///
/// Callers MUST have causal evidence that a non-operator projection raced the
/// editor. This is not a general fuzzy queue deduplicator.
pub fn collapse_raced_free_text_revisions(
    entries: &[QueueEntry],
    snapshot_entries: &[QueueEntry],
) -> Option<Vec<QueueEntry>> {
    #[derive(Clone)]
    struct Seed {
        words: Vec<String>,
        indent: usize,
        ordered_marker: Option<String>,
        authored_count: usize,
    }

    let mut seeds = Vec::<Seed>::new();
    for entry in snapshot_entries {
        let Some((prompt, text)) = progressive_free_text_prompt(entry) else {
            continue;
        };
        let words = progressive_revision_words(&text);
        if words.len() < 8 {
            continue;
        }
        if let Some(seed) = seeds.iter_mut().find(|seed| {
            seed.words == words
                && seed.indent == prompt.indent
                && seed.ordered_marker == prompt.ordered_marker
        }) {
            seed.authored_count += 1;
        } else {
            seeds.push(Seed {
                words,
                indent: prompt.indent,
                ordered_marker: prompt.ordered_marker.clone(),
                authored_count: 1,
            });
        }
    }

    let mut families = vec![Vec::<(usize, usize)>::new(); seeds.len()];
    for (index, entry) in entries.iter().enumerate() {
        let Some((prompt, text)) = progressive_free_text_prompt(entry) else {
            continue;
        };
        let words = progressive_revision_words(&text);
        let matches = seeds
            .iter()
            .enumerate()
            .filter(|(_, seed)| {
                seed.authored_count == 1
                    && seed.indent == prompt.indent
                    && seed.ordered_marker == prompt.ordered_marker
                    && words.len() >= seed.words.len()
                    && words_are_subsequence(&seed.words, &words)
            })
            .map(|(seed_index, _)| seed_index)
            .collect::<Vec<_>>();
        if let [seed_index] = matches.as_slice() {
            families[*seed_index].push((index, words.len()));
        }
    }

    let mut replacements = std::collections::HashMap::<usize, QueueEntry>::new();
    let mut drops = std::collections::HashSet::<usize>::new();
    for family in families.into_iter().filter(|family| family.len() > 1) {
        let earliest = family.iter().map(|(index, _)| *index).min().unwrap();
        let survivor = family
            .iter()
            .max_by_key(|(index, word_count)| (*word_count, *index))
            .map(|(index, _)| *index)
            .unwrap();
        replacements.insert(earliest, entries[survivor].clone());
        drops.extend(
            family
                .into_iter()
                .map(|(index, _)| index)
                .filter(|index| *index != earliest),
        );
    }
    if drops.is_empty() && replacements.is_empty() {
        return None;
    }

    Some(
        entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                if drops.contains(&index) {
                    None
                } else {
                    Some(
                        replacements
                            .get(&index)
                            .cloned()
                            .unwrap_or_else(|| entry.clone()),
                    )
                }
            })
            .collect(),
    )
}

fn words_are_subsequence(needle: &[String], haystack: &[String]) -> bool {
    let mut next = 0usize;
    for word in haystack {
        if needle.get(next) == Some(word) {
            next += 1;
            if next == needle.len() {
                return true;
            }
        }
    }
    false
}

/// Collapse a contiguous sequence of progressive, single-line free-text prompt
/// snapshots when each prompt is a strict textual extension of the previous
/// one, or when a later synthesis contains every earlier draft in the raced run.
///
/// This is deliberately narrower than ordinary queue deduplication. It models
/// the progressive editor snapshots that can become visible when an agent CP
/// projection races with typing: `- investigate`, `- investigate the`, and
/// `- investigate the timeout` are three versions of one editor line, not three
/// queue items. Callers must additionally have causal evidence of a raced
/// non-operator projection before applying this repair. A two-item prefix pair
/// is enough when its first item is the single snapshot-authored version and its
/// extension is live-only, or when two fresh high-overlap rows have normalized
/// word sequences that form a strict prefix pair. The latter covers a retained
/// cut with both the deleted draft and the retained revision (in either order).
/// Short fresh pairs, two snapshot-authored items, and snapshot-authored
/// duplicates remain untouched because they are plausible independent intent;
/// three fresh monotonic snapshots remain the corruption signature. A
/// non-monotonic three-snapshot run is also repairable when its final spelling
/// contains every earlier spelling (case/whitespace normalized): this covers a
/// line rewritten in pieces before its final edit combines those pieces, without
/// treating arbitrary adjacent prompts as revisions.
pub fn collapse_progressive_free_text_heads(
    entries: &[QueueEntry],
    snapshot_entries: &[QueueEntry],
) -> Option<Vec<QueueEntry>> {
    let mut snapshot_counts = std::collections::HashMap::<String, usize>::new();
    for key in snapshot_entries
        .iter()
        .filter_map(progressive_free_text_key)
    {
        *snapshot_counts.entry(key).or_insert(0) += 1;
    }
    let mut collapsed = Vec::with_capacity(entries.len());
    let mut changed = false;
    let mut index = 0usize;

    while index < entries.len() {
        let Some((prompt, mut text)) = progressive_free_text_prompt(&entries[index]) else {
            collapsed.push(entries[index].clone());
            index += 1;
            continue;
        };
        let initial_text = text.clone();
        let snapshot_seed_count = snapshot_counts.get(&initial_text).copied().unwrap_or(0);

        if let Some(survivor) = raced_two_item_revision_survivor(entries, index, &snapshot_counts) {
            changed = true;
            collapsed.push(entries[survivor].clone());
            index += 2;
            continue;
        }

        let mut survivor = index;
        let mut next = index + 1;
        while next < entries.len() {
            let Some((next_prompt, next_text)) = progressive_free_text_prompt(&entries[next])
            else {
                break;
            };
            if snapshot_counts.contains_key(&next_text)
                || next_prompt.indent != prompt.indent
                || next_prompt.ordered_marker != prompt.ordered_marker
                || next_text.len() <= text.len()
                || !next_text.starts_with(&text)
            {
                break;
            }
            survivor = next;
            text = next_text;
            next += 1;
        }

        // A progressive rewrite is not necessarily a prefix chain. For example,
        // an operator can replace the first half, then finish by combining the
        // replacement with the original tail. With causal raced-projection proof
        // at the caller, three or more contiguous fresh spellings are one line
        // when the final spelling contains every earlier spelling. Stop at the
        // first synthesis; unrelated adjacent prompts remain untouched.
        let mut synthesis_survivor = None;
        let mut revision_texts = entries[index..=survivor]
            .iter()
            .filter_map(progressive_free_text_prompt)
            .map(|(_, revision)| revision)
            .collect::<Vec<_>>();
        let mut candidate = survivor + 1;
        while candidate < entries.len() {
            let Some((candidate_prompt, candidate_text)) =
                progressive_free_text_prompt(&entries[candidate])
            else {
                break;
            };
            if snapshot_counts.contains_key(&candidate_text)
                || candidate_prompt.indent != prompt.indent
                || candidate_prompt.ordered_marker != prompt.ordered_marker
            {
                break;
            }
            revision_texts.push(candidate_text.clone());
            if candidate >= index + 2
                && snapshot_seed_count <= 1
                && revision_texts[..revision_texts.len() - 1]
                    .iter()
                    .all(|revision| progressive_revision_contains(&candidate_text, revision))
            {
                synthesis_survivor = Some(candidate);
                break;
            }
            candidate += 1;
        }

        let progressive_snapshot_chain = survivor >= index + 2;
        let baseline_version_superseded = survivor == index + 1 && snapshot_seed_count == 1;
        if progressive_snapshot_chain || baseline_version_superseded || synthesis_survivor.is_some()
        {
            changed = true;
            survivor = synthesis_survivor.unwrap_or(survivor);
            collapsed.push(entries[survivor].clone());
        } else {
            collapsed.extend(entries[index..=survivor].iter().cloned());
        }
        index = survivor + 1;
    }

    changed.then_some(collapsed)
}

/// Identify the two-row residue left when a raced agent projection retained an
/// earlier spelling after the operator deleted it. This helper is called only by
/// the causally gated raced-projection repair. Requiring a long normalized word
/// prefix keeps short, plausibly independent prompts such as `investigate` and
/// `investigate the timeout` distinct.
fn raced_two_item_revision_survivor(
    entries: &[QueueEntry],
    index: usize,
    snapshot_counts: &std::collections::HashMap<String, usize>,
) -> Option<usize> {
    let (first_prompt, first_text) = progressive_free_text_prompt(entries.get(index)?)?;
    let (second_prompt, second_text) = progressive_free_text_prompt(entries.get(index + 1)?)?;
    if snapshot_counts.contains_key(&first_text)
        || snapshot_counts.contains_key(&second_text)
        || first_prompt.indent != second_prompt.indent
        || first_prompt.ordered_marker != second_prompt.ordered_marker
    {
        return None;
    }

    let first_words = progressive_revision_words(&first_text);
    let second_words = progressive_revision_words(&second_text);
    let shorter_len = first_words.len().min(second_words.len());
    if shorter_len < 8 || first_words.len() == second_words.len() {
        return None;
    }
    let (shorter_words, longer_words) = if first_words.len() < second_words.len() {
        (&first_words, &second_words)
    } else {
        (&second_words, &first_words)
    };
    let word_prefix = shorter_words == &longer_words[..shorter_words.len()];
    // A cut inside the last word (`off` / `offline`) is the same snapshot pair
    // as a whitespace prefix. GH #465.
    let (last, head) = shorter_words.split_last()?;
    let mid_word = head == &longer_words[..head.len()]
        && longer_words.get(head.len()).is_some_and(|aligned| {
            aligned.len() > last.len() && aligned.starts_with(last.as_str())
        });
    if !word_prefix && !mid_word {
        return None;
    }
    Some(if first_words.len() > second_words.len() {
        index
    } else {
        index + 1
    })
}

fn progressive_revision_words(text: &str) -> Vec<String> {
    text.split_whitespace()
        .map(|word| {
            word.trim_matches(|ch: char| !ch.is_alphanumeric())
                .to_lowercase()
        })
        .filter(|word| !word.is_empty())
        .collect()
}

fn progressive_revision_contains(candidate: &str, revision: &str) -> bool {
    let normalize = |text: &str| {
        text.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase()
    };
    let candidate = normalize(candidate);
    let revision = normalize(revision);
    !revision.is_empty() && candidate.contains(&revision)
}

fn progressive_free_text_prompt(entry: &QueueEntry) -> Option<(&QueuePrompt, String)> {
    let QueueEntry::Prompt(prompt) = entry else {
        return None;
    };
    if prompt.multiline
        || dedup_key_for_prompt(prompt).is_some()
        || bare_id_reference_key(prompt).is_some()
    {
        return None;
    }
    let text = strip_priority_markers(&prompt.text).trim_end().to_string();
    (!text.is_empty()).then_some((prompt, text))
}

fn progressive_free_text_key(entry: &QueueEntry) -> Option<String> {
    progressive_free_text_prompt(entry).map(|(_, text)| text)
}

/// The visible lifecycle of a queue entry, projected onto the
/// [`QueueItemLifecycle`] lattice the per-item state machine joins over
/// (`#queuestatemachine2` / `#cgfx`). A `Prompt` is a `Live` head; a `Completed`
/// (struck) entry is the retired `Struck` state. Non-prompt entries have no
/// lifecycle.
fn entry_lifecycle(entry: &QueueEntry) -> Option<QueueItemLifecycle> {
    match entry {
        QueueEntry::Prompt(_) => Some(QueueItemLifecycle::Live),
        QueueEntry::Completed(_) => Some(QueueItemLifecycle::Struck),
        _ => None,
    }
}

/// The structural shape of a prompt-bearing queue head, the discriminator the
/// historical passes used to decide whether a same-identity duplicate is a
/// convergence artifact or intentional authoring. Folded into the convergence
/// key so each shape keeps its own collapse rule and a `do [#id]` directive twin
/// never shares a key with a bare `[#id]` reference of the same id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum HeadShape {
    /// `do [#id]` / `do #id` directive head. Identical twins are intentional
    /// "run it twice"; only pin-variant disagreement collapses
    /// (`dedup_pin_variant_do_heads` / `#qdedupsync`).
    Directive,
    /// Pure `[#id]` / `#id` reference head — always a mirror/replay artifact when
    /// duplicated (`dedup_bare_id_reference_heads` / `#qdup-bare-id`).
    BareReference,
    /// Free-text operator line (`#qauthorder` / `#rt83qflood`) — collapses beyond
    /// snapshot-authored multiplicity.
    FreeText,
}

fn head_shape(prompt: &QueuePrompt) -> HeadShape {
    if dedup_key_for_prompt(prompt).is_some() {
        HeadShape::Directive
    } else if bare_id_reference_key(prompt).is_some() {
        HeadShape::BareReference
    } else {
        HeadShape::FreeText
    }
}

/// Stable, binary-owned identity suffix for repeated live free-text effects.
///
/// The suffix is deliberately part of the queue head text (and therefore of
/// claim / receipt identity), but [`queue_effect_family_identity`] removes it
/// for lifecycle convergence so adding the suffix cannot turn a stale replay
/// into newly-authored work.
pub const QUEUE_EFFECT_ANNOTATION_PREFIX: &str = "⟦effect:";

fn split_queue_effect_projection(
    text: &str,
) -> (
    String,
    Option<usize>,
    Option<agent_doc_element_queue::QueueReportState>,
    Option<String>,
) {
    let without_prompt_id = agent_doc_element_queue::strip_queue_prompt_stable_id_annotation(text);
    let prompt_id = (without_prompt_id != text)
        .then(|| agent_doc_element_queue::queue_prompt_stable_id(text))
        .flatten();
    let trimmed = without_prompt_id.trim_end();
    let (before_state, trailing_state) =
        match agent_doc_element_queue::queue_report_state_annotation(trimmed) {
            Some((range, state)) => (trimmed[..range.start].trim_end(), Some(state)),
            None => (trimmed, None),
        };
    let without_trailing_state = || {
        trailing_state.map_or_else(
            || without_prompt_id.clone(),
            |_| agent_doc_element_queue::strip_queue_report_state_annotation(trimmed).to_string(),
        )
    };
    let Some(before_close) = before_state.strip_suffix('⟧') else {
        return (without_trailing_state(), None, trailing_state, prompt_id);
    };
    let Some((base, raw)) = before_close.rsplit_once(" ⟦effect:") else {
        return (without_trailing_state(), None, trailing_state, prompt_id);
    };
    let Ok(effect) = raw.parse::<usize>() else {
        return (without_trailing_state(), None, trailing_state, prompt_id);
    };
    let base = base.trim_end();
    if base.trim().is_empty() {
        return (without_prompt_id, None, trailing_state, prompt_id);
    }
    // Preflight used to append `⟦effect:N⟧` after an already-rendered report
    // state. Runtime projection then appended the state again because it was no
    // longer trailing, yielding `⟦published⟧ ⟦effect:N⟧ ⟦published⟧`. That
    // binary-owned middle token changed the claim identity, so preflight saw no
    // reported claim and repainted the row as running. Recover that legacy form
    // while keeping the report state canonical and trailing.
    let embedded_state = agent_doc_element_queue::queue_report_state_annotation(base)
        .map(|(range, state)| (base[..range.start].trim_end(), state));
    let (base, state) = match (embedded_state, trailing_state) {
        (Some((base, _)), Some(state)) => (base, Some(state)),
        (Some((base, state)), None) => (base, Some(state)),
        (None, state) => (base, state),
    };
    (base.to_string(), Some(effect), state, prompt_id)
}

pub(crate) fn split_queue_effect_annotation(text: &str) -> (String, Option<usize>) {
    let (base, effect, _, prompt_id) = split_queue_effect_projection(text);
    let base = prompt_id.map_or(base.clone(), |id| {
        render_queue_prompt_id_annotation(&base, &id)
    });
    (base, effect)
}

fn render_queue_prompt_id_annotation(text: &str, id: &str) -> String {
    match text.split_once('\n') {
        Some((head, tail)) => format!("{} [#{id}]\n{tail}", head.trim_end()),
        None => format!("{} [#{id}]", text.trim_end()),
    }
}

/// Render the effect id before the canonical trailing report-state annotation.
///
/// This also repairs the historical `state effect state` form in one pass.
pub fn render_queue_effect_report_state_annotation(
    text: &str,
    state: Option<agent_doc_element_queue::QueueReportState>,
) -> String {
    let (base, effect, _, prompt_id) = split_queue_effect_projection(text);
    let with_effect = effect.map_or_else(
        || base.clone(),
        |effect| {
            format!(
                "{} {QUEUE_EFFECT_ANNOTATION_PREFIX}{effect}⟧",
                base.trim_end()
            )
        },
    );
    let with_prompt_id = prompt_id.map_or(with_effect.clone(), |id| {
        render_queue_prompt_id_annotation(&with_effect, &id)
    });
    agent_doc_element_queue::render_queue_report_state_annotation(&with_prompt_id, state)
}

/// The operator-authored work text of `text` with a trailing binary-owned
/// `⟦effect:N⟧` suffix removed (unchanged when it carries none).
///
/// Two rows share an effect family exactly when their bases normalize equally:
/// `release + publish` and `release + publish ⟦effect:2⟧` are the same authored
/// work at different effect identities. Claim migration uses this to recognize
/// an effect annotation of a claimed row and its text-identical siblings
/// (`#claimrowmigrate`).
pub fn strip_queue_effect_annotation(text: &str) -> String {
    split_queue_effect_annotation(text).0
}

fn queue_effect_family_identity(
    prompt: &QueuePrompt,
) -> agent_doc_element_queue::QueueItemIdentity {
    let (base, _) = split_queue_effect_annotation(&prompt.text);
    agent_doc_element_queue::QueueItemIdentity::from_prompt(
        &agent_doc_element_queue::strip_queue_prompt_stable_id_annotation(&base),
    )
}

/// Give every lawful repeated free-text or nested command effect a stable
/// visible id.
///
/// Existing positive ids are retained. Completed nested-command occurrences
/// reserve an id but are never rewritten; this makes a later text-identical live
/// command distinct from the work that already completed. Missing live ids
/// (including a repeated or zero id) receive the lowest unused positive integer
/// in queue order. A lone annotated survivor keeps its id, so consuming
/// `effect:1` never silently renames `effect:2`. Top-level id-backed heads and
/// multiline heads are untouched.
///
/// This is a one-shot pure projection over one immutable queue cut; it owns no
/// source or reactive lifetime. The preflight convergence effect persists its
/// returned successor with the rest of queue maintenance.
pub fn annotate_duplicate_queue_effects(entries: &[QueueEntry]) -> Option<Vec<QueueEntry>> {
    use agent_doc_element_queue::QueueItemIdentity;

    let mut families = std::collections::HashMap::<QueueItemIdentity, Vec<(usize, bool)>>::new();
    for (index, entry) in entries.iter().enumerate() {
        let (prompt, live) = match entry {
            QueueEntry::Prompt(prompt) => (prompt, true),
            QueueEntry::Completed(prompt) => (prompt, false),
            _ => continue,
        };
        if prompt.multiline {
            continue;
        }
        if !live && !prompt.is_nested() {
            continue;
        }
        // A nested bare `#preset` is contextual work under its parent, not the
        // durable top-level `#id` reference that `from_prompt` sees in
        // isolation. The family key is that parent nest vector, so `#review`
        // under one pull request does not renumber `#review` under another.
        let identity = nested_bare_preset_identity(entries, index)
            .unwrap_or_else(|| queue_effect_family_identity(prompt));
        if matches!(identity, QueueItemIdentity::FreeText(_)) || prompt.is_nested() {
            families.entry(identity).or_default().push((index, live));
        }
    }

    let mut annotated = entries.to_vec();
    let mut changed = false;
    for occurrences in families
        .values()
        .filter(|occurrences| occurrences.len() > 1 && occurrences.iter().any(|(_, live)| *live))
    {
        let mut used = std::collections::HashSet::<usize>::new();
        let mut assignments = Vec::with_capacity(occurrences.len());
        for &(index, _) in occurrences {
            let prompt = match &entries[index] {
                QueueEntry::Prompt(prompt) | QueueEntry::Completed(prompt) => prompt,
                _ => unreachable!("effect-family index must name a prompt"),
            };
            let (_, existing) = split_queue_effect_annotation(&prompt.text);
            assignments.push(existing.filter(|effect| *effect > 0 && used.insert(*effect)));
        }
        let mut next = 1usize;
        for assignment in &mut assignments {
            if assignment.is_some() {
                continue;
            }
            while used.contains(&next) {
                next = next.saturating_add(1);
            }
            *assignment = Some(next);
            used.insert(next);
        }

        for (&(index, live), effect) in occurrences.iter().zip(assignments) {
            if !live {
                continue;
            }
            let QueueEntry::Prompt(prompt) = &entries[index] else {
                unreachable!("live effect-family index must name a live prompt");
            };
            let (base, _, publication_state, prompt_id) =
                split_queue_effect_projection(&prompt.text);
            let effect = effect.expect("every duplicate effect receives an id");
            let with_effect = format!(
                "{} {QUEUE_EFFECT_ANNOTATION_PREFIX}{effect}⟧",
                base.trim_end()
            );
            let with_prompt_id = prompt_id.map_or(with_effect.clone(), |id| {
                render_queue_prompt_id_annotation(&with_effect, &id)
            });
            let text = agent_doc_element_queue::render_queue_report_state_annotation(
                &with_prompt_id,
                publication_state,
            );
            if text != prompt.text {
                changed = true;
                let QueueEntry::Prompt(target) = &mut annotated[index] else {
                    unreachable!("effect-family index must name a live prompt");
                };
                target.text = text;
            }
        }
    }
    changed.then_some(annotated)
}

/// Collapse nested live leaves that are duplicate projections of one canonical
/// prompt, keeping the first row.
///
/// Stable `q-` ids identify physical markdown nodes. A merge/hoist can therefore
/// leave two text-identical leaves under the same parent with different generated
/// ids even though they represent one work item. Those aliases must not become
/// independent queue effects. Explicit `⟦effect:N⟧` annotations remain the
/// authority for genuinely repeated authored work and are never collapsed here.
/// Group parents are also excluded so removing an alias cannot orphan authored
/// descendants.
pub fn collapse_generated_prompt_aliases(entries: &[QueueEntry]) -> Option<Vec<QueueEntry>> {
    let mut seen = std::collections::HashSet::new();
    let mut collapsed = Vec::with_capacity(entries.len());
    let mut changed = false;

    for (index, entry) in entries.iter().enumerate() {
        let alias_key = generated_prompt_alias_identity(entries, index);

        if alias_key.is_some_and(|key| !seen.insert(key)) {
            changed = true;
            continue;
        }
        collapsed.push(entry.clone());
    }

    changed.then_some(collapsed)
}

/// Derivations of one queue entry list, kept per thread and keyed by the
/// exact entries (`#incrementalreconcile`): the row parsers ask for the same
/// rows' identities once per other row and once per dispatched item, which
/// made them cubic in the queue length.
#[derive(Default)]
struct EntriesDerived {
    /// Every row's [`generated_prompt_alias_identity`], and how many rows
    /// share each identity.
    aliases: Option<std::rc::Rc<AliasTable>>,
    /// Each row's [`lineage_claim_text`], once derived.
    lineages: Vec<Option<Option<String>>>,
}

/// Every row's alias identity, and how many rows share each identity.
type AliasTable = (
    Vec<Option<agent_doc_element_queue::QueueItemIdentity>>,
    std::collections::HashMap<agent_doc_element_queue::QueueItemIdentity, usize>,
);

fn entries_derived(entries: &[QueueEntry]) -> std::rc::Rc<std::cell::RefCell<EntriesDerived>> {
    type Shared = std::rc::Rc<std::cell::RefCell<EntriesDerived>>;
    thread_local! {
        static TABLES: std::cell::RefCell<Vec<(Vec<QueueEntry>, Shared)>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }
    // One admission interleaves the blocks of every queue of the current
    // document and of each sibling session document it scans; with four
    // slots those blocks evicted each other and every lineage read rebuilt
    // its block's alias table (`#q-8383c546c6ca`).
    const KEPT: usize = 32;
    TABLES.with(|tables| {
        let mut tables = tables.borrow_mut();
        if let Some(at) = tables
            .iter()
            .position(|(key, _)| key.len() == entries.len() && key.as_slice() == entries)
        {
            let entry = tables.remove(at);
            let shared = entry.1.clone();
            tables.insert(0, entry);
            return shared;
        }
        let shared: Shared = std::rc::Rc::new(std::cell::RefCell::new(EntriesDerived {
            aliases: None,
            lineages: vec![None; entries.len()],
        }));
        tables.insert(0, (entries.to_vec(), shared.clone()));
        tables.truncate(KEPT);
        shared
    })
}

/// Whether the row at `index` has a [`generated_prompt_alias_identity`] that
/// another row of `entries` shares.
fn generated_alias_is_shared(entries: &[QueueEntry], index: usize) -> bool {
    let derived = entries_derived(entries);
    let cached = derived.borrow().aliases.clone();
    let table = match cached {
        Some(table) => table,
        None => {
            // Derived outside the borrow: the identities read other rows.
            let identities = (0..entries.len())
                .map(|at| generated_prompt_alias_identity(entries, at))
                .collect::<Vec<_>>();
            let mut counts = std::collections::HashMap::new();
            for identity in identities.iter().flatten() {
                *counts.entry(identity.clone()).or_insert(0usize) += 1;
            }
            let table = std::rc::Rc::new((identities, counts));
            derived.borrow_mut().aliases = Some(table.clone());
            table
        }
    };
    table
        .0
        .get(index)
        .and_then(Option::as_ref)
        .is_some_and(|identity| table.1.get(identity).copied().unwrap_or(0) > 1)
}

/// Canonical lifecycle identity for a generated-id nested projection alias.
/// Explicit repeated effects and parent/group rows intentionally return `None`.
pub fn generated_prompt_alias_identity(
    entries: &[QueueEntry],
    index: usize,
) -> Option<agent_doc_element_queue::QueueItemIdentity> {
    let QueueEntry::Prompt(prompt) = entries.get(index)? else {
        return None;
    };
    if !prompt.is_nested()
        || prompt.multiline
        || entry_is_group_parent(entries, index)
        || split_queue_effect_annotation(&prompt.text).1.is_some()
        || agent_doc_element_queue::queue_prompt_stable_id(&prompt.text).is_none()
    {
        return None;
    }
    let bare = strip_in_progress_marker(prompt.text.trim());
    let semantic = agent_doc_element_queue::strip_queue_prompt_stable_id_annotation(&bare);
    if semantic == bare {
        return None;
    }
    let lineage = nest_vector_claim_at(entries, index, &semantic)?;
    Some(agent_doc_element_queue::QueueItemIdentity::FreeText(
        agent_doc_element_queue::normalize_multiline_dedup_text(&lineage),
    ))
}

/// Parent-scoped lifecycle identity of a nested bare `#preset`.
///
/// `QueueItemIdentity::from_prompt("#review")` is the durable id `review`.
/// Under a pull-request parent that tag is the leaf's own work, so a struck
/// `#review` under one request must not retire `#review` under another. The
/// key is the effect-stripped nest vector. A tracked `do [#id]` / `[#id]`, a
/// preset with arguments, a top-level row, and a parentless leaf stay on the
/// row-local identity.
fn nested_bare_preset_identity(
    entries: &[QueueEntry],
    index: usize,
) -> Option<agent_doc_element_queue::QueueItemIdentity> {
    let prompt = prompt_of(entries.get(index)?)?;
    if !prompt.is_nested() || prompt.multiline {
        return None;
    }
    let work = nest_row_work_text(&prompt.text);
    if work.trim().is_empty() || row_is_tracked_directive(&work) {
        return None;
    }
    let head = agent_doc_element_queue::subprompts::head_without_subprompts(&work);
    let first = head.lines().next().unwrap_or("").trim();
    bare_id_reference_key(&QueuePrompt {
        note: None,
        text: first.to_string(),
        multiline: false,
        indent: 0,
        ordered_marker: None,
    })?;
    let lineage = nest_vector_at(entries, index, &prompt.text)?;
    Some(agent_doc_element_queue::QueueItemIdentity::FreeText(
        agent_doc_element_queue::normalize_multiline_dedup_text(&lineage),
    ))
}

fn queue_lifecycle_identity_at(
    entries: &[QueueEntry],
    index: usize,
) -> Option<agent_doc_element_queue::QueueItemIdentity> {
    nested_bare_preset_identity(entries, index).or_else(|| queue_item_identity(entries.get(index)?))
}

/// Full convergence key: durable identity, head shape, and visible lifecycle.
///
/// - **Identity** is exactly [`QueueItemIdentity::from_prompt`] (id-backed heads
///   collapse every pin/prefix variant onto the durable id; free-text keys on
///   normalized text) — the single dedup key the four historical ad-hoc passes
///   each re-derived a partial version of. A nested bare `#preset` is the
///   exception: its identity is the parent nest vector
///   ([`nested_bare_preset_identity`]), not the bare tag.
/// - **Shape** keeps each head shape's collapse rule independent, matching the
///   original pass separation (directive twins are intentional; bare references
///   and free-text re-emits collapse). A parent-scoped `#preset` converges as
///   free text.
/// - **Lifecycle** partitions live vs struck so a genuine "in progress" + "done"
///   pair of the same work survives, while snapshot/current struck evidence still
///   dominates stale live re-emits for the same identity.
///
/// Returns `None` for non-prompt entries (fences, presets, dispatch, freeform),
/// which convergence leaves untouched.
type ConvergenceKey = (
    agent_doc_element_queue::QueueItemIdentity,
    HeadShape,
    QueueItemLifecycle,
);

fn convergence_identity_at(entries: &[QueueEntry], index: usize) -> Option<ConvergenceKey> {
    let entry = entries.get(index)?;
    let prompt = match entry {
        QueueEntry::Prompt(p) | QueueEntry::Completed(p) => p,
        _ => return None,
    };
    let lifecycle = entry_lifecycle(entry)?;
    if let Some(identity) = nested_bare_preset_identity(entries, index) {
        return Some((identity, HeadShape::FreeText, lifecycle));
    }
    // Effect ids distinguish exact claim/receipt targets but not authored
    // multiplicity. Otherwise a replay could append a fresh id and evade the
    // snapshot allowance that guards intentional duplicates.
    let identity = match head_shape(prompt) {
        HeadShape::FreeText => queue_effect_family_identity(prompt),
        _ => agent_doc_element_queue::QueueItemIdentity::from_prompt(&prompt.text),
    };
    Some((identity, head_shape(prompt), lifecycle))
}

fn queue_item_identity(entry: &QueueEntry) -> Option<agent_doc_element_queue::QueueItemIdentity> {
    let prompt = match entry {
        QueueEntry::Prompt(p) | QueueEntry::Completed(p) => p,
        _ => return None,
    };
    Some(agent_doc_element_queue::QueueItemIdentity::from_prompt(
        &prompt.text,
    ))
}

/// Whether an editor insertion can prove a repeated live occurrence.
///
/// Top-level id-backed rows are replay-ambiguous: a CRDT/editor mirror of an
/// existing `do [#id]` or `[#id]` row is byte-identical to an intentional
/// repeat. Their multiplicity therefore comes only from the committed
/// snapshot. Nested commands and top-level free text remain eligible because
/// their separately-addressable effect projection preserves authored repeats.
fn operator_repeat_authorship_eligible(entry: &QueueEntry) -> bool {
    let QueueEntry::Prompt(prompt) = entry else {
        return false;
    };
    prompt.indent > 0
        || matches!(
            queue_item_identity(entry),
            Some(agent_doc_element_queue::QueueItemIdentity::FreeText(_))
        )
}

fn snapshot_struck_representatives(
    snapshot_entries: &[QueueEntry],
) -> std::collections::HashMap<agent_doc_element_queue::QueueItemIdentity, QueueEntry> {
    let mut struck = std::collections::HashMap::new();
    for (index, entry) in snapshot_entries.iter().enumerate() {
        if !matches!(entry, QueueEntry::Completed(_)) {
            continue;
        }
        if let Some(identity) = queue_lifecycle_identity_at(snapshot_entries, index) {
            struck.entry(identity).or_insert_with(|| entry.clone());
        }
    }
    struck
}

fn current_struck_identities(
    entries: &[QueueEntry],
) -> std::collections::HashSet<agent_doc_element_queue::QueueItemIdentity> {
    entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| matches!(entry, QueueEntry::Completed(_)))
        .filter_map(|(index, _)| queue_lifecycle_identity_at(entries, index))
        .collect()
}

/// `true` when two same-identity `do [#id]` directive heads are *textually
/// identical* (modulo the in-progress marker) and therefore an intentional
/// "run it twice" queue authoring (`#queue-dedup-destroys-intentional-duplicates`),
/// not a convergence artifact. Free-text and bare-`[#id]` reference heads are
/// never intentional duplicates — a repeated prose line / bare reference is
/// always a mirror/replay artifact — so this only guards the `do [#id]` shape.
fn is_intentional_directive_twin(a: &QueuePrompt, b: &QueuePrompt) -> bool {
    let a_id = dedup_key_for_prompt(a);
    let b_id = dedup_key_for_prompt(b);
    match (a_id, b_id) {
        (Some(ai), Some(bi)) if ai == bi => {
            strip_in_progress_marker(&a.text) == strip_in_progress_marker(&b.text)
        }
        _ => false,
    }
}

/// Strongest pin marker observed across a group of same-identity `do [#id]`
/// heads, used to choose the survivor's rendered text when collapsing
/// pin-variant duplicates (`#qdedupsync` / `#pushpinaccum`). Operator pin beats
/// agent pin beats bare; ties keep the earliest member's text.
fn strongest_pin_text<'a>(texts: &[&'a str]) -> &'a str {
    texts
        .iter()
        .enumerate()
        .max_by(|(ia, a), (ib, b)| {
            do_head_priority_rank(a)
                .cmp(&do_head_priority_rank(b))
                .then_with(|| ib.cmp(ia))
        })
        .map(|(_, t)| *t)
        .expect("group is non-empty")
}

/// **Unified, state-machine-driven queue convergence (`#queuestatemachine2` /
/// `#cgfx`).**
///
/// This is the single authoritative convergence pass that replaces the pile of
/// independent best-effort dedup normalizers
/// (`dedup_bare_id_reference_heads`, `dedup_pin_variant_do_heads`,
/// `dedup_free_text_heads`, `dedup_live_prompts`) — each of which patched one
/// duplication shape after the fact. Instead of "append then dedup," it drives
/// each **durable head identity** ([`QueueItemIdentity`]) to its lawful state:
/// re-injecting an identity that already has a lawful representative in this
/// convergence is a **no-op transition**, so a stale-CRDT / supervisor re-emit
/// cannot create a visible duplicate. Duplication is structurally impossible,
/// not patched.
///
/// ## How each historical pass becomes a transition guard
///
/// - **bare-id mirror dups** (`#qdup-bare-id` / `dedup_bare_id_reference_heads`)
///   and **free-text re-emit** (`#qauthorder` / `dedup_free_text_heads`,
///   including the `#rt83qflood` multiline phantom-pin flood): a re-sighting of
///   an identity already kept *beyond its authored multiplicity* is a hold (no
///   advance) → dropped. The authored multiplicity comes from `snapshot_entries`
///   exactly as `dedup_free_text_heads` computed it, so an intentionally
///   double-authored line keeps its count.
/// - **pin-variant dups** (`#qdedupsync` / `#pushpinaccum` /
///   `dedup_pin_variant_do_heads`): a same-id `do [#id]` group whose members
///   disagree on the pin prefix collapses to one survivor at the earliest slot,
///   rendered with the strongest pin observed — *unless* the members are
///   textually identical, which stays as intentional "run it twice."
/// - **live-prompt id dups** (`dedup_live_prompts`): subsumed — an id-backed
///   identity beyond its authored multiplicity holds and is dropped.
///
/// ## Preserved invariants
///
/// - **Operator-authored position-lock** (`#queue-operator-pin-position-lock` /
///   `#qauthorder`): convergence never reorders. The survivor of each identity
///   group is kept at the group's **earliest** position, and every non-prompt
///   entry stays in place, so `sort_prompts_by_priority`'s later position-lock
///   sees the same slots. This convergence never reorders: besides subtraction,
///   it rewrites only a pin-variant survivor or appends a stable effect id to
///   lawful repeated free text. It is the `Authored` state's
///   position property carried across the dedup.
/// - **Intentional duplicates** (`#queue-dedup-destroys-intentional-duplicates`
///   / `#qdedup-directive-twin`): identical `do [#id]` directive twins survive
///   **only up to their snapshot-authored multiplicity** — the same rule as
///   free-text and bare-reference heads. A twin beyond the committed count is a
///   re-emit artifact (CRDT live-edit duplication) and collapses. An unbounded
///   directive allowance previously let a byte-identical CRDT re-emit twin
///   masquerade as intentional and survive forever ("you restored the queue
///   items I deleted").
/// - **Live vs struck**: a genuine live + struck pair can survive when the
///   current queue authored both, but terminal evidence from the snapshot/current
///   queue is monotonic (`Live < Struck`). A stale live re-emit of an already
///   struck identity is rewritten to the struck representative (or dropped when a
///   struck representative is already present), so a stale editor buffer cannot
///   resurrect a retired queue head.
///
/// Returns `Some(converged)` when anything changed, `None` when the queue is
/// already at its lawful fixpoint (idempotent — safe every cycle). Driving the
/// output through this function again is a guaranteed no-op (the idempotence
/// property `#cgfx` proves).
pub fn converge_queue_via_lifecycle(
    entries: &[QueueEntry],
    snapshot_entries: &[QueueEntry],
    deleted_directive_ids: &std::collections::HashSet<String>,
) -> Option<Vec<QueueEntry>> {
    converge_queue_via_lifecycle_with_operator_evidence(
        entries,
        snapshot_entries,
        deleted_directive_ids,
        &std::collections::HashSet::new(),
        &std::collections::HashMap::new(),
    )
}

/// Identities the operator's OWN captured editor ops re-armed (`#unstrikelost`).
///
/// `operator_entries` is the queue the durable operator-op epoch replays to from
/// the snapshot base (`replay_editor_ops(snapshot, ops)`), so it contains only
/// operator keystrokes — never a stale editor buffer or agent projection. An
/// identity the snapshot holds struck (`Completed`) that is live (`Prompt`) in
/// that operator replay was un-struck or re-typed by the operator. That is a
/// deliberate re-arm, not the stale live re-emit `#qeditdupguard` retires.
pub fn operator_rearmed_queue_identities(
    snapshot_entries: &[QueueEntry],
    operator_entries: &[QueueEntry],
) -> std::collections::HashSet<agent_doc_element_queue::QueueItemIdentity> {
    let snapshot_struck = snapshot_struck_representatives(snapshot_entries);
    operator_entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| matches!(entry, QueueEntry::Prompt(_)))
        .filter_map(|(index, _)| queue_lifecycle_identity_at(operator_entries, index))
        .filter(|identity| snapshot_struck.contains_key(identity))
        .collect()
}

/// Live queue identities the committed snapshot holds struck
/// (`#unstrikelost`, unreadable evidence).
///
/// These are exactly the heads whose fate in
/// [`converge_queue_via_lifecycle_with_operator_rearmed`] depends on operator
/// re-arm evidence: without it, snapshot-struck dominance (`#qeditdupguard`)
/// re-strikes them; with it (`#unstrikelost`), they stay live. When this set is
/// empty the evidence cannot change the outcome and need not be read; when it
/// is not, a caller that cannot read the evidence must not converge at all —
/// "unreadable" is not "absent".
pub fn live_snapshot_struck_identities(
    entries: &[QueueEntry],
    snapshot_entries: &[QueueEntry],
) -> std::collections::HashSet<agent_doc_element_queue::QueueItemIdentity> {
    let snapshot_struck = snapshot_struck_representatives(snapshot_entries);
    if snapshot_struck.is_empty() {
        return std::collections::HashSet::new();
    }
    entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| matches!(entry, QueueEntry::Prompt(_)))
        .filter_map(|(index, _)| queue_lifecycle_identity_at(entries, index))
        .filter(|identity| snapshot_struck.contains_key(identity))
        .collect()
}

enum SnapshotLifecycleMatch {
    Absent,
    Unique(agent_doc_element_queue::QueueItemIdentity),
    Ambiguous,
}

/// Map a parentless inserted fragment onto the one snapshot row whose row-local
/// identity matches. A nested bare `#preset` fragment has no ancestor of its
/// own, so the snapshot parent supplies the lifecycle identity. Several
/// different parents are not evidence for any of them.
fn matching_snapshot_lifecycle_identity(
    snapshot_entries: &[QueueEntry],
    local: &agent_doc_element_queue::QueueItemIdentity,
    completed: bool,
) -> SnapshotLifecycleMatch {
    let mut matched = None;
    for (index, entry) in snapshot_entries.iter().enumerate() {
        let kind_ok = if completed {
            matches!(entry, QueueEntry::Completed(_))
        } else {
            matches!(entry, QueueEntry::Prompt(_))
        };
        if !kind_ok || queue_item_identity(entry).as_ref() != Some(local) {
            continue;
        }
        let Some(lifecycle) = queue_lifecycle_identity_at(snapshot_entries, index) else {
            continue;
        };
        match &matched {
            None => matched = Some(lifecycle),
            Some(existing) if existing == &lifecycle => {}
            Some(_) => return SnapshotLifecycleMatch::Ambiguous,
        }
    }
    match matched {
        Some(identity) => SnapshotLifecycleMatch::Unique(identity),
        None => SnapshotLifecycleMatch::Absent,
    }
}

fn operator_fragment_lifecycle_identity(
    snapshot_entries: &[QueueEntry],
    fragment_entries: &[QueueEntry],
    index: usize,
    completed: bool,
) -> Option<agent_doc_element_queue::QueueItemIdentity> {
    if let Some(identity) = nested_bare_preset_identity(fragment_entries, index) {
        return Some(identity);
    }
    let local = queue_item_identity(fragment_entries.get(index)?)?;
    match matching_snapshot_lifecycle_identity(snapshot_entries, &local, completed) {
        SnapshotLifecycleMatch::Unique(identity) => Some(identity),
        SnapshotLifecycleMatch::Absent => Some(local),
        SnapshotLifecycleMatch::Ambiguous => None,
    }
}

/// Snapshot-struck identities the operator RE-TYPED as a fresh live line
/// (`#retypestruck`).
///
/// `inserted_runs` is the text the operator's own editor ops inserted (see
/// `agent_doc_merge::crdt::editor_ops_inserted_runs`); it needs no base, so it
/// still proves authorship when the editor-op epoch was captured against a text
/// other than the committed snapshot, which is exactly when
/// [`operator_rearmed_queue_identities`] has no replay to inspect. A whole line
/// of typed text whose queue identity the snapshot holds struck is a new request
/// for the same work (`release + publish` again), not a stale re-emit: a stale
/// editor flush is never recorded as operator keystrokes. Struck (`~~`) lines
/// and partial lines typed into existing text are not evidence.
///
/// A nested bare `#preset` run has no parent of its own. When several snapshot
/// parents share that tag, this function returns nothing for it;
/// [`operator_retyped_queue_identities_with_live`] uses the live queue to name
/// the one contested parent.
pub fn operator_retyped_queue_identities(
    snapshot_entries: &[QueueEntry],
    inserted_runs: &[String],
) -> std::collections::HashSet<agent_doc_element_queue::QueueItemIdentity> {
    let snapshot_struck = snapshot_struck_representatives(snapshot_entries);
    if snapshot_struck.is_empty() {
        return std::collections::HashSet::new();
    }
    let mut retyped = std::collections::HashSet::new();
    for run in inserted_runs {
        for line in run.lines() {
            let line = line.trim();
            if line.is_empty() || line.contains("~~") {
                continue;
            }
            let Ok(entries) = parse_fragment(line) else {
                continue;
            };
            for (index, entry) in entries.iter().enumerate() {
                if let QueueEntry::Prompt(_) = entry
                    && let Some(identity) = operator_fragment_lifecycle_identity(
                        snapshot_entries,
                        &entries,
                        index,
                        true,
                    )
                    && snapshot_struck.contains_key(&identity)
                {
                    retyped.insert(identity);
                }
            }
        }
    }
    retyped
}

/// [`operator_retyped_queue_identities`] plus a live-queue placement for a
/// parentless nested `#preset` (`#retypestruck`).
///
/// The inserted run is only `  - #review`. Several struck copies make that
/// fragment ambiguous, so the parentless pass refuses every parent and
/// snapshot-struck dominance then deletes the new live child or rewrites it to
/// a struck representative. The live queue names the parent: re-arm the one
/// snapshot-struck identity that is live there. Several contested parents are
/// still not evidence — a stale buffer must not resurrect every struck
/// `#review`. An indented run is required so a top-level `- #review` cannot
/// re-arm a nested row.
pub fn operator_retyped_queue_identities_with_live(
    snapshot_entries: &[QueueEntry],
    live_entries: &[QueueEntry],
    inserted_runs: &[String],
) -> std::collections::HashSet<agent_doc_element_queue::QueueItemIdentity> {
    let mut retyped = operator_retyped_queue_identities(snapshot_entries, inserted_runs);
    if live_entries.is_empty() {
        return retyped;
    }
    let snapshot_struck = snapshot_struck_representatives(snapshot_entries);
    if snapshot_struck.is_empty() {
        return retyped;
    }
    let live_struck = current_struck_identities(live_entries);
    for run in inserted_runs {
        for line in run.lines() {
            let nested_insert = line.starts_with(' ') || line.starts_with('\t');
            let line = line.trim();
            if !nested_insert || line.is_empty() || line.contains("~~") {
                continue;
            }
            let Ok(entries) = parse_fragment(line) else {
                continue;
            };
            for entry in &entries {
                let QueueEntry::Prompt(prompt) = entry else {
                    continue;
                };
                if prompt.multiline
                    || row_is_tracked_directive(&prompt.text)
                    || bare_id_reference_key(prompt).is_none()
                {
                    continue;
                }
                let Some(local) = queue_item_identity(entry) else {
                    continue;
                };
                if !matches!(
                    matching_snapshot_lifecycle_identity(snapshot_entries, &local, true),
                    SnapshotLifecycleMatch::Ambiguous
                ) {
                    continue;
                }
                let mut contested = Vec::new();
                for (live_index, live) in live_entries.iter().enumerate() {
                    if !matches!(live, QueueEntry::Prompt(_))
                        || queue_item_identity(live).as_ref() != Some(&local)
                    {
                        continue;
                    }
                    let Some(identity) = queue_lifecycle_identity_at(live_entries, live_index)
                    else {
                        continue;
                    };
                    if snapshot_struck.contains_key(&identity) && !contested.contains(&identity) {
                        contested.push(identity);
                    }
                }
                let chosen = if contested.len() == 1 {
                    contested.pop()
                } else {
                    let mut added_beside_strike = contested
                        .into_iter()
                        .filter(|identity| live_struck.contains(identity))
                        .collect::<Vec<_>>();
                    if added_beside_strike.len() == 1 {
                        added_beside_strike.pop()
                    } else {
                        None
                    }
                };
                if let Some(identity) = chosen {
                    retyped.insert(identity);
                }
            }
        }
    }
    retyped
}

/// Additional live occurrences the operator authored by inserting a whole queue
/// row whose identity is already live in the committed snapshot
/// (`#repeatpromptauthorship`).
///
/// The inserted runs come from the durable editor-op epoch, so a stale replica
/// flush cannot create this allowance. Each parsed prompt row contributes one
/// occurrence: typing the same row twice intentionally permits two repeats, but
/// an unrelated line, a fragment, or a struck row permits none. The allowance
/// is consumed only when current live multiplicity actually exceeds the
/// snapshot in [`converge_queue_via_lifecycle_with_operator_evidence`].
pub fn operator_repeated_queue_identity_allowances(
    snapshot_entries: &[QueueEntry],
    inserted_runs: &[String],
) -> std::collections::HashMap<agent_doc_element_queue::QueueItemIdentity, usize> {
    let snapshot_live = snapshot_entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| operator_repeat_authorship_eligible(entry))
        .filter_map(|(index, _)| queue_lifecycle_identity_at(snapshot_entries, index))
        .collect::<std::collections::HashSet<_>>();
    if snapshot_live.is_empty() {
        return std::collections::HashMap::new();
    }

    let mut allowances = std::collections::HashMap::new();
    for run in inserted_runs {
        for line in run.lines() {
            let line = line.trim_end();
            if line.trim().is_empty() || line.contains("~~") {
                continue;
            }
            let Ok(entries) = parse_fragment(line) else {
                continue;
            };
            for (index, entry) in entries.iter().enumerate() {
                if operator_repeat_authorship_eligible(entry)
                    && let Some(identity) = operator_fragment_lifecycle_identity(
                        snapshot_entries,
                        &entries,
                        index,
                        false,
                    )
                    && snapshot_live.contains(&identity)
                {
                    *allowances.entry(identity).or_insert(0) += 1;
                }
            }
        }
    }
    allowances
}

/// Live identities whose current multiplicity exceeds the committed snapshot
/// and therefore needs operator authorship evidence before convergence may keep
/// every copy (`#repeatpromptauthorship`).
pub fn live_snapshot_multiplicity_excess_identities(
    entries: &[QueueEntry],
    snapshot_entries: &[QueueEntry],
) -> std::collections::HashSet<agent_doc_element_queue::QueueItemIdentity> {
    let counts = |source: &[QueueEntry]| {
        let mut counts = std::collections::HashMap::<ConvergenceKey, usize>::new();
        for (index, entry) in source.iter().enumerate() {
            if operator_repeat_authorship_eligible(entry)
                && let Some(key) = convergence_identity_at(source, index)
                && key.2 == QueueItemLifecycle::Live
            {
                *counts.entry(key).or_insert(0) += 1;
            }
        }
        counts
    };
    let snapshot = counts(snapshot_entries);
    counts(entries)
        .into_iter()
        .filter_map(|(key, current)| {
            let authored = snapshot.get(&key).copied().unwrap_or(0).max(1);
            (current > authored).then_some(key.0)
        })
        .collect()
}

/// [`converge_queue_via_lifecycle`] with operator re-arm evidence
/// (`#unstrikelost`). Snapshot-struck dominance (`#qeditdupguard`) still
/// rewrites a stale live re-emit back to its struck representative, EXCEPT for
/// an identity in `operator_rearmed` (see
/// [`operator_rearmed_queue_identities`]): the operator's own ops un-struck it,
/// so the live head is the operator's current intent and must survive every
/// maintenance pass and closeout that did not answer it.
pub fn converge_queue_via_lifecycle_with_operator_rearmed(
    entries: &[QueueEntry],
    snapshot_entries: &[QueueEntry],
    deleted_directive_ids: &std::collections::HashSet<String>,
    operator_rearmed: &std::collections::HashSet<agent_doc_element_queue::QueueItemIdentity>,
) -> Option<Vec<QueueEntry>> {
    converge_queue_via_lifecycle_with_operator_evidence(
        entries,
        snapshot_entries,
        deleted_directive_ids,
        operator_rearmed,
        &std::collections::HashMap::new(),
    )
}

/// Queue lifecycle convergence with durable operator authorship evidence.
///
/// `operator_repeat_allowances` adds exactly the number of whole-row repeats
/// captured from operator editor ops. It never changes struck dominance and it
/// never grants an identity absent from the snapshot; it only raises the live
/// snapshot multiplicity ceiling before duplicate-effect annotation assigns
/// each surviving occurrence its stable identity.
pub fn converge_queue_via_lifecycle_with_operator_evidence(
    entries: &[QueueEntry],
    snapshot_entries: &[QueueEntry],
    deleted_directive_ids: &std::collections::HashSet<String>,
    operator_rearmed: &std::collections::HashSet<agent_doc_element_queue::QueueItemIdentity>,
    operator_repeat_allowances: &std::collections::HashMap<
        agent_doc_element_queue::QueueItemIdentity,
        usize,
    >,
) -> Option<Vec<QueueEntry>> {
    use agent_doc_element_queue::{QueueItemEvent, QueueItemMachine, QueueItemState};

    let mut snapshot_struck = snapshot_struck_representatives(snapshot_entries);
    snapshot_struck.retain(|identity, _| !operator_rearmed.contains(identity));
    let current_struck = current_struck_identities(entries);
    let mut injected_snapshot_struck =
        std::collections::HashSet::<agent_doc_element_queue::QueueItemIdentity>::new();
    // `#queuefreetextdup`: live copies the snapshot itself holds beside a struck
    // copy of the same identity are authored repeats (a scheduling FIFO's "run it
    // again"), not stale re-emits of the struck one.
    let mut snapshot_live_allowance =
        std::collections::HashMap::<agent_doc_element_queue::QueueItemIdentity, usize>::new();
    for (index, entry) in snapshot_entries.iter().enumerate() {
        if let QueueEntry::Prompt(_) = entry
            && let Some(identity) = queue_lifecycle_identity_at(snapshot_entries, index)
        {
            *snapshot_live_allowance.entry(identity).or_insert(0) += 1;
        }
    }
    let mut lifecycle_changed = false;
    let mut entries_for_convergence = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        // `#qstruckbaredup`: a concurrent editor/closeout merge can preserve the
        // operator's just-typed bare queue line as tolerant `Freeform` while the
        // queue projection inserts and later strikes the actionable `- ...`
        // form. `Freeform` is deliberately outside the lifecycle machine, so
        // without this bridge the same answered prose survives immediately
        // below its `#ftstrike` tombstone and is served again. A current struck
        // free-text identity is terminal evidence; discard only an exact
        // normalized bare duplicate. Unrelated contamination remains verbatim.
        if let QueueEntry::Freeform(line) = entry {
            let identity = agent_doc_element_queue::QueueItemIdentity::from_prompt(line);
            if matches!(
                identity,
                agent_doc_element_queue::QueueItemIdentity::FreeText(_)
            ) && current_struck.contains(&identity)
            {
                lifecycle_changed = true;
                continue;
            }
        }
        if let QueueEntry::Prompt(_) = entry
            && let Some(identity) = queue_lifecycle_identity_at(entries, index)
            && let Some(struck_entry) = snapshot_struck.get(&identity)
        {
            let represented =
                current_struck.contains(&identity) || injected_snapshot_struck.contains(&identity);
            if represented {
                if let Some(allowance) = snapshot_live_allowance.get_mut(&identity)
                    && *allowance > 0
                {
                    // An authored live repeat below its struck first copy stays live.
                    *allowance -= 1;
                    entries_for_convergence.push(entry.clone());
                    continue;
                }
                // A struck copy already carries the terminal state; a live copy
                // beyond the authored repeats is a stale re-emit and disappears.
                lifecycle_changed = true;
                continue;
            }
            lifecycle_changed = true;
            injected_snapshot_struck.insert(identity);
            entries_for_convergence.push(struck_entry.clone());
            continue;
        }
        entries_for_convergence.push(entry.clone());
    }
    let entries = entries_for_convergence;

    // Authored multiplicity per (identity, lifecycle): how many copies the
    // operator committed in the snapshot. A given identity may lawfully appear
    // that many times; at least one copy is always allowed even for an identity
    // absent from the snapshot (a freshly-authored line / freshly-mirrored head).
    // This is exactly `dedup_free_text_heads`'s snapshot-authored-count guard,
    // now applied uniformly to every identity shape.
    let mut authored: std::collections::HashMap<_, usize> = std::collections::HashMap::new();
    for (index, _) in snapshot_entries.iter().enumerate() {
        if let Some(key) = convergence_identity_at(snapshot_entries, index) {
            *authored.entry(key).or_insert(0) += 1;
        }
    }

    // First pass: group same-identity prompt indices to detect pin-variant
    // `do [#id]` groups whose survivor needs a text rewrite. The later effect-id
    // projection can annotate lawful repeated free text; this pass rewrites only
    // id-backed directive groups.
    let mut id_groups: std::collections::HashMap<String, Vec<usize>> =
        std::collections::HashMap::new();
    for (idx, entry) in entries.iter().enumerate() {
        if let QueueEntry::Prompt(p) = entry
            && let Some(id) = dedup_key_for_prompt(p)
        {
            id_groups.entry(id).or_default().push(idx);
        }
    }
    // For each id group with >1 member that are NOT all identical: the survivor
    // (earliest member) should render the strongest-pin variant. Maps the
    // earliest index → rewritten text. Identical twins are left untouched
    // (intentional "run it twice"). A pin-variant group is force-collapsed to a
    // single survivor (its identity's allowed multiplicity is capped at 1)
    // regardless of snapshot count — a pin disagreement is always the
    // accumulation artifact `dedup_pin_variant_do_heads` targeted, never
    // intentional.
    let mut survivor_text: std::collections::HashMap<usize, String> =
        std::collections::HashMap::new();
    let mut pin_collapse_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (id, idxs) in &id_groups {
        if idxs.len() < 2 {
            continue;
        }
        let prompt_at = |i: usize| match &entries[i] {
            QueueEntry::Prompt(p) => p,
            _ => unreachable!("id group index points at a Prompt"),
        };
        let first = prompt_at(idxs[0]);
        if idxs
            .iter()
            .all(|&i| is_intentional_directive_twin(first, prompt_at(i)))
        {
            continue; // all identical — intentional duplicate, never collapse
        }
        let texts: Vec<&str> = idxs.iter().map(|&i| prompt_at(i).text.as_str()).collect();
        survivor_text.insert(idxs[0], strongest_pin_text(&texts).to_string());
        pin_collapse_ids.insert(id.clone());
    }

    // Cross-shape subsumption (`#brtc` / `#queuestatemachine3`): an actionable
    // live `do [#id]` **directive** head subsumes a pure bare `[#id]` / `#id`
    // **reference** of the SAME id — the bare reference is always a mirror/replay
    // artifact (`#qdup-bare-id`) and adds nothing once the directive that does the
    // work is present. The legacy `dedup_bare_id_reference_heads` only collapsed
    // bare references against other bare references, so a directive + reference of
    // one id used to coexist; unifying by *identity* (the whole point of `#cgfx`)
    // means the reference collapses into the directive. This is what lets a
    // re-emit storm converge to exactly ONE visible item per identity.
    let directive_ids: std::collections::HashSet<String> = entries
        .iter()
        .filter_map(|entry| match entry {
            QueueEntry::Prompt(p) => dedup_key_for_prompt(p),
            _ => None,
        })
        .collect();

    // Second pass: drive the lifecycle SM per identity, dropping re-emits beyond
    // the authored multiplicity. The SM makes the no-op explicit — re-sighting an
    // already-kept identity is `OperatorAuthored`/`BacklogMirrored` against an
    // already-advanced state, which holds (no advance), so the copy is dropped.
    // `#stategraphjoin`: one scope for this convergence pass, so the per-identity
    // machines are cells in ONE graph instead of a private context per identity. The
    // scope is dropped with the pass, which is exactly the lifetime these machines
    // have — teardown is the scope, not a separate cleanup step.
    let scope = agent_doc_state_scope::DocumentScope::new();
    let mut machines: std::collections::HashMap<_, QueueItemMachine> =
        std::collections::HashMap::new();
    let mut kept_count: std::collections::HashMap<_, usize> = std::collections::HashMap::new();
    let mut converged = Vec::with_capacity(entries.len());
    let mut changed = lifecycle_changed;

    for (idx, entry) in entries.iter().enumerate() {
        let Some(key) = convergence_identity_at(&entries, idx) else {
            // Non-prompt entry (fence / preset / dispatch / freeform): position-
            // and content-stable, never a convergence target.
            converged.push(entry.clone());
            continue;
        };

        let (identity, shape, lifecycle) = (&key.0, key.1, key.2);

        // The first sighting of an identity authors/mirrors it; the genesis
        // event for a struck copy is the struck terminal so a re-emit cannot
        // un-retire it (mirrors the CRDT `Struck` lattice join).
        let genesis_event = match lifecycle {
            QueueItemLifecycle::Live => {
                if identity.is_id_backed() {
                    QueueItemEvent::BacklogMirrored
                } else {
                    QueueItemEvent::OperatorAuthored
                }
            }
            QueueItemLifecycle::Struck => QueueItemEvent::StruckThrough,
        };

        // Lawful multiplicity for this key (how many copies survive):
        // - A pin-variant `do [#id]` group collapses to exactly one survivor
        //   regardless of snapshot count (`#qdedupsync` / `#pushpinaccum`).
        // - EVERY live identity — free-text, bare reference, AND `do [#id]`
        //   directive — is capped at its snapshot-authored multiplicity (min 1)
        //   — `#qdup-bare-id` / `#qauthorder` / `#rt83qflood`. A `do [#id]`
        //   directive twin counts as intentional "run it twice"
        //   (`#queue-dedup-destroys-intentional-duplicates`) ONLY when the
        //   operator committed that multiplicity in the snapshot. The directive
        //   shape used to get an UNBOUNDED allowance (`usize::MAX`), which let a
        //   CRDT live-edit re-emit inject a byte-identical twin that masqueraded
        //   as intentional and was never collapsed — the `#qcellmerge`
        //   duplication the operator hit as "you restored the queue items I
        //   deleted." Capping at the authored count keeps a genuinely
        //   double-authored id while collapsing a re-emit twin, exactly as
        //   free-text/bare-reference already converge (`#qdedup-directive-twin`).
        // A bare `[#id]` reference subsumed by a live directive of the same id is
        // never kept — its lawful multiplicity is zero (`#brtc` cross-shape
        // subsumption above).
        let subsumed_by_directive = matches!(
            (shape, identity, lifecycle),
            (
                HeadShape::BareReference,
                agent_doc_element_queue::QueueItemIdentity::Id(id),
                QueueItemLifecycle::Live,
            ) if directive_ids.contains(id)
        );
        let pin_collapsing = matches!(
            identity,
            agent_doc_element_queue::QueueItemIdentity::Id(id) if pin_collapse_ids.contains(id)
        );
        let allowed = if subsumed_by_directive {
            0
        } else if pin_collapsing {
            1
        } else if lifecycle == QueueItemLifecycle::Struck {
            // `#qstruckdup`: a struck head is terminal residue — the record that
            // an identity was answered-and-retired. Two identical struck copies
            // carry exactly the same (zero) actionable information, so unlike a
            // live head there is no such thing as an intentionally
            // double-authored strike. Capping struck multiplicity at 1
            // *independently of the snapshot* is what makes the duplicate
            // self-heal: the snapshot-authored allowance below is computed from
            // the committed baseline, so once a duplicate strike lands in the
            // baseline it authorizes itself (`authored == 2`) and convergence
            // preserves it forever. That is how the operator's struck free-text
            // line ("JB Run Agent Doc is slow...") stayed doubled across every
            // subsequent preflight. Collapsing here is purely subtractive and
            // keeps the earliest slot, so position-lock is unaffected.
            1
        } else {
            // Snapshot-authored multiplicity (min 1) for every shape, including a
            // live `do [#id]` directive twin: intentional "run it twice" must be
            // operator-committed, not conjured by a CRDT re-emit
            // (`#qdedup-directive-twin`).
            //
            // `#qdelauth`: an operator-deleted directive id (recorded in the
            // durable `operator_delete_tombstones` ledger) is authoritative — its
            // lawful multiplicity is zero, so a stale/divergent editor buffer that
            // re-pushes the deleted `do [#id]` cannot resurrect it through this
            // `min 1` floor. A genuinely-new id (not in the ledger) still gets the
            // `min 1` allowance so a freshly-authored prompt survives until it is
            // committed into the snapshot. The ledger self-clears on a legitimate
            // re-add+commit, so an operator who changes their mind and re-commits
            // the id is not blocked.
            let deleted_directive = matches!(
                identity,
                agent_doc_element_queue::QueueItemIdentity::Id(id)
                    if deleted_directive_ids.contains(id)
            );
            if deleted_directive {
                0
            } else {
                authored
                    .get(&key)
                    .copied()
                    .unwrap_or(0)
                    .max(1)
                    .saturating_add(if operator_repeat_authorship_eligible(entry) {
                        operator_repeat_allowances
                            .get(identity)
                            .copied()
                            .unwrap_or(0)
                    } else {
                        0
                    })
            }
        };
        let seen = kept_count.entry(key.clone()).or_insert(0);

        if *seen >= allowed {
            // Re-emit beyond the authored multiplicity: drive the existing
            // identity's machine with the re-emit event and observe that it is a
            // HOLD (no state advance) — the structural anti-duplication no-op.
            // The copy is dropped.
            if let Some(machine) = machines.get(&key) {
                let before = machine.state();
                machine.send(genesis_event);
                debug_assert_eq!(
                    machine.state(),
                    before,
                    "re-emit of an already-kept identity must be a no-op transition"
                );
            }
            changed = true;
            continue;
        }

        // First lawful sighting (within authored multiplicity): keep it. Seed the
        // machine at its genesis state so later re-emits see an advanced state.
        let initial = match lifecycle {
            QueueItemLifecycle::Struck => QueueItemState::Struck,
            QueueItemLifecycle::Live => {
                if identity.is_id_backed() {
                    QueueItemState::Mirrored
                } else {
                    QueueItemState::Authored
                }
            }
        };
        machines
            .entry(key.clone())
            .or_insert_with(|| QueueItemMachine::new_in(&scope, initial));
        *seen += 1;

        // Apply the pin-variant survivor rewrite if this is the earliest member
        // of a collapsing id group.
        match (survivor_text.get(&idx), entry) {
            (Some(text), QueueEntry::Prompt(p)) => {
                if *text != p.text {
                    changed = true;
                }
                let mut survivor = p.clone();
                survivor.text = text.clone();
                survivor.multiline = false;
                converged.push(QueueEntry::Prompt(survivor));
            }
            _ => converged.push(entry.clone()),
        }
    }

    if let Some(without_projection_aliases) = collapse_generated_prompt_aliases(&converged) {
        converged = without_projection_aliases;
        changed = true;
    }

    if let Some(with_effects) = annotate_duplicate_queue_effects(&converged) {
        converged = with_effects;
        changed = true;
    }

    if changed { Some(converged) } else { None }
}

pub fn first_prompt(entries: &[QueueEntry]) -> Option<&QueuePrompt> {
    // Leaf-only (`#queuenest` / `#f1s3`): skip group parents so the drain head is
    // always an executable unit, never an epic label.
    entries.iter().enumerate().find_map(|(idx, e)| match e {
        QueueEntry::Prompt(p) if !entry_is_group_parent(entries, idx) => Some(p),
        _ => None,
    })
}

#[allow(dead_code)]
pub fn remove_first_prompt(entries: &[QueueEntry]) -> Vec<QueueEntry> {
    let mut result = Vec::with_capacity(entries.len());
    let mut removed = false;
    for entry in entries {
        if !removed && matches!(entry, QueueEntry::Prompt(_)) {
            removed = true;
            continue;
        }
        result.push(entry.clone());
    }
    result
}

#[allow(dead_code)]
pub fn mark_first_prompt_completed(entries: &[QueueEntry]) -> Vec<QueueEntry> {
    mark_first_n_prompts_completed(entries, 1)
}

pub fn mark_first_n_prompts_completed(entries: &[QueueEntry], count: usize) -> Vec<QueueEntry> {
    let before_shape = queue_tree_shape(entries);
    let mut result = Vec::with_capacity(entries.len());
    let mut marked = 0usize;
    for (index, entry) in entries.iter().enumerate() {
        if marked < count
            && !entry_is_group_parent(entries, index)
            && let QueueEntry::Prompt(prompt) = entry
        {
            let mut completed = prompt.clone();
            completed.text = struck_work_text(&completed.text).to_string();
            result.push(QueueEntry::Completed(completed));
            marked += 1;
            continue;
        }
        result.push(entry.clone());
    }
    debug_assert_eq!(
        queue_tree_shape(&result),
        before_shape,
        "queue strike changed prompt parent/sibling placement"
    );
    result
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[allow(dead_code)]
pub enum QueueHaltReason {
    StopFence,
    ItemModified,
}

/// Check if the head prompt has been modified between snapshot and file entries.
///
/// Compares the text of the first `Prompt` entry in each list. Returns `true`
/// if either list has no prompt or the texts differ.
///
/// This is the "stop-on-change" mechanism: if the user edits the next-to-consume
/// item between cycles, the queue halts immediately.
pub fn detect_head_prompt_modified(
    snapshot_entries: &[QueueEntry],
    file_entries: &[QueueEntry],
) -> bool {
    let snap_head = first_prompt(snapshot_entries);
    let file_head = first_prompt(file_entries);
    match (snap_head, file_head) {
        (Some(s), Some(f)) => {
            let snap_head_text = strip_priority_markers(&s.text);
            let file_head_text = strip_priority_markers(&f.text);
            if snap_head_text == file_head_text {
                return false;
            }
            // `#completed-queue-residue-regression` / `#queue-auto-no-continue`:
            // a NEW item inserted (or reordered) ahead of the still-present
            // in-flight head is a re-prioritization, not an in-place edit of the
            // head. Only treat the head as modified — and halt the queue — when
            // the snapshot head prompt is genuinely gone from the current queue
            // (edited in place or removed). Otherwise a concurrent prepend/reorder
            // would strand every remaining live prompt as inactive residue
            // instead of letting the auto-queue advance to the new head.
            let snap_head_still_present = file_entries.iter().any(|entry| {
                matches!(
                    entry,
                    QueueEntry::Prompt(p) if strip_priority_markers(&p.text) == snap_head_text
                )
            });
            !snap_head_still_present
        }
        (None, None) => false,
        _ => true,
    }
}

/// Check if a stop fence is at the head of the entries (before any prompt).
pub fn has_stop_fence_at_head(entries: &[QueueEntry]) -> bool {
    matches!(
        first_live_control_or_prompt(entries),
        Some(QueueEntry::StopFence)
    )
}

/// Check if a time-gated start fence is at the head of the entries.
/// Returns `Some(datetime)` if a time gate is found.
pub fn time_gate_at_head(entries: &[QueueEntry]) -> Option<&str> {
    match first_live_control_or_prompt(entries) {
        Some(QueueEntry::StartFence(Some(dt))) => Some(dt.as_str()),
        _ => None,
    }
}

fn first_live_control_or_prompt(entries: &[QueueEntry]) -> Option<&QueueEntry> {
    entries.iter().find(|entry| {
        !matches!(
            entry,
            QueueEntry::Completed(_) | QueueEntry::Preset(_) | QueueEntry::Dispatch(_)
        )
    })
}

#[cfg(test)]
mod tests {

    use super::*;
    use agent_doc_document::queue_projection::has_in_progress_marker;

    /// Most tests below exercise queue ordering, identity, and lifecycle
    /// semantics rather than presentation. Keep their historical fixtures
    /// compact by projecting away the binary-owned navigation heading. Tests
    /// for the real document surface call `super::render` explicitly.
    fn render(entries: &[QueueEntry]) -> String {
        let rendered = super::render(entries);
        let mut semantic = rendered
            .lines()
            .map(|line| {
                line.strip_prefix("- ### ")
                    .map(|body| format!("- {body}"))
                    .unwrap_or_else(|| line.to_string())
            })
            .collect::<Vec<_>>()
            .join("\n");
        if rendered.ends_with('\n') {
            semantic.push('\n');
        }
        semantic
    }

    fn ids(value: &[&str]) -> Vec<String> {
        value.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn active_projection_weld_is_not_admitted_as_prompt_text() {
        let body = concat!(
            "- 🚧 [#subagent:sdk352_recovered_review#1] ",
            "#adversarial-prLostlost⚠️ [#subagent:sdk338_release_heading\n",
        );
        let entries = parse(body).unwrap();

        assert_eq!(
            entries,
            vec![QueueEntry::Prompt(QueuePrompt::new(
                "🚧 [#subagent:sdk352_recovered_review#1] #adversarial-pr"
            ))]
        );
        assert!(!render(&entries).contains("Lostlost"));
        assert!(!render(&entries).contains("sdk338_release_heading"));
    }

    #[test]
    fn active_projection_weld_guard_preserves_operator_prose() {
        for text in [
            "Explain why Lostlost⚠️ appears",
            "Explain Lostlost without an owner annotation",
            "Lostlost⚠️ [#subagent:worker#1]",
        ] {
            assert_eq!(strip_active_projection_weld(text), text);
        }
    }

    fn nested_claim(parent: &str, row: &str) -> crate::queue_claim::QueueClaim {
        let item_text = format!("{parent}: {row}");
        serde_json::from_value(serde_json::json!({
            "identity": crate::queue_claim::claim_identity(&item_text),
            "item_text": item_text,
            "owner": "subagent:pr291-fix-ci",
            "claimed_at_secs": 1,
            "expires_at_secs": 2,
            "claim_time_row": row,
        }))
        .unwrap()
    }

    /// Steering a running nested prompt extends that same row. Restoring the
    /// claim-time spelling copies the previous state in beside the steer
    /// (`#dupesteer`, sdk-dev `pr291-fix-ci`).
    #[test]
    fn steering_a_running_nested_prompt_does_not_restore_its_previous_row() {
        let parent = "https://github.com/haiven-dev/haiven-sdk/pull/291";
        let previous = "#fix-ci the #address then #adversarial-pr";
        let steered =
            "#fix-ci the #address then #adversarial-pr then update the title + description";
        let comment = "%% docs(bossroom): open contribution pull requests against sdk-dev %%";
        let claim = nested_claim(parent, previous);
        for body in [
            format!("- ### {parent}\n  - {comment}\n  - {steered}\n"),
            format!(
                "- ### {parent}\n  - {comment}\n  - ⚠️🚧 [#subagent:pr291-fix-ci#1] {steered}\n"
            ),
        ] {
            let restored = restore_missing_nested_claim_row(&body, &claim).unwrap();
            assert!(
                restored.is_none(),
                "previous state copied beside the steered row:\n{}",
                restored.unwrap_or_default()
            );
        }
    }

    /// Re-keying a released nested row to a tracked id keeps it the same row
    /// (`#syncreaddsclaimrow`, sdk-dev pr448). The operator edited
    /// `#address |> #adversarial | #pr-ready` to
    /// `[#pr448promote] #address |> #adversarial | #pr-ready` so the row
    /// follows a blocked backlog item. Restoring the claim-time spelling put
    /// an unblocked copy beside it, and the pool dispatched that copy.
    #[test]
    fn rekeying_a_nested_row_to_a_tracked_id_does_not_restore_its_previous_row() {
        let parent = "https://github.com/haiven-dev/haiven-sdk/pull/448";
        let previous = "#address |> #adversarial | #pr-ready";
        let claim = nested_claim(parent, previous);
        for row in [
            format!("[#pr448promote] {previous}"),
            format!("⛔ ⟦blocked by pr461⟧ [#pr448promote] {previous}"),
            format!("[#pr448promote][#pr448other] {previous}"),
        ] {
            for body in [
                format!("- ### {parent}\n  - {row}\n"),
                format!("- {parent}\n  - {row}\n"),
            ] {
                let restored = restore_missing_nested_claim_row(&body, &claim).unwrap();
                assert!(
                    restored.is_none(),
                    "previous spelling copied beside the re-keyed row:\n{}",
                    restored.unwrap_or_default()
                );
            }
        }
    }

    /// The typed-prefix floor does not apply to an exact re-key: a short
    /// claim-time row re-keyed to `[#id]` is still that row.
    #[test]
    fn rekeying_a_short_nested_row_does_not_restore_its_previous_row() {
        let parent = "https://github.com/haiven-dev/haiven-sdk/pull/448";
        let previous = "#address";
        let claim = nested_claim(parent, previous);
        let body = format!("- ### {parent}\n  - [#pr448promote] {previous}\n");
        assert_eq!(
            restore_missing_nested_claim_row(&body, &claim).unwrap(),
            None
        );
    }

    /// A tracked row whose work differs is a different row: the missing claim
    /// row still comes back beside it.
    #[test]
    fn a_tracked_sibling_with_other_work_still_restores_the_missing_row() {
        let parent = "https://github.com/haiven-dev/haiven-sdk/pull/448";
        let previous = "#address |> #adversarial | #pr-ready";
        let sibling = "[#pr448promote] #promote the sdk-dev release";
        let body = format!("- ### {parent}\n  - {sibling}\n");
        let claim = nested_claim(parent, previous);
        let repaired = restore_missing_nested_claim_row(&body, &claim)
            .unwrap()
            .expect("a tracked sibling with other work is not the re-keyed row");
        assert!(
            repaired.contains(&format!("  - {previous}\n")),
            "{repaired}"
        );
    }

    #[test]
    fn a_continuation_under_another_parent_still_restores_the_missing_row() {
        let parent = "https://github.com/haiven-dev/haiven-sdk/pull/291";
        let other = "https://github.com/haiven-dev/haiven-sdk/pull/292";
        let previous = "#fix-ci the #address then #adversarial-pr";
        let steered =
            "#fix-ci the #address then #adversarial-pr then update the title + description";
        let body = format!("- ### {other}\n  - {steered}\n- ### {parent}\n");
        let claim = nested_claim(parent, previous);
        let repaired = restore_missing_nested_claim_row(&body, &claim)
            .unwrap()
            .expect("a steer under another pull is a different row");
        assert!(
            repaired.contains(&format!("- ### {parent}\n  - {previous}\n")),
            "{repaired}"
        );
        assert_eq!(repaired.matches(steered).count(), 1, "{repaired}");
    }

    #[test]
    fn an_unrelated_sibling_still_restores_a_missing_nested_claim() {
        let parent = "https://github.com/haiven-dev/haiven-sdk/pull/291";
        let previous = "#fix-ci the #address then #adversarial-pr";
        let sibling = "#review the release notes for the sdk promotion";
        let body = format!("- ### {parent}\n  - {sibling}\n");
        let claim = nested_claim(parent, previous);
        let repaired = restore_missing_nested_claim_row(&body, &claim)
            .unwrap()
            .expect("an unrelated sibling is not the steered row");
        assert!(
            repaired.contains(&format!("  - {sibling}\n  - {previous}\n")),
            "{repaired}"
        );
    }

    #[test]
    fn a_short_extension_still_restores_the_missing_row() {
        let parent = "https://github.com/haiven-dev/haiven-sdk/pull/291";
        let short = "fix ci";
        let short_longer = "fix ci the address";
        let body = format!("- ### {parent}\n  - {short_longer}\n");
        let claim = nested_claim(parent, short);
        let repaired = restore_missing_nested_claim_row(&body, &claim)
            .unwrap()
            .expect("a short extension is not a typed prefix");
        assert!(repaired.contains(&format!("  - {short}\n")), "{repaired}");
    }

    #[test]
    fn a_midword_extension_of_a_long_row_does_not_restore_the_prefix() {
        let parent = "https://github.com/haiven-dev/haiven-sdk/pull/291";
        let previous = "#fix-ci the #address then #adversarial-pr";
        let midword = "#fix-ci the #address then #adversarial-pr0 extra";
        let body = format!("- ### {parent}\n  - {midword}\n");
        let claim = nested_claim(parent, previous);
        assert_eq!(
            restore_missing_nested_claim_row(&body, &claim).unwrap(),
            None,
            "a mid-word continuation must not come back as a second row"
        );
    }

    #[test]
    fn nested_claim_row_with_a_later_generated_q_id_is_not_restored_twice() {
        let parent = "Sync PR and Jira state into this document.";
        let child = "So this is the first subtask.";
        let body = format!("- {parent}\n  - {child} [#q-592e61bff8dc]\n");
        let claim: crate::queue_claim::QueueClaim = serde_json::from_value(serde_json::json!({
            "identity": crate::queue_claim::claim_identity(&format!("{parent}: {child}")),
            "item_text": format!("{parent}: {child}"),
            "owner": "subagent:pmsync",
            "claimed_at_secs": 1,
            "expires_at_secs": 2,
            "claim_time_row": child,
        }))
        .unwrap();

        assert_eq!(
            restore_missing_nested_claim_row(&body, &claim).unwrap(),
            None
        );
    }

    /// Operator `%%` comments authored first under a parent stay first when a
    /// missing nested claim is restored. Stopping the subtree at the first
    /// freeform row inserted the restored work ahead of those comments.
    #[test]
    fn restoring_a_nested_claim_keeps_leading_operator_comments_in_order() {
        let parent = "https://github.com/haiven-dev/haiven-sdk-unreal-lyra/pull/7";
        let first = "%% ci(release): dispatch sdk-dev promotion from main %%";
        let second = "%% ready for review %%";
        let child = "#address https://github.com/haiven-dev/haiven-sdk/pull/228 review";
        let body = format!("- {parent}\n  - {first}\n  - {second}\n");
        let item_text = format!("{parent}: {child}");
        let claim: crate::queue_claim::QueueClaim = serde_json::from_value(serde_json::json!({
            "identity": crate::queue_claim::claim_identity(&item_text),
            "item_text": item_text,
            "owner": "subagent:lyra7",
            "claimed_at_secs": 1,
            "expires_at_secs": 2,
            "claim_time_row": child,
        }))
        .unwrap();

        let repaired = restore_missing_nested_claim_row(&body, &claim)
            .unwrap()
            .expect("the missing nested row is restored");
        assert_eq!(
            repaired,
            format!("- {parent}\n  - {first}\n  - {second}\n  - {child}\n"),
            "comment subitems the operator added first stay in that order"
        );
    }

    /// A response tree under an existing child is still that child's subtree.
    /// The restored sibling lands after the tree, not between the child and
    /// its `**Response**` rows, and not ahead of the leading comments.
    #[test]
    fn restoring_a_nested_claim_appends_after_response_structure() {
        let parent = "https://github.com/haiven-dev/haiven-sdk-unreal/pull/11";
        let comment = "%% ci(release): dispatch sdk-dev promotion from main %%";
        let existing = "~~#adversarial-pr [#q-6bfeebcb4834]~~";
        let restored = "#address https://github.com/haiven-dev/haiven-sdk/pull/228 review";
        let body = format!(
            "- {parent}\n  - {comment}\n  - {existing}\n    - **Response [#r-920aa71c29e0]**\n      - **Timestamp:** 2026-11-11T01:41:12.000Z\n      - **Summary:** REVIEW-CLEAN example\n      - **State:** Complete.\n      - **Guidance:** This row is complete.\n"
        );
        let item_text = format!("{parent}: {restored}");
        let claim: crate::queue_claim::QueueClaim = serde_json::from_value(serde_json::json!({
            "identity": crate::queue_claim::claim_identity(&item_text),
            "item_text": item_text,
            "owner": "subagent:unreal11",
            "claimed_at_secs": 1,
            "expires_at_secs": 2,
            "claim_time_row": restored,
        }))
        .unwrap();
        let repaired = restore_missing_nested_claim_row(&body, &claim)
            .unwrap()
            .expect("missing address row is restored");
        let comment_at = repaired.find(comment).expect("comment");
        let response_at = repaired
            .find("**Response [#r-920aa71c29e0]**")
            .expect("response");
        let restored_at = repaired.find(restored).expect("restored row");
        assert!(
            comment_at < response_at && response_at < restored_at,
            "{repaired}"
        );
    }

    /// Response metadata makes the nested row a group parent, so
    /// `lineage_claim_text` drops the parent prefix. The physical row still
    /// identifies the claim. Restoring it would insert a duplicate ahead of
    /// the operator's leading comments.
    #[test]
    fn response_structure_does_not_restore_a_nested_row_ahead_of_comments() {
        let parent = "https://github.com/haiven-dev/haiven-sdk-unreal-chat/pull/8";
        let comment = "%% ci(release): dispatch sdk-dev promotion from main %%";
        let child_work = "#address https://github.com/haiven-dev/haiven-sdk/pull/228 review";
        let child = format!("{child_work} [#q-7a1478e1aaa0]");
        let body = format!(
            "- {parent}\n  - {comment}\n  - {child}\n    - **Response [#r-e4903c671b12]**\n      - **Timestamp:** 2026-11-10T21:17:05.000Z\n      - **Summary:** BLOCKED squash-only merge\n      - **State:** Waiting on operator input.\n      - **Guidance:** The row stopped.\n"
        );
        let entries = parse(&body).unwrap();
        let child_index = entries
            .iter()
            .position(|entry| {
                prompt_of(entry).is_some_and(|prompt| prompt.text.contains("#address"))
            })
            .expect("nested address row");
        let group = entry_is_group_parent(&entries, child_index);
        let lineage = lineage_claim_text(&entries, child_index);
        // Claimed before preflight assigned the q-id. The live row keeps that
        // id and now carries the response structure.
        let item_text = format!("{parent}: {child_work}");
        let claim: crate::queue_claim::QueueClaim = serde_json::from_value(serde_json::json!({
            "identity": crate::queue_claim::claim_identity(&item_text),
            "item_text": item_text,
            "owner": "subagent:chat8",
            "claimed_at_secs": 1,
            "expires_at_secs": 2,
            "claim_time_row": child_work,
        }))
        .unwrap();

        assert_eq!(
            restore_missing_nested_claim_row(&body, &claim).unwrap(),
            None,
            "group={group} lineage={lineage:?}"
        );
    }

    #[test]
    fn public_run_tag_detection_preserves_queue_spelling_semantics() {
        assert!(is_public_run_opening_tag("<!-- agent:run -->"));
        assert!(is_public_run_opening_tag("<!-- agent:run id=main go -->"));
        assert!(!is_public_run_opening_tag("<!-- agent:queue id=main -->"));
        assert!(!is_public_run_opening_tag("<!-- agent:loop id=main -->"));
        assert!(!is_public_run_opening_tag("<!-- agent:runner -->"));
    }

    #[test]
    fn top_level_queue_rows_render_with_navigation_heading_before_all_markers() {
        for (input, expected) in [
            ("- plain work\n", "- ### plain work\n"),
            ("- 🚧 claimed work\n", "- ### 🚧 claimed work\n"),
            (
                "- #subagents do [#tagged]\n",
                "- ### #subagents do [#tagged]\n",
            ),
            ("- ~~completed work~~\n", "- ### ~~completed work~~\n"),
            ("- ~~### completed work~~\n", "- ### ~~completed work~~\n"),
            ("- ### plain work\n", "- ### plain work\n"),
        ] {
            let entries = parse(input).unwrap();
            assert_eq!(super::render(&entries), expected, "input={input:?}");
            assert_eq!(
                super::render(&parse(expected).unwrap()),
                expected,
                "canonical queue heading must be idempotent"
            );
        }
    }

    #[test]
    fn only_top_level_queue_rows_receive_navigation_headings() {
        let input = "- parent\n  - child\n    - grandchild\n- sibling\n";
        assert_eq!(
            super::render(&parse(input).unwrap()),
            "- ### parent\n  - child\n    - grandchild\n- ### sibling\n"
        );
    }

    #[test]
    fn heading_sync_preserves_struck_annotation_and_heads_reference_rows() {
        let body = concat!(
            "- ~~### answered~~ — auto-struck: answered this cycle (#ftstrike)\n",
            "- re [#context]\n",
            "  - nested child\n",
        );
        let normalized = normalize_top_level_navigation_headings(body).unwrap();
        assert_eq!(
            normalized,
            concat!(
                "- ### ~~answered~~ — auto-struck: answered this cycle (#ftstrike)\n",
                "- ### re [#context]\n",
                "  - nested child\n",
            )
        );
        assert!(normalize_top_level_navigation_headings(&normalized).is_none());
    }

    /// `#orderedsteps`: the live 2026-11-23 shape. A claimed step 2 takes
    /// its claim label after the number, and step 3 its `⛔ step-2` hold,
    /// matched by the step's nest vector; numbers and the struck step 1 stay.
    #[test]
    fn runtime_projection_labels_a_numbered_step_after_its_number() {
        use agent_doc_document::queue_projection::{QueueLifecycleMarker, QueueOwnerProjection};

        let body = concat!(
            "- https://github.com/o/r/pull/389\n",
            "  - %% feat(release): name every download as source or binary %%\n",
            "  - steps\n",
            "    1. ~~#rebase~~\n",
            "    2. 📥 #address\n",
            "    3. 📥 #adversarial-pr\n",
            "- https://github.com/o/r/pull/390\n",
            "  - #adversarial-pr\n",
        );
        let targets = [
            QueueRowProjection {
                identity: Some("https://github.com/o/r/pull/389: steps: #address".to_string()),
                text: "#address".to_string(),
                marker: QueueLifecycleMarker::Claimed,
                owner: Some(QueueOwnerProjection {
                    owner: "subagent:s389address".to_string(),
                    generation: 3,
                }),
                blockers: Vec::new(),
            },
            QueueRowProjection {
                identity: Some(
                    "https://github.com/o/r/pull/389: steps: #adversarial-pr".to_string(),
                ),
                text: "#adversarial-pr".to_string(),
                marker: QueueLifecycleMarker::Blocked,
                owner: None,
                blockers: vec!["step-2".to_string()],
            },
        ];
        let (projected, _) = project_prompt_runtime_projections(body, &targets)
            .unwrap()
            .expect("the claim label projects onto the numbered step");
        assert!(
            projected.contains(
                "    1. ~~#rebase~~\n    2. 🟡 [#subagent:s389address#3] #address\n    3. ⛔ ⟦blocked by step-2⟧ #adversarial-pr\n"
            ),
            "{projected}"
        );
        assert!(projected.ends_with("  - #adversarial-pr\n"), "{projected}");
        assert_eq!(
            ordered_step_waits(&parse(&projected).unwrap())
                .iter()
                .filter(|wait| wait.is_some())
                .count(),
            1,
            "only step 3 waits while step 2 is claimed"
        );
    }

    #[test]
    fn runtime_projection_preserves_terminal_evidence_while_repainting_a_sibling() {
        use agent_doc_document::queue_projection::{QueueLifecycleMarker, QueueOwnerProjection};

        let body = concat!(
            "- ~~finished work [#q-f07f85cbaefd] ⟦local⟧~~ — auto-struck: answered this cycle (#ftstrike); response: [#r-0648593c3bc4] ⟦addressed-at:2026-11-01T12:08:38.000Z⟧\n",
            "  - **Response [#r-0648593c3bc4]:** Added the response id.\n",
            "  - **Response [#r-fedcba987654]:** Older retained response context.\n",
            "- live work\n",
        );
        let targets = [QueueRowProjection {
            identity: None,
            text: "live work".to_string(),
            marker: QueueLifecycleMarker::Running,
            owner: Some(QueueOwnerProjection {
                owner: "subagent:worker".to_string(),
                generation: 2,
            }),
            blockers: Vec::new(),
        }];

        let (projected, _) = project_prompt_runtime_projections(body, &targets)
            .unwrap()
            .expect("runtime marker should project without rewriting its sibling");
        assert_eq!(
            projected,
            concat!(
                "- ~~finished work [#q-f07f85cbaefd] ⟦local⟧~~ — auto-struck: answered this cycle (#ftstrike); response: [#r-0648593c3bc4] ⟦addressed-at:2026-11-01T12:08:38.000Z⟧\n",
                "  - **Response [#r-0648593c3bc4]:** Added the response id.\n",
                "  - **Response [#r-fedcba987654]:** Older retained response context.\n",
                "- 🚧 [#subagent:worker#2] live work\n",
            )
        );
        assert_eq!(
            project_prompt_runtime_projections(&projected, &targets).unwrap(),
            None,
            "the source-preserving runtime projection is idempotent"
        );
    }

    /// A bare `#adversarial-pr` under an earlier pull has no target. Paint
    /// must not give it the next pull's worker just because the leaf text matches.
    #[test]
    fn bare_identical_leaf_does_not_take_the_next_pulls_worker() {
        use agent_doc_document::queue_projection::{QueueLifecycleMarker, QueueOwnerProjection};

        let body = concat!(
            "- https://example.test/pull/10\n",
            "  - #adversarial-pr\n",
            "- https://example.test/pull/11\n",
            "  - #adversarial-pr\n",
            "- https://example.test/pull/12\n",
            "  - #adversarial-pr\n",
        );
        let entries = parse(body).unwrap();
        let leaves = entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                prompt_of(entry)
                    .is_some_and(|prompt| prompt.text.contains("#adversarial-pr"))
                    .then_some(index)
            })
            .collect::<Vec<_>>();
        assert_eq!(leaves, vec![1, 3, 5], "{entries:?}");
        let identity = |index: usize| lineage_claim_text(&entries, index);
        let owner = |name: &str| {
            Some(QueueOwnerProjection {
                owner: name.to_string(),
                generation: 1,
            })
        };
        let targets = [
            QueueRowProjection {
                identity: identity(leaves[1]),
                text: "#adversarial-pr".to_string(),
                marker: QueueLifecycleMarker::Running,
                owner: owner("subagent:pull11"),
                blockers: Vec::new(),
            },
            QueueRowProjection {
                identity: identity(leaves[2]),
                text: "#adversarial-pr".to_string(),
                marker: QueueLifecycleMarker::Running,
                owner: owner("subagent:pull12"),
                blockers: Vec::new(),
            },
        ];
        let projected = set_prompt_runtime_projections(&entries, &targets).expect("paint");
        let text = |index: usize| prompt_of(&projected[index]).unwrap().text.clone();
        assert_eq!(
            text(leaves[0]),
            "#adversarial-pr",
            "earlier pull stays bare"
        );
        assert!(
            text(leaves[1]).contains("[#subagent:pull11#1]"),
            "{}",
            text(leaves[1])
        );
        assert!(
            text(leaves[2]).contains("[#subagent:pull12#1]"),
            "{}",
            text(leaves[2])
        );
        assert!(
            !text(leaves[0]).contains("subagent:"),
            "{}",
            text(leaves[0])
        );
        assert!(!text(leaves[1]).contains("pull12"), "{}", text(leaves[1]));
        assert!(!text(leaves[2]).contains("pull11"), "{}", text(leaves[2]));
    }

    #[test]
    fn heading_sync_ignores_list_looking_lines_inside_fenced_payloads() {
        let body = concat!(
            "~~~prompt\n",
            "- evidence, not a queue row\n",
            "~~~\n",
            "```text\n",
            "- more evidence\n",
            "```\n",
            "- real queue row\n",
        );
        assert_eq!(
            normalize_top_level_navigation_headings(body).unwrap(),
            concat!(
                "~~~prompt\n",
                "- evidence, not a queue row\n",
                "~~~\n",
                "```text\n",
                "- more evidence\n",
                "```\n",
                "- ### real queue row\n",
            )
        );
    }

    #[test]
    fn heading_sync_keeps_whole_item_comments_inert() {
        let receipt = "- %% Queue completed and cleared at 2026-11-02T04:38:54.000Z. %%\n";
        assert!(normalize_top_level_navigation_headings(receipt).is_none());
        let entries = parse(receipt).unwrap();
        assert!(prompts(&entries).is_empty());
        assert_eq!(render(&entries), receipt);
    }

    #[test]
    fn reference_directive_excluded_from_prompts() {
        // Optional-`do` Stage 1: `re [#id]` / `re #id` references a tracked id
        // without executing it — never a runnable prompt, preserved verbatim.
        let entries = parse("- re [#opt]\n- re #opt2\n- do [#run]\n- [#bare]\n").unwrap();
        let prompt_texts: Vec<&str> = prompts(&entries).iter().map(|p| p.text.as_str()).collect();
        assert!(
            !prompt_texts.iter().any(|t| t.starts_with("re ")),
            "re-references must not be runnable prompts: {prompt_texts:?}"
        );
        // `do [#id]` and bare `[#id]` still execute.
        assert!(prompt_texts.contains(&"do [#run]"));
        assert!(prompt_texts.contains(&"[#bare]"));
        // The references round-trip verbatim as Freeform.
        let rendered = render(&entries);
        assert!(rendered.contains("- re [#opt]"));
        assert!(rendered.contains("- re #opt2"));
    }

    #[test]
    fn in_progress_marker_is_cosmetic_for_queue_identity() {
        assert_eq!(
            strip_priority_markers("🚧 :pushpin: do [#alpha]"),
            "do [#alpha]"
        );
        assert_eq!(
            strip_in_progress_marker("🚧 :pushpin: do [#alpha]"),
            ":pushpin: do [#alpha]"
        );

        let document = concat!(
            "<!-- agent:queue priority go -->\n",
            "- 🚧 do [#alpha]\n",
            "<!-- /agent:queue -->\n"
        );
        assert_eq!(
            queue_ids_including_struck(document),
            std::collections::HashSet::from(["alpha".to_string()]),
            "the cosmetic in-progress marker must not hide queue identity"
        );
    }

    #[test]
    fn set_first_prompt_in_progress_moves_visible_marker() {
        let entries = parse("- 🚧 do [#old]\n- do [#new]\n").unwrap();
        assert_eq!(
            set_first_prompt_in_progress(&entries, true),
            None,
            "an already-set first marker is idempotent"
        );

        let entries = parse("- ~~🚧 do [#old]~~\n- do [#new]\n").unwrap();
        let marked = set_first_prompt_in_progress(&entries, true).unwrap();
        assert_eq!(render(&marked), "- ~~do [#old]~~\n- 🚧 do [#new]\n");

        let entries = parse("- 🚧 /clear\n- do [#new]\n").unwrap();
        let marked = set_first_prompt_in_progress(&entries, true).unwrap();
        // `#qbulletlesshead`: slash-command heads keep their bullet.
        assert_eq!(render(&marked), "- /clear\n- do [#new]\n");
    }

    /// `#claimskipmarker` / `#queueawaitop`: the lifecycle pass after `🚧`
    /// never re-labels a running (`🚧`) head, prefers `⏳` over `⏭️`, and clears
    /// either marker once its head no longer qualifies.
    #[test]
    fn set_prompts_lifecycle_markers_respects_running_heads() {
        let entries = parse(concat!(
            "- 🚧 do [#claimed]\n",
            "- do [#verify]\n",
            "- ⏭\u{fe0f} do [#both]\n",
            "- ⏳ do [#reclaimed]\n",
            "- ⏭\u{fe0f} 📌 do [#unskipped]\n",
            "- do [#stalled]\n",
            "- ~~do [#done]~~\n",
        ))
        .unwrap();
        let skipped: std::collections::HashSet<String> = [
            "claimed".to_string(),
            "both".to_string(),
            "stalled".to_string(),
        ]
        .into();
        let awaiting: std::collections::HashSet<String> = [
            "claimed".to_string(),
            "verify".to_string(),
            "both".to_string(),
        ]
        .into();
        let marked = set_prompts_lifecycle_markers(&entries, &skipped, &awaiting).unwrap();
        assert_eq!(
            render(&marked),
            concat!(
                "- 🚧 do [#claimed]\n",
                "- ⏳ do [#verify]\n",
                "- ⏳ do [#both]\n",
                "- do [#reclaimed]\n",
                "- 📌 do [#unskipped]\n",
                "- ⏭\u{fe0f} do [#stalled]\n",
                "- ~~do [#done]~~\n",
            )
        );
        assert_eq!(
            set_prompts_lifecycle_markers(&marked, &skipped, &awaiting),
            None,
            "the projection is idempotent"
        );
    }

    #[test]
    fn set_prompts_in_progress_projects_multiple_active_heads() {
        let entries = parse("- 🚧 do [#old]\n- do [#alpha]\n- do [#beta]\n").unwrap();
        let targets = vec!["do [#alpha]".to_string(), "do [#beta]".to_string()];
        let marked = set_prompts_in_progress(&entries, &targets).unwrap();

        assert_eq!(
            render(&marked),
            "- do [#old]\n- 🚧 do [#alpha]\n- 🚧 do [#beta]\n"
        );
    }

    /// `#managedlistnodrift`: the visible marker is output. A durable target
    /// repaints every live row, a reported one included (a new claim on the
    /// same identity is a new attempt).
    #[test]
    fn typed_lifecycle_projection_paints_durable_state_over_any_visible_marker() {
        use agent_doc_document::queue_projection::QueueLifecycleMarker;

        let entries = parse("- 🚧 do [#a]\n- do [#b]\n- 📤 do [#c]\n").unwrap();
        let targets = vec![
            ("do [#a]".to_string(), QueueLifecycleMarker::Reported),
            ("do [#b]".to_string(), QueueLifecycleMarker::Lost),
            ("do [#c]".to_string(), QueueLifecycleMarker::Claimed),
        ];
        let marked = set_prompt_lifecycle_markers(&entries, &targets).unwrap();
        assert_eq!(
            render(&marked),
            "- ☑️ do [#a]\n- ⚠️ do [#b]\n- 🟡 do [#c]\n"
        );
    }

    #[test]
    fn runtime_projection_never_reopens_struck_work() {
        use agent_doc_document::queue_projection::{QueueLifecycleMarker, QueueOwnerProjection};
        let body = "- ~~  🙋 [#subagent-operator-request-choice] fix sdk demo  ~~\n- untouched\n";
        let targets = vec![QueueRowProjection {
            identity: None,
            text: "fix sdk demo".to_string(),
            marker: QueueLifecycleMarker::Unknown,
            owner: Some(QueueOwnerProjection {
                owner: "subagent:sdk".to_string(),
                generation: 4,
            }),
            blockers: Vec::new(),
        }];
        assert_eq!(
            project_prompt_runtime_projections(body, &targets).unwrap(),
            None
        );
    }

    /// `#managedlistnodrift` regression for the 2026-11-03 ghosts: a `☑️`
    /// row was "terminal document authority", so no durable state could ever
    /// repaint it and `repair-managed-state` compared the projection with
    /// itself ("already synchronized"). Now a target a durable record backs
    /// repaints it; a target with no record behind it (pending, blocked,
    /// unknown) leaves it alone, because retiring it would make finished work
    /// dispatchable. Without the fix the Running case stays `☑️`.
    #[test]
    fn runtime_projection_repaints_reported_rows_only_from_durable_records() {
        use agent_doc_document::queue_projection::{QueueLifecycleMarker, QueueOwnerProjection};
        let body = "- ☑️ [#subagent:sdk#4] fix sdk demo\n";
        let target = |marker| {
            vec![QueueRowProjection {
                identity: None,
                text: "fix sdk demo".to_string(),
                marker,
                owner: Some(QueueOwnerProjection {
                    owner: "subagent:sdk".to_string(),
                    generation: 5,
                }),
                blockers: Vec::new(),
            }]
        };

        assert_eq!(project_prompt_runtime_projections(body, &[]).unwrap(), None);
        for unbacked in [
            QueueLifecycleMarker::Pending,
            QueueLifecycleMarker::Blocked,
            QueueLifecycleMarker::Unknown,
        ] {
            assert_eq!(
                project_prompt_runtime_projections(body, &target(unbacked)).unwrap(),
                None,
                "{unbacked:?} carries no durable record"
            );
        }
        let (repainted, _) =
            project_prompt_runtime_projections(body, &target(QueueLifecycleMarker::Running))
                .unwrap()
                .expect("a durable running attempt repaints the row");
        assert_eq!(repainted, "- 🚧 [#subagent:sdk#5] fix sdk demo\n");
        // A second render is a no-op.
        assert_eq!(
            project_prompt_runtime_projections(&repainted, &target(QueueLifecycleMarker::Running))
                .unwrap(),
            None
        );
    }

    #[test]
    fn terse_owner_runtime_projection_is_idempotent() {
        use agent_doc_document::queue_projection::{QueueLifecycleMarker, QueueOwnerProjection};
        let targets = vec![QueueRowProjection {
            identity: None,
            text: "dispatched worker work".to_string(),
            marker: QueueLifecycleMarker::Claimed,
            owner: Some(QueueOwnerProjection {
                owner: "subagent:worker".to_string(),
                generation: 1,
            }),
            blockers: Vec::new(),
        }];
        let projected = project_prompt_runtime_projections("- dispatched worker work\n", &targets)
            .unwrap()
            .expect("bare work should gain an attempt projection")
            .0;

        assert_eq!(
            projected,
            "- 🟡 [#subagent:worker#1] dispatched worker work\n"
        );
        assert_eq!(
            project_prompt_runtime_projections(&projected, &targets).unwrap(),
            None
        );
    }

    #[test]
    fn runtime_projection_carries_report_state_annotation_without_changing_identity() {
        use agent_doc_document::queue_projection::QueueLifecycleMarker;
        let targets = vec![QueueRowProjection {
            identity: None,
            text: "worker work ⟦published+local⟧".to_string(),
            marker: QueueLifecycleMarker::Reported,
            owner: None,
            blockers: Vec::new(),
        }];
        let projected = project_prompt_runtime_projections("- worker work\n", &targets)
            .unwrap()
            .unwrap()
            .0;
        assert_eq!(projected, "- ☑️ worker work ⟦published+local⟧\n");
        assert_eq!(
            project_prompt_runtime_projections(&projected, &targets).unwrap(),
            None
        );
    }

    #[test]
    fn runtime_projection_preserves_recovered_multiline_source_and_following_row() {
        use agent_doc_document::queue_projection::{QueueLifecycleMarker, QueueOwnerProjection};
        let body = concat!(
            "---\n",
            "Run Agent Doc on sdk-demo.md (Grok)\n",
            "```\n",
            "operator evidence\n",
            "```\n",
            "- operator-added follow-up [#next]\n",
        );
        let text = concat!(
            "Run Agent Doc on sdk-demo.md (Grok)\n",
            "```\n",
            "operator evidence\n",
            "```",
        );
        let targets = vec![QueueRowProjection {
            identity: None,
            text: text.to_string(),
            marker: QueueLifecycleMarker::Claimed,
            owner: Some(QueueOwnerProjection {
                owner: "subagent:grok".to_string(),
                generation: 1,
            }),
            blockers: Vec::new(),
        }];

        let (projected, entries) = project_prompt_runtime_projections(body, &targets)
            .unwrap()
            .expect("the recovered multiline head should gain its claim marker");

        assert_eq!(
            projected,
            concat!(
                "---\n",
                "🟡 [#subagent:grok#1] Run Agent Doc on sdk-demo.md (Grok)\n",
                "```\n",
                "operator evidence\n",
                "```\n",
                "- operator-added follow-up [#next]\n",
            ),
            "projection must not insert a canonical closing fence or rewrite the following row",
        );
        assert_eq!(entries.len(), 2);
        assert_eq!(
            entries[1],
            QueueEntry::Prompt(QueuePrompt::new("operator-added follow-up [#next]"))
        );
    }

    #[test]
    fn marker_projection_preserves_trailing_space_and_following_tracked_row() {
        let body = "- #upgrade\n- I'm seeing \n- do [#issuesneedreopened]\n";
        let targets = vec!["I'm seeing ".to_string()];

        let (projected, entries) = project_prompts_in_progress(body, &targets)
            .unwrap()
            .expect("the free-text head should gain the marker");

        assert_eq!(
            projected,
            "- #upgrade\n- ### 🚧 I'm seeing \n- do [#issuesneedreopened]\n"
        );
        assert_eq!(entries.len(), 3);
        assert_eq!(
            tracked_prompt_ids_by_entry(&entries),
            vec![
                Some("upgrade".to_string()),
                None,
                Some("issuesneedreopened".to_string())
            ]
        );
    }

    #[test]
    fn marker_projection_treats_canonical_trailing_operator_request_as_same_tracked_row() {
        let before = parse(
            "- 🙋📥 [#subagent-operator-request-slack-stg-rollout] Choose the STG operator <!-- agent-doc:waiting-item -->\n",
        )
        .unwrap();
        let after = parse(
            "- 🙋 Choose the STG operator <!-- agent-doc:waiting-item --> [#subagent-operator-request-slack-stg-rollout]\n",
        )
        .unwrap();

        validate_in_progress_marker_projection(&before, &after)
            .expect("canonical request-id placement must be marker-invariant");
        assert_eq!(
            agent_doc_document::queue_projection::operator_action_ids(match &after[0] {
                QueueEntry::Prompt(prompt) | QueueEntry::Completed(prompt) => &prompt.text,
                _ => unreachable!("fixture is a prompt"),
            }),
            vec!["subagent-operator-request-slack-stg-rollout".to_string()]
        );
    }

    #[test]
    fn marker_projection_rejects_a_join_that_buries_a_tracked_row() {
        let before = parse("- I'm seeing \n- do [#issuesneedreopened]\n").unwrap();
        let joined = parse("- 🚧 I'm seeing- do [#issuesneedreopened]\n").unwrap();

        let err = validate_in_progress_marker_projection(&before, &joined).unwrap_err();
        assert!(
            err.to_string().contains("changed item count"),
            "unexpected invariant error: {err:#}"
        );
    }

    #[test]
    fn in_progress_marker_detection_allows_priority_prefix() {
        assert!(has_in_progress_marker(":round_pushpin: 🚧 do [#alpha]"));
        assert_eq!(
            strip_in_progress_marker(":round_pushpin: 🚧 do [#alpha]"),
            ":round_pushpin: do [#alpha]"
        );

        let entries = parse("- :round_pushpin: 🚧 do [#alpha]\n").unwrap();
        let marked = set_prompts_in_progress(&entries, &[]).unwrap();
        assert_eq!(render(&marked), "- :round_pushpin: do [#alpha]\n");
    }

    #[test]
    fn strip_priority_markers_normalizes_pin_for_identity() {
        // #queue-consume-pushpin-normalization: a head differing only by a
        // cosmetic pin annotation must normalize to the same identity, so the
        // queue-consume head-equality check does not spuriously fail when the
        // snapshot holds the unpinned spelling and the document the pinned one.
        let bare = "do [#md-ast-document-model]. I like the tsift AST.";
        assert_eq!(strip_priority_markers(bare), bare);
        assert_eq!(strip_priority_markers(":pushpin: do [#x]"), "do [#x]");
        assert_eq!(strip_priority_markers("  :pushpin:   do [#x]"), "do [#x]");
        assert_eq!(strip_priority_markers(":round_pushpin: do [#x]"), "do [#x]");
        assert_eq!(strip_priority_markers("**prioritized** do [#x]"), "do [#x]");
        assert_eq!(strip_priority_markers("📌 do [#x]"), "do [#x]");
        // The exact session repro: pinned vs unpinned spellings are equal.
        assert_eq!(
            strip_priority_markers(":pushpin: do [#md-ast-document-model]"),
            strip_priority_markers("do [#md-ast-document-model]")
        );
        // A non-pin free-text head is untouched (no false stripping).
        assert_eq!(
            strip_priority_markers("Should tsift be a hard dependency?"),
            "Should tsift be a hard dependency?"
        );
    }

    #[test]
    fn normalized_queue_line_for_match_strips_bullet_strike_pin_and_prompt_prefix() {
        assert_eq!(
            normalized_queue_line_for_match("- ~~:round_pushpin: ❯ do [#alpha]~~"),
            "do [#alpha]"
        );
        assert_eq!(
            normalized_queue_line_for_match("* ~:pushpin: ❯ do [#legacy]~"),
            "do [#legacy]"
        );
    }

    #[test]
    fn queue_contains_prompt_line_matches_struck_or_pinned_visible_queue_line() {
        let doc =
            "<!-- agent:queue -->\n- ~~:round_pushpin: ❯ do [#alpha]~~\n<!-- /agent:queue -->\n";

        assert!(queue_contains_prompt_line(doc, "do [#alpha]"));
        assert!(queue_contains_prompt_line(doc, "- :pushpin: do [#alpha]"));
        assert!(!queue_contains_prompt_line(doc, "do [#beta]"));
    }

    #[test]
    fn queue_ids_including_struck_reads_consumed_do_ids() {
        let doc = "<!-- agent:queue -->\n- ~~do [#gscaccess]~~\n- ~:pushpin: do [#legacy]~\n- do [#live]\n<!-- /agent:queue -->\n";

        let ids = queue_ids_including_struck(doc);
        let expected: std::collections::HashSet<String> = [
            "gscaccess".to_string(),
            "legacy".to_string(),
            "live".to_string(),
        ]
        .into_iter()
        .collect();
        assert_eq!(ids, expected);
    }

    #[test]
    fn queue_delete_counts_normalize_priority_and_detect_deletions() {
        let disk = "- :round_pushpin: do [#alpha]\n- do [#alpha]\n- do [#beta]\n- /preset next\n";
        let live = "- do [#alpha]\n- :pushpin: do [#beta]\n";
        let expanded_live = "- do [#alpha]\n- do [#gamma]\n";

        let disk_counts = queue_delete_counts(disk).unwrap();
        let live_counts = queue_delete_counts(live).unwrap();
        let expanded_counts = queue_delete_counts(expanded_live).unwrap();

        assert_eq!(disk_counts.get("do [#alpha]").copied(), Some(2));
        assert_eq!(disk_counts.get("do [#beta]").copied(), Some(1));
        assert!(queue_counts_have_deletion(&disk_counts, &live_counts));
        assert!(queue_counts_are_subset(&live_counts, &disk_counts));
        assert!(!queue_counts_are_subset(&expanded_counts, &disk_counts));
    }

    #[test]
    fn annotate_operator_priority_reorders_marks_manually_moved_prompt() {
        let snapshot = parse("- do [#a]\n- do [#b]\n- do [#c]\n").unwrap();
        let current = parse("- do [#c]\n- do [#a]\n- do [#b]\n").unwrap();

        let marked = annotate_operator_priority_reorders(&snapshot, &current)
            .expect("manual promotion should annotate");

        assert_eq!(render(&marked), "- 📌 do [#c]\n- do [#a]\n- do [#b]\n");
    }

    #[test]
    fn annotate_operator_priority_reorders_upgrades_agent_pin() {
        // #pushpinaccum: promoting an agent pin (`:round_pushpin:` / 📍) head to an
        // operator pin REPLACES the marker — the result carries a single operator
        // pin (📌), never an accumulated `📌 :round_pushpin:`.
        let snapshot = parse("- do [#a]\n- :round_pushpin: do [#b]\n").unwrap();
        let current = parse("- :round_pushpin: do [#b]\n- do [#a]\n").unwrap();

        let marked = annotate_operator_priority_reorders(&snapshot, &current)
            .expect("operator move should add operator pin");

        assert_eq!(render(&marked), "- 📌 do [#b]\n- do [#a]\n");
    }

    #[test]
    fn annotate_operator_priority_reorders_repin_is_idempotent() {
        // #pushpinaccum: an already-pinned head (here the legacy `:pushpin:`
        // shortcode) that the operator moves earlier is left as-is (the
        // existing-operator-pin guard recognizes both spellings) — it never stacks
        // a second pin. The moved unpinned neighbor gets a fresh operator pin (📌).
        let snapshot = parse("- :pushpin: do [#b]\n- do [#a]\n- do [#c]\n").unwrap();
        let current = parse("- :pushpin: do [#b]\n- do [#c]\n- do [#a]\n").unwrap();

        let marked = annotate_operator_priority_reorders(&snapshot, &current)
            .expect("the moved unpinned neighbor pins");

        assert_eq!(
            render(&marked),
            "- :pushpin: do [#b]\n- 📌 do [#c]\n- do [#a]\n"
        );
    }

    #[test]
    fn annotate_operator_priority_reorders_moving_a_line_down_pins_nothing() {
        // #queuemovepinneighbors: parking one line at the tail shifts every line
        // beneath it up a slot; none of them moved, so none is pinned.
        let snapshot = parse("- #release\n- do [#qsr]\n- do [#rsc]\n- do [#g76]\n").unwrap();
        let current = parse("- do [#qsr]\n- do [#rsc]\n- do [#g76]\n- #release\n").unwrap();
        assert_eq!(
            annotate_operator_priority_reorders(&snapshot, &current),
            None
        );
    }

    #[test]
    fn annotate_operator_priority_reorders_deleting_a_line_pins_nothing() {
        let snapshot = parse("- do [#a]\n- do [#b]\n- do [#c]\n").unwrap();
        let current = parse("- do [#b]\n- do [#c]\n").unwrap();
        assert_eq!(
            annotate_operator_priority_reorders(&snapshot, &current),
            None
        );
    }

    #[test]
    fn annotate_operator_priority_reorders_pins_only_the_line_moved_up_mid_queue() {
        let snapshot = parse("- do [#a]\n- do [#b]\n- do [#c]\n- do [#d]\n").unwrap();
        let current = parse("- do [#a]\n- do [#d]\n- do [#b]\n- do [#c]\n").unwrap();
        let marked =
            annotate_operator_priority_reorders(&snapshot, &current).expect("the raised line pins");
        assert_eq!(
            render(&marked),
            "- do [#a]\n- 📌 do [#d]\n- do [#b]\n- do [#c]\n"
        );
    }

    #[test]
    fn apply_operator_pin_is_idempotent_and_dedupes() {
        // #pushpinaccum: one leading marker, always — normalized to the canonical
        // operator emoji (📌), regardless of which legacy spelling was present.
        assert_eq!(apply_operator_pin("do [#x]"), "📌 do [#x]");
        assert_eq!(apply_operator_pin(":pushpin: do [#x]"), "📌 do [#x]");
        assert_eq!(apply_operator_pin(":round_pushpin: do [#x]"), "📌 do [#x]");
        assert_eq!(
            apply_operator_pin(":pushpin: :round_pushpin: do [#x]"),
            "📌 do [#x]"
        );
    }

    #[test]
    fn annotate_operator_priority_reorders_ignores_new_and_later_prompts() {
        let snapshot = parse("- do [#a]\n- do [#b]\n").unwrap();
        let current = parse("- do [#new]\n- do [#b]\n- do [#a]\n").unwrap();

        assert!(annotate_operator_priority_reorders(&snapshot, &current).is_none());
    }

    #[test]
    fn operator_authored_prompt_identities_detects_operator_added_unpinned_line() {
        // #7r2s/#qauthorderpin: the operator typed a brand-new `do [#manual]`
        // line with no pin. It is absent from the snapshot and was NOT appended
        // by backlog sync, so the priority sort should receive a stable identity
        // instead of mutating the visible text with `:pushpin:`.
        let snapshot = parse("- do [#a]\n").unwrap();
        let current = parse("- do [#manual]\n- do [#a]\n").unwrap();
        let synced: std::collections::HashSet<String> = std::collections::HashSet::new();

        let identities = operator_authored_prompt_identities(&snapshot, &current, &synced);
        let expected: std::collections::HashSet<String> =
            ["do [#manual]".to_string()].into_iter().collect();
        assert_eq!(identities, expected);
    }

    #[test]
    fn operator_authored_prompt_identities_skip_backlog_synced_and_pinned() {
        // A new line the binary appended from the backlog this cycle (#synced) is
        // NOT auto-pinned; an already-pinned new line is left as-is; an existing
        // (snapshot) line is untouched.
        let snapshot = parse("- do [#a]\n").unwrap();
        let current = parse("- do [#synced]\n- :round_pushpin: do [#pinned]\n- do [#a]\n").unwrap();
        let synced: std::collections::HashSet<String> =
            ["synced".to_string()].into_iter().collect();

        assert!(
            operator_authored_prompt_identities(&snapshot, &current, &synced).is_empty(),
            "binary-synced and already-pinned new lines are not authored anchors"
        );
    }

    #[test]
    fn reference_directive_does_not_match_prose() {
        assert!(is_reference_directive("re [#opt]"));
        assert!(is_reference_directive("re #opt"));
        assert!(is_reference_directive("  re   [#opt] some note"));
        // Real words beginning with "re" are not references.
        assert!(!is_reference_directive("rebuild the index"));
        assert!(!is_reference_directive("re-run the tests"));
        assert!(!is_reference_directive("reference [#opt] in passing"));
        assert!(!is_reference_directive("re the meeting"));
        assert!(!is_reference_directive("do [#opt]"));
    }

    #[test]
    fn backlog_queue_sync_mode_parse() {
        use BacklogQueueSyncMode::*;
        assert_eq!(BacklogQueueSyncMode::parse(""), Some(Append));
        assert_eq!(BacklogQueueSyncMode::parse("append"), Some(Append));
        assert_eq!(BacklogQueueSyncMode::parse("sync"), Some(Sync));
        assert_eq!(BacklogQueueSyncMode::parse("prepend"), Some(Prepend));
        assert_eq!(BacklogQueueSyncMode::parse(" sync "), Some(Sync));
        assert_eq!(BacklogQueueSyncMode::parse("nope"), None);
    }

    #[test]
    fn sync_mode_mirrors_backlog_order_and_preserves_manual_entries() {
        let entries = parse("- do [#old]\npreset spec\n").unwrap();
        let synced =
            sync_backlog_into_queue(&entries, &ids(&["a", "b"]), BacklogQueueSyncMode::Sync)
                .expect("queue should change");
        assert_eq!(render(&synced), "- do [#a]\n- do [#b]\npreset spec\n");
    }

    #[test]
    fn sync_mode_preserves_manual_free_text_queue_edits() {
        let entries = parse("- test\n- do [#old]\n").unwrap();
        let synced =
            sync_backlog_into_queue(&entries, &ids(&["a", "b"]), BacklogQueueSyncMode::Sync)
                .expect("queue should change");
        assert_eq!(render(&synced), "- test\n- do [#a]\n- do [#b]\n");
    }

    #[test]
    fn review_first_sync_preserve_keeps_nested_prompt_preset_leaf() {
        // #review-first-sync-preserve: the parent URL is a group label and its
        // nested `#review` leaf is an operator-authored prompt-preset invocation,
        // not a stale backlog mirror id. The first `queue=sync` maintenance pass
        // must replace only the canonical top-level mirror row.
        let entries = parse(concat!(
            "- https://github.com/example/sample-api/pull/762\n",
            "  - #review\n",
            "- do [#stale]\n",
        ))
        .unwrap();
        let synced =
            sync_backlog_into_queue(&entries, &ids(&["active"]), BacklogQueueSyncMode::Sync)
                .expect("stale mirror row should be replaced");

        assert_eq!(
            render(&synced),
            concat!(
                "- https://github.com/example/sample-api/pull/762\n",
                "  - #review\n",
                "- do [#active]\n",
            )
        );
    }

    #[test]
    fn sync_mode_idempotent_when_already_mirrored() {
        let entries = parse("- do [#a]\n- do [#b]\n").unwrap();
        assert!(
            sync_backlog_into_queue(&entries, &ids(&["a", "b"]), BacklogQueueSyncMode::Sync)
                .is_none(),
            "already-mirrored queue must not re-mutate"
        );
    }

    #[test]
    fn append_mode_adds_only_missing_ids_at_tail() {
        let entries = parse("- do [#a]\n").unwrap();
        let synced = sync_backlog_into_queue(
            &entries,
            &ids(&["a", "b", "c"]),
            BacklogQueueSyncMode::Append,
        )
        .expect("queue should change");
        assert_eq!(render(&synced), "- do [#a]\n- do [#b]\n- do [#c]\n");
    }

    #[test]
    fn append_mode_does_not_duplicate_id_from_sibling_run() {
        let entries = parse("- do [#a]\n").unwrap();
        let sibling_ids = ["closed".to_string()].into_iter().collect();
        let synced = sync_backlog_into_queue_with_external_ids(
            &entries,
            &ids(&["a", "closed", "b"]),
            BacklogQueueSyncMode::Append,
            &sibling_ids,
        )
        .expect("only the genuinely absent id should be appended");
        assert_eq!(render(&synced), "- do [#a]\n- do [#b]\n");
    }

    #[test]
    fn append_mode_skips_struck_completed_ids() {
        // A consumed/struck item must not be re-appended.
        let entries = parse("- ~do [#a]~\n").unwrap();
        assert!(
            sync_backlog_into_queue(&entries, &ids(&["a"]), BacklogQueueSyncMode::Append).is_none(),
            "struck id should count as present"
        );
    }

    #[test]
    fn append_mode_treats_multi_id_line_as_all_present() {
        // #provauth2: a manually-authored multi-id line `[#a] [#b] [#c]` must
        // mark a, b AND c as already-present, so the backlog→queue mirror does
        // NOT re-add the trailing ids as duplicate `do [#id]` lines. Before the
        // multi-id fix, only `a` (the first `#id`) counted, so b and c
        // proliferated as duplicates on every preflight.
        let entries = parse("- [#a] [#b] [#c]\n").unwrap();
        assert!(
            sync_backlog_into_queue(
                &entries,
                &ids(&["a", "b", "c"]),
                BacklogQueueSyncMode::Append
            )
            .is_none(),
            "every id on a multi-id line must count as present (no duplicate re-add)"
        );
    }

    #[test]
    fn append_mode_adds_only_the_genuinely_missing_id_past_a_multi_id_line() {
        // The multi-id line covers a/b/c; only `d` is genuinely absent and is
        // the single item appended.
        let entries = parse("- [#a] [#b] [#c]\n").unwrap();
        let synced = sync_backlog_into_queue(
            &entries,
            &ids(&["a", "b", "c", "d"]),
            BacklogQueueSyncMode::Append,
        )
        .expect("a genuinely missing id should append");
        assert_eq!(render(&synced), "- [#a] [#b] [#c]\n- do [#d]\n");
    }

    #[test]
    fn prepend_mode_inserts_missing_ids_at_front_in_backlog_order() {
        let entries = parse("- do [#z]\n").unwrap();
        let synced = sync_backlog_into_queue(
            &entries,
            &ids(&["a", "b", "z"]),
            BacklogQueueSyncMode::Prepend,
        )
        .expect("queue should change");
        assert_eq!(render(&synced), "- do [#a]\n- do [#b]\n- do [#z]\n");
    }

    #[test]
    fn sync_dedupes_and_normalizes_case() {
        let entries: Vec<QueueEntry> = Vec::new();
        let synced =
            sync_backlog_into_queue(&entries, &ids(&["A", "a", "B"]), BacklogQueueSyncMode::Sync)
                .expect("queue should change");
        assert_eq!(render(&synced), "- do [#a]\n- do [#b]\n");
    }

    #[test]
    fn sort_prompts_by_priority_orders_do_prompts() {
        let entries = parse("- do [#a]\n- do [#b]\n- do [#c]\n").unwrap();
        let mut rank = std::collections::HashMap::new();
        rank.insert("a".to_string(), 3u8);
        rank.insert("b".to_string(), 1u8);
        rank.insert("c".to_string(), 2u8);
        let sorted = sort_prompts_by_priority(&entries, &rank, &std::collections::HashSet::new())
            .expect("order should change");
        assert_eq!(render(&sorted), "- do [#b]\n- do [#c]\n- do [#a]\n");
    }

    #[test]
    fn sort_prompts_by_priority_keeps_non_prompts_in_place() {
        let entries = parse("preset spec\n- do [#a]\n- do [#b]\n").unwrap();
        let mut rank = std::collections::HashMap::new();
        rank.insert("a".to_string(), 2u8);
        rank.insert("b".to_string(), 1u8);
        let sorted = sort_prompts_by_priority(&entries, &rank, &std::collections::HashSet::new())
            .expect("order should change");
        // preset stays at index 0; prompts reorder among themselves.
        assert_eq!(render(&sorted), "preset spec\n- do [#b]\n- do [#a]\n");
    }

    #[test]
    fn sort_prompts_by_priority_idempotent_when_ordered() {
        let entries = parse("- do [#a]\n- do [#b]\n").unwrap();
        let mut rank = std::collections::HashMap::new();
        rank.insert("a".to_string(), 1u8);
        rank.insert("b".to_string(), 2u8);
        assert!(
            sort_prompts_by_priority(&entries, &rank, &std::collections::HashSet::new()).is_none()
        );
    }

    #[test]
    fn backlog_sourced_item_appends_after_pre_existing_freetext() {
        // #backlog-queue-append-stable: a backlog-sourced `do [#a]` (id in the
        // active backlog) stays APPENDED after a pre-existing non-annotated
        // free-text prompt under `priority`, instead of floating above it by rank.
        // The operator directive: "append, not prepend, even with non-annotated
        // items in the queue."
        let entries = parse("- review the spec draft\n- do [#a]\n").unwrap();
        let mut rank = std::collections::HashMap::new();
        rank.insert("a".to_string(), 1u8); // best rank — would float to top if not held
        let backlog: std::collections::HashSet<String> = ["a".to_string()].into_iter().collect();
        // Held to the tail → already in document order → no reorder.
        assert!(sort_prompts_by_priority(&entries, &rank, &backlog).is_none());
        // #qauthorder: the pre-existing free-text line is now position-locked at
        // its authored slot (anchored without a pin), so even WITHOUT
        // append-stability (empty backlog set) the `do [#a]` item never floats
        // above it — the pre-#qauthorder "prepend by rank" escape hatch is gone.
        // Free-text anchoring subsumes append-stability for the free-text-vs-do
        // case; append-stability still governs do-vs-do ordering.
        assert!(
            sort_prompts_by_priority(&entries, &rank, &std::collections::HashSet::new()).is_none(),
            "free-text is position-locked: a backlog item must not bubble above it"
        );
    }

    #[test]
    fn backlog_sourced_group_preserves_rank_after_pre_existing() {
        // The backlog-sourced group sorts after the pre-existing free-text prompt,
        // but keeps backlog-rank order among its own members.
        let entries = parse("- manual note\n- do [#a]\n- do [#b]\n").unwrap();
        let mut rank = std::collections::HashMap::new();
        rank.insert("a".to_string(), 5u8);
        rank.insert("b".to_string(), 1u8); // better rank → before #a within the group
        let backlog: std::collections::HashSet<String> =
            ["a".to_string(), "b".to_string()].into_iter().collect();
        let sorted = sort_prompts_by_priority(&entries, &rank, &backlog).expect("group reorders");
        assert_eq!(render(&sorted), "- manual note\n- do [#b]\n- do [#a]\n");
    }

    #[test]
    fn pinned_backlog_sourced_item_is_exempt_from_append_stable() {
        // A pin is an explicit position signal that outranks append-stability: an
        // operator-pinned backlog item keeps its slot and is not dragged to the
        // tail (#7r2s pins genuinely operator-typed lines, so they are exempt).
        let entries = parse("- __prioritized__ do [#a]\n- free text prompt\n").unwrap();
        let rank = std::collections::HashMap::new();
        let backlog: std::collections::HashSet<String> = ["a".to_string()].into_iter().collect();
        // Operator pin holds slot 0; the lone free-text prompt has no peer to swap
        // with → nothing moves (the pinned backlog item is NOT pushed past it).
        assert!(sort_prompts_by_priority(&entries, &rank, &backlog).is_none());
    }

    #[test]
    fn backlog_sourced_append_stable_applies_in_dag_path() {
        // The append-stable group key also governs the auto-dag tie-break: with a
        // real `after=` edge, a backlog-sourced dependent still sorts after the
        // pre-existing free-text prompt among the ready set.
        let entries = parse("- free text\n- do [#a]\n- do [#b]\n").unwrap();
        let mut rank = std::collections::HashMap::new();
        rank.insert("a".to_string(), 5u8);
        rank.insert("b".to_string(), 1u8);
        let mut deps: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        deps.insert("a".to_string(), vec!["b".to_string()]); // #a after #b
        let backlog: std::collections::HashSet<String> =
            ["a".to_string(), "b".to_string()].into_iter().collect();
        let sorted =
            sort_prompts_by_dag(&entries, &rank, &deps, &backlog).expect("dep edge reorders");
        // #b precedes #a (edge), and the whole backlog group stays after the
        // pre-existing free-text prompt.
        assert_eq!(render(&sorted), "- free text\n- do [#b]\n- do [#a]\n");
    }

    #[test]
    fn operator_pin_stays_in_place_while_unpinned_reorder() {
        // #queue-operator-pin-position-lock: a `__prioritized__` operator pin
        // stays at its authored slot; only the unpinned prompts reorder around it.
        let entries = parse("- do [#c]\n- __prioritized__ do [#b]\n- do [#a]\n").unwrap();
        let mut rank = std::collections::HashMap::new();
        rank.insert("a".to_string(), 1u8); // best rank → first among unpinned
        rank.insert("b".to_string(), 9u8); // worst rank, but pinned → frozen in middle
        rank.insert("c".to_string(), 2u8);
        let sorted = sort_prompts_by_priority(&entries, &rank, &std::collections::HashSet::new())
            .expect("unpinned reorder");
        // Pin #b holds slot 1; unpinned #a (rank1) and #c (rank2) fill slots 0,2.
        assert_eq!(
            render(&sorted),
            "- do [#a]\n- __prioritized__ do [#b]\n- do [#c]\n"
        );
    }

    #[test]
    fn operator_pin_at_bottom_not_floated_to_top() {
        // The exact operator complaint: a pinned item at the bottom must NOT be
        // hoisted to the top by the priority attribute — it stays put.
        let entries = parse("- do [#a]\n- __prioritized__ do [#b]\n").unwrap();
        let mut rank = std::collections::HashMap::new();
        rank.insert("a".to_string(), 1u8);
        rank.insert("b".to_string(), 9u8);
        // #a is already in rank order at slot 0 and the pin is anchored at slot 1
        // → nothing moves.
        assert!(
            sort_prompts_by_priority(&entries, &rank, &std::collections::HashSet::new()).is_none()
        );
    }

    #[test]
    fn operator_pins_hold_their_slots_unpinned_reorder_around() {
        // Multiple operator pins each hold their own slot; the unpinned prompts
        // reorder among the remaining slots in rank order.
        let entries =
            parse("- do [#a]\n- __prioritized__ [#z]\n- do [#b]\n- __prioritized__ [#y]\n")
                .unwrap();
        let mut rank = std::collections::HashMap::new();
        rank.insert("a".to_string(), 2u8);
        rank.insert("b".to_string(), 1u8);
        let sorted = sort_prompts_by_priority(&entries, &rank, &std::collections::HashSet::new())
            .expect("unpinned reorder");
        // Pins #z, #y stay at slots 1,3; unpinned #b (rank1), #a (rank2) fill 0,2.
        assert_eq!(
            render(&sorted),
            "- do [#b]\n- __prioritized__ [#z]\n- do [#a]\n- __prioritized__ [#y]\n"
        );
    }

    #[test]
    fn prioritized_marker_release_reverts_to_rank_order() {
        // Deleting the marker drops the item back into rank-ordered position.
        let entries = parse("- do [#a]\n- do [#b]\n").unwrap();
        let mut rank = std::collections::HashMap::new();
        rank.insert("a".to_string(), 2u8);
        rank.insert("b".to_string(), 1u8);
        let sorted = sort_prompts_by_priority(&entries, &rank, &std::collections::HashSet::new())
            .expect("rank reorders");
        assert_eq!(render(&sorted), "- do [#b]\n- do [#a]\n");
    }

    #[test]
    fn operator_pin_position_locked_with_empty_rank_map() {
        // No backlog priority at all: the operator pin stays exactly where placed
        // (previously it floated to the top — that is the behavior being removed).
        let entries = parse("- do [#a]\n- __prioritized__ do [#b]\n").unwrap();
        let rank = std::collections::HashMap::new();
        assert!(
            sort_prompts_by_priority(&entries, &rank, &std::collections::HashSet::new()).is_none()
        );
    }

    #[test]
    fn is_prioritized_detects_marker() {
        assert!(is_prioritized("__prioritized__ do [#x]"));
        assert!(is_prioritized("  __prioritized__ [#x]"));
        assert!(!is_prioritized("do [#x]"));
        assert!(!is_prioritized("not __prioritized__ here"));
    }

    #[test]
    fn operator_pin_anchored_while_agent_pin_floats_among_movable() {
        // #queue-agent-vs-operator-pin-tier + #queue-operator-pin-position-lock:
        // the operator pin (__) is anchored at its slot; among the remaining
        // (movable) slots the agent pin (_) still floats above unpinned.
        let entries = parse(concat!(
            "- do [#a]\n",
            "- _prioritized_ do [#b]\n",
            "- __prioritized__ do [#c]\n",
        ))
        .unwrap();
        let mut rank = std::collections::HashMap::new();
        rank.insert("a".to_string(), 1u8); // best rank, but unpinned
        rank.insert("b".to_string(), 5u8);
        rank.insert("c".to_string(), 9u8); // operator-pinned → stays at slot 2
        let sorted = sort_prompts_by_priority(&entries, &rank, &std::collections::HashSet::new())
            .expect("agent pin floats");
        // Operator pin #c stays at the bottom (slot 2); agent pin #b floats above
        // unpinned #a in the two movable slots.
        assert_eq!(
            render(&sorted),
            "- _prioritized_ do [#b]\n- do [#a]\n- __prioritized__ do [#c]\n"
        );
    }

    #[test]
    fn is_agent_prioritized_distinguishes_single_from_double_underscore() {
        assert!(is_agent_prioritized("_prioritized_ do [#x]"));
        assert!(!is_agent_prioritized("__prioritized__ do [#x]")); // operator pin, not agent
        assert!(!is_prioritized("_prioritized_ do [#x]")); // agent pin is not operator pin
        assert!(!is_agent_prioritized("do [#x]"));
    }

    #[test]
    fn pin_markers_accept_both_asterisk_and_underscore_emphasis() {
        // Operator = strong emphasis (** / __); agent = italic emphasis (* / _).
        assert!(is_prioritized("**prioritized** do [#x]"));
        assert!(is_prioritized("__prioritized__ do [#x]"));
        assert!(is_agent_prioritized("*prioritized* do [#x]"));
        assert!(is_agent_prioritized("_prioritized_ do [#x]"));
        // Strong emphasis is operator, never agent — for both spellings.
        assert!(!is_agent_prioritized("**prioritized** do [#x]"));
        assert!(!is_agent_prioritized("__prioritized__ do [#x]"));
    }

    #[test]
    fn pin_shortcode_aliases_resolve_to_tiers() {
        // Operator aliases: :pin:, :pushpin:, 📌, **pin**, __pin__.
        for m in [
            "**prioritized**",
            "__prioritized__",
            "**pin**",
            "__pin__",
            ":pin:",
            ":pushpin:",
            "📌",
        ] {
            assert!(is_prioritized(&format!("{m} do [#x]")), "operator: {m}");
            assert!(
                !is_agent_prioritized(&format!("{m} do [#x]")),
                "not agent: {m}"
            );
        }
        // Agent aliases: _pin_, :round_pushpin:, 📍, *pin*, *prioritized*.
        for m in [
            "*prioritized*",
            "_prioritized_",
            "*pin*",
            "_pin_",
            ":round_pushpin:",
            "📍",
        ] {
            assert!(is_agent_prioritized(&format!("{m} do [#x]")), "agent: {m}");
            assert!(
                !is_prioritized(&format!("{m} do [#x]")),
                "not operator: {m}"
            );
        }
        // Tier ordering with emoji shortcodes: the operator pin (:pushpin:) is
        // position-locked at its slot; the agent pin (:round_pushpin:) floats
        // above the unpinned prompt among the remaining slots.
        let entries = parse(concat!(
            "- do [#a]\n",
            "- :round_pushpin: do [#b]\n",
            "- :pushpin: do [#c]\n",
        ))
        .unwrap();
        let mut rank = std::collections::HashMap::new();
        rank.insert("a".to_string(), 1u8);
        let sorted = sort_prompts_by_priority(&entries, &rank, &std::collections::HashSet::new())
            .expect("tiers reorder");
        assert_eq!(
            render(&sorted),
            "- :round_pushpin: do [#b]\n- do [#a]\n- :pushpin: do [#c]\n"
        );
    }

    #[test]
    fn dag_orders_dependency_before_dependent() {
        // #queue-auto-dag-priority: `after=#a` forces #a before #b even though #b
        // has the better priority rank.
        let entries = parse("- do [#b]\n- do [#a]\n").unwrap();
        let mut rank = std::collections::HashMap::new();
        rank.insert("b".to_string(), 1u8); // best rank
        rank.insert("a".to_string(), 9u8);
        let mut deps = std::collections::HashMap::new();
        deps.insert("b".to_string(), vec!["a".to_string()]); // b after a
        let sorted = sort_prompts_by_dag(&entries, &rank, &deps, &std::collections::HashSet::new())
            .expect("dep reorders");
        assert_eq!(render(&sorted), "- do [#a]\n- do [#b]\n");
    }

    #[test]
    fn dag_blocker_outranks_pin() {
        // A pinned item that depends on an unpinned item cannot float above it.
        let entries = parse("- :pushpin: do [#b]\n- do [#a]\n").unwrap();
        let rank = std::collections::HashMap::new();
        let mut deps = std::collections::HashMap::new();
        deps.insert("b".to_string(), vec!["a".to_string()]); // pinned b after a
        let sorted = sort_prompts_by_dag(&entries, &rank, &deps, &std::collections::HashSet::new())
            .expect("blocker wins");
        assert_eq!(render(&sorted), "- do [#a]\n- :pushpin: do [#b]\n");
    }

    #[test]
    fn dag_operator_pin_position_locked_with_movable_edges() {
        // #queue-operator-pin-position-lock-dag: with `after=#id` edges among the
        // movable prompts, the operator pin must stay anchored at its document
        // slot — not float to the front by tier — while the movable prompts
        // reorder around it to satisfy the dependency.
        let entries = parse("- do [#y] after=#x\n- :pushpin: do [#p]\n- do [#x]\n").unwrap();
        let rank = std::collections::HashMap::new();
        let deps = std::collections::HashMap::new();
        let sorted = sort_prompts_by_dag(&entries, &rank, &deps, &std::collections::HashSet::new())
            .expect("movable edge reorders around pin");
        assert_eq!(
            render(&sorted),
            "- do [#x]\n- :pushpin: do [#p]\n- do [#y] after=#x\n"
        );
    }

    #[test]
    fn dag_operator_pin_no_spurious_reorder_with_edges() {
        // The pin is already at its anchored slot and the movable order already
        // satisfies the edge → the DAG sort must not spuriously float the pin
        // forward (the pre-fix bug returned `#p, #x, #y`). It returns None.
        let entries = parse("- do [#x]\n- :pushpin: do [#p]\n- do [#y] after=#x\n").unwrap();
        let rank = std::collections::HashMap::new();
        let deps = std::collections::HashMap::new();
        assert!(
            sort_prompts_by_dag(&entries, &rank, &deps, &std::collections::HashSet::new())
                .is_none(),
            "operator pin at its slot with a satisfied edge must not be reordered"
        );
    }

    #[test]
    fn dag_returns_none_without_edges() {
        let entries = parse("- do [#a]\n- do [#b]\n").unwrap();
        let rank = std::collections::HashMap::new();
        let deps = std::collections::HashMap::new();
        assert!(
            sort_prompts_by_dag(&entries, &rank, &deps, &std::collections::HashSet::new())
                .is_none()
        );
    }

    #[test]
    fn dag_inline_after_token_on_queue_prompt() {
        // `after=#a` declared inline on the queue prompt text (not via backlog).
        let entries = parse("- do [#b] after=#a\n- do [#a]\n").unwrap();
        let rank = std::collections::HashMap::new();
        let deps = std::collections::HashMap::new();
        let sorted = sort_prompts_by_dag(&entries, &rank, &deps, &std::collections::HashSet::new())
            .expect("inline dep reorders");
        assert_eq!(render(&sorted), "- do [#a]\n- do [#b] after=#a\n");
    }

    /// `#17jk`: a free-text leaf must be usable as an `after=` target.
    ///
    /// `after=` resolves only through `id_to_idx`, which was built solely from
    /// `entry_do_id`, so an ordered list of id-less free-text prompts could not
    /// compile to dependency edges at all.
    ///
    /// The fix keys them by the existing content-derived identity rather than by
    /// minting a visible `[#id]` into the line — these are operator-authored
    /// lines and `#qauthorder` forbids mutating their visible text to hold a
    /// slot, directing that a stable identity be used instead.
    #[test]
    fn dag_free_text_leaf_is_an_after_target() {
        let entries = parse("- do [#b] after=deploy\n- deploy\n").unwrap();
        let rank = std::collections::HashMap::new();
        let deps = std::collections::HashMap::new();
        let sorted = sort_prompts_by_dag(&entries, &rank, &deps, &std::collections::HashSet::new())
            .expect("a free-text leaf should resolve as an after= target");
        assert_eq!(
            render(&sorted),
            "- deploy\n- do [#b] after=deploy\n",
            "the free-text prerequisite must be ordered before its dependent"
        );
    }

    /// The free-text line's own text must be untouched by becoming addressable —
    /// no minted id, no injected marker (`#qauthorder`).
    #[test]
    fn dag_free_text_leaf_target_text_is_not_mutated() {
        let entries = parse("- do [#b] after=deploy\n- deploy\n").unwrap();
        let rank = std::collections::HashMap::new();
        let deps = std::collections::HashMap::new();
        let sorted = sort_prompts_by_dag(&entries, &rank, &deps, &std::collections::HashSet::new())
            .expect("reorders");
        let out = render(&sorted);
        assert!(out.contains("- deploy\n"));
        assert!(
            !out.contains("[#deploy"),
            "no id may be minted into the operator's line"
        );
    }

    /// A real `#id` must still win when a free-text line's identity collides
    /// with it — id-backed resolution is registered first and must be unchanged.
    #[test]
    fn dag_real_id_wins_over_colliding_free_text_identity() {
        let entries = parse("- do [#c] after=a\n- do [#a]\n- a\n").unwrap();
        let rank = std::collections::HashMap::new();
        let deps = std::collections::HashMap::new();
        let sorted = sort_prompts_by_dag(&entries, &rank, &deps, &std::collections::HashSet::new());
        if let Some(s) = sorted {
            let out = render(&s);
            assert!(
                out.find("- do [#a]").unwrap() < out.find("- do [#c]").unwrap(),
                "after=a must resolve to the #a prompt, not the free-text `a` line: {out}"
            );
            assert_eq!(prompts(&s).len(), 3, "no prompt may be dropped");
        }
    }

    /// `#17jk`: an ordered list of free-text leaves already executes in order —
    /// no dependency edges required.
    ///
    /// The item frames id-less free-text leaves as unable to "compile to
    /// dependency edges at all", which is true, but for the driving use case
    /// (`#dagdraingate`/`#queuenest` ordered lists) edges are not what provides
    /// the ordering: the queue drains in document order, and the DAG sort
    /// returns `None` here precisely because there is nothing to reorder.
    ///
    /// Pinned so a future `after=` syntax addition is justified by a real
    /// cross-reference need rather than by an ordering problem that does not
    /// exist.
    #[test]
    fn ordered_free_text_leaves_execute_in_document_order_without_edges() {
        let entries = parse("- first step\n- second step\n- third step\n").unwrap();
        let rank = std::collections::HashMap::new();
        let deps = std::collections::HashMap::new();
        assert!(
            sort_prompts_by_dag(&entries, &rank, &deps, &std::collections::HashSet::new())
                .is_none(),
            "ordered free-text leaves need no reordering; document order is the order"
        );
    }

    #[test]
    fn dag_cycle_does_not_drop_prompts() {
        // a after b, b after a → cycle; both still emitted (priority order).
        let entries = parse("- do [#a]\n- do [#b]\n").unwrap();
        let rank = std::collections::HashMap::new();
        let mut deps = std::collections::HashMap::new();
        deps.insert("a".to_string(), vec!["b".to_string()]);
        deps.insert("b".to_string(), vec!["a".to_string()]);
        let sorted = sort_prompts_by_dag(&entries, &rank, &deps, &std::collections::HashSet::new());
        // Either reordered or None (already-ordered), but never fewer prompts.
        if let Some(s) = sorted {
            assert_eq!(prompts(&s).len(), 2);
        }
    }

    #[test]
    fn completed_item_renders_double_tilde_strikethrough() {
        // #queue-strike-on-complete: a completed single-line item renders as
        // markdown strikethrough (`~~x~~`), and round-trips through the parser.
        let entries = vec![QueueEntry::Completed(QueuePrompt {
            note: None,
            text: "do [#x]".to_string(),
            multiline: false,
            indent: 0,
            ordered_marker: None,
        })];
        let rendered = render(&entries);
        assert_eq!(rendered, "- ~~do [#x]~~\n");
        // Legacy single-tilde residue still parses back as Completed.
        let reparsed = parse("- ~~do [#x]~~\n").unwrap();
        assert!(matches!(&reparsed[0], QueueEntry::Completed(p) if p.text == "do [#x]"));
        let legacy = parse("- ~do [#x]~\n").unwrap();
        assert!(matches!(&legacy[0], QueueEntry::Completed(p) if p.text == "do [#x]"));
    }

    #[test]
    fn item_after_deps_parses_tokens() {
        assert_eq!(
            agent_doc_element_backlog::backlog::item_after_deps("do the thing after=#a"),
            vec!["a".to_string()]
        );
        assert_eq!(
            agent_doc_element_backlog::backlog::item_after_deps("x after=#a,#b more"),
            vec!["a".to_string(), "b".to_string()]
        );
        // word-boundary guard: `hereafter=` must not match.
        assert!(agent_doc_element_backlog::backlog::item_after_deps("hereafter=#a").is_empty());
    }

    #[test]
    fn pin_tiers_with_asterisk_emphasis() {
        // Operator pin (**strong**) is position-locked at slot 2; agent pin
        // (*italic*) floats above the unpinned prompt in the movable slots.
        let entries = parse(concat!(
            "- do [#a]\n",
            "- *prioritized* do [#b]\n",
            "- **prioritized** do [#c]\n",
        ))
        .unwrap();
        let mut rank = std::collections::HashMap::new();
        rank.insert("a".to_string(), 1u8);
        let sorted = sort_prompts_by_priority(&entries, &rank, &std::collections::HashSet::new())
            .expect("tiers reorder");
        assert_eq!(
            render(&sorted),
            "- *prioritized* do [#b]\n- do [#a]\n- **prioritized** do [#c]\n"
        );
    }

    #[test]
    fn dedup_live_prompts_collapses_duplicate_live_prompt() {
        // #adoc-queue-ipc-drift: a merge-duplicated live head must collapse to one,
        // while Completed residue / Preset entries are preserved.
        let entries = parse(concat!(
            "preset #spec-test-build-install-commit-push\n",
            "- ~do [#adoc-sqlite-seam]~\n",
            "- do [#adoc-orch-shim-cleanup]\n",
            "- do [#adoc-orch-shim-cleanup]\n",
        ))
        .unwrap();
        let deduped = dedup_live_prompts(&entries).expect("duplicate should be collapsed");
        assert_eq!(
            prompts(&deduped).len(),
            1,
            "duplicate live prompt collapses to one: {deduped:?}"
        );
        assert_eq!(
            deduped
                .iter()
                .filter(|e| matches!(e, QueueEntry::Completed(_)))
                .count(),
            1
        );
        assert!(deduped.iter().any(|e| matches!(e, QueueEntry::Preset(_))));
    }

    #[test]
    fn dedup_live_prompts_preserves_free_text_duplicates() {
        let entries = parse(concat!("- do deploy\n", "- do deploy\n")).unwrap();
        let deduped = dedup_live_prompts(&entries);
        assert!(
            deduped.is_none(),
            "free-text duplicate prompts should stay as user intent"
        );
        assert_eq!(
            prompts(&entries).len(),
            2,
            "free-text duplicate prompts are intentionally preserved: {entries:?}"
        );
    }

    #[test]
    fn dedup_live_prompts_noop_without_duplicates() {
        let entries = parse("- do [#a]\n- do [#b]\n").unwrap();
        assert!(
            dedup_live_prompts(&entries).is_none(),
            "no duplicates → no mutation"
        );
    }

    #[test]
    fn dedup_live_prompts_collapses_pin_prefixed_id_duplicate() {
        // #qdup-pin-prefix: a re-pinned id-backed head (`:pushpin: do [#x]`) must
        // collapse against its unpinned twin (`do [#x]`) — the pin marker is a
        // priority annotation, not part of the queue identity. Before the fix the
        // pin prefix defeated the `do [#` identity check, so the duplicate
        // accumulated visibly in the queue.
        let entries = parse(concat!(
            "- do [#x]\n",
            "- :pushpin: do [#x]\n",
            "- :round_pushpin: Do [#x]\n",
        ))
        .unwrap();
        let deduped =
            dedup_live_prompts(&entries).expect("pin-prefixed id duplicates should collapse");
        assert_eq!(
            prompts(&deduped).len(),
            1,
            "all three same-id heads collapse to the first occurrence: {deduped:?}"
        );
        assert_eq!(render(&deduped), "- do [#x]\n");
    }

    #[test]
    fn dedup_bare_id_reference_heads_collapses_mirror_duplicates() {
        // #qdup-bare-id: the backlog→queue mirror emits a BARE `[#id]` head (no `do`).
        // The operator-reported "agent-doc duplicated my queue items" bug was
        // `[#sqedit-race]` / `[#qpausemix-verify]` appearing twice. Bare reference
        // dups collapse; `do [#id]` directive dups are PRESERVED (intentional intent,
        // #queue-dedup-destroys-intentional-duplicates); free-text is preserved.
        let entries = parse(concat!(
            "- [#sqedit-race]\n",
            "- [#qpausemix-verify]\n",
            "- [#sqedit-race]\n",                  // bare duplicate → collapse
            "- :pushpin: [#qpausemix-verify]\n",   // pinned bare dup → collapse
            "- #sqedit-race\n",                    // unbracketed bare dup → collapse
            "- do [#sqedit-race]\n",               // `do` directive → PRESERVED
            "- do [#sqedit-race]\n",               // intentional `do` duplicate → PRESERVED
            "- #sqedit-race continue the drain\n", // free-text citing an id → PRESERVED
        ))
        .unwrap();
        let deduped = dedup_bare_id_reference_heads(&entries)
            .expect("bare id-reference duplicates should collapse");
        assert_eq!(
            render(&deduped),
            concat!(
                "- [#sqedit-race]\n",
                "- [#qpausemix-verify]\n",
                "- do [#sqedit-race]\n",
                "- do [#sqedit-race]\n",
                "- #sqedit-race continue the drain\n",
            ),
            "bare refs collapse to first; do-directives + free-text preserved: {deduped:?}"
        );
    }

    // ---- #qauthorder: operator-authored free-text order ----

    #[test]
    fn dedup_free_text_heads_collapses_duplicate_operator_line() {
        // The live repro: an operator's free-text line (committed once) re-emitted
        // twice by convergence. Free-text dedup collapses the artifact copy back
        // to the authored count, leaving id-backed heads untouched.
        let snapshot =
            parse("- do [#a]\n- keep operator order, do not bubble to the top\n- do [#b]\n")
                .unwrap();
        let entries = parse(concat!(
            "- do [#a]\n",
            "- keep operator order, do not bubble to the top\n",
            "- keep operator order, do not bubble to the top\n",
            "- do [#b]\n",
        ))
        .unwrap();
        let deduped = dedup_free_text_heads(&entries, &snapshot)
            .expect("artifact copy beyond authored count should collapse");
        assert_eq!(
            render(&deduped),
            "- do [#a]\n- keep operator order, do not bubble to the top\n- do [#b]\n"
        );
    }

    #[test]
    fn dedup_free_text_heads_collapses_pin_variant_and_struck_duplicates() {
        // A re-emit that only differs by an injected `:pushpin:` still collapses
        // (the snapshot committed one struck copy; convergence doubled it).
        let snapshot = parse("- ~~items added by operator stay in document order~~\n").unwrap();
        let entries = parse(concat!(
            "- ~~:pushpin: items added by operator stay in document order~~\n",
            "- ~~items added by operator stay in document order~~\n",
        ))
        .unwrap();
        let deduped = dedup_free_text_heads(&entries, &snapshot)
            .expect("struck pin-variant artifact copy should collapse");
        assert_eq!(
            render(&deduped),
            "- ~~:pushpin: items added by operator stay in document order~~\n"
        );
    }

    #[test]
    fn dedup_free_text_heads_preserves_intentional_authored_duplicate() {
        // #queue-dedup-destroys-intentional-duplicates: two identical free-text
        // lines that the operator COMMITTED (present twice in the snapshot) are
        // intentional "run it twice" intent and must survive.
        let snapshot = parse("- do deploy\n- do deploy\n").unwrap();
        let entries = parse("- do deploy\n- do deploy\n").unwrap();
        assert!(
            dedup_free_text_heads(&entries, &snapshot).is_none(),
            "authored duplicate count must be preserved"
        );
    }

    #[test]
    fn dedup_free_text_heads_preserves_distinct_lines_and_id_heads() {
        // Distinct free-text lines stay; intentional `do [#id]` duplicates are the
        // id-keyed dedups' concern, not this one (left untouched here).
        let entries = parse("- first note\n- second note\n- do [#a]\n- do [#a]\n").unwrap();
        assert!(
            dedup_free_text_heads(&entries, &entries).is_none(),
            "distinct free-text + do-dups → no free-text collapse"
        );
    }

    #[test]
    fn progressive_free_text_heads_keep_only_the_complete_editor_snapshot() {
        let entries = parse(concat!(
            "- Does the API return\n",
            "- Does the API return the generic\n",
            "- Does the API return the generic forbidden message?\n",
        ))
        .unwrap();
        let collapsed = collapse_progressive_free_text_heads(&entries, &[])
            .expect("progressive editor snapshots should collapse");
        assert_eq!(
            render(&collapsed),
            "- Does the API return the generic forbidden message?\n"
        );
    }

    #[test]
    fn progressive_free_text_heads_collapse_non_prefix_rewrite_synthesis() {
        let entries = parse(concat!(
            "- Refresh fixture 42\n",
            "- Prepare sample\n",
            "- Prepare sample and refresh fixture 42\n",
        ))
        .unwrap();
        let collapsed = collapse_progressive_free_text_heads(&entries, &[])
            .expect("the final synthesis should supersede both raced drafts");
        assert_eq!(
            render(&collapsed),
            "- Prepare sample and refresh fixture 42\n"
        );
    }

    #[test]
    fn progressive_free_text_heads_preserve_non_synthesized_fresh_prompts() {
        let entries = parse("- refresh 42\n- rebase\n- publish release\n").unwrap();
        assert!(collapse_progressive_free_text_heads(&entries, &[]).is_none());
    }

    #[test]
    fn progressive_free_text_heads_preserve_committed_prefix_items() {
        let snapshot = parse("- investigate\n- investigate the timeout\n").unwrap();
        assert!(
            collapse_progressive_free_text_heads(&snapshot, &snapshot).is_none(),
            "committed prefix-shaped items are intentional queue entries"
        );
    }

    #[test]
    fn progressive_free_text_heads_replace_one_baseline_version_with_its_live_extension() {
        let snapshot = parse("- review the change.\n").unwrap();
        let entries = parse(concat!(
            "- review the change.\n",
            "- review the change. How is the final revision handled?\n",
        ))
        .unwrap();
        let collapsed = collapse_progressive_free_text_heads(&entries, &snapshot)
            .expect("a live extension must supersede the one stale baseline version");
        assert_eq!(
            render(&collapsed),
            "- review the change. How is the final revision handled?\n"
        );
    }

    #[test]
    fn progressive_free_text_heads_preserve_duplicate_baseline_versions() {
        let snapshot = parse("- investigate\n- investigate\n").unwrap();
        let entries = parse(concat!(
            "- investigate\n",
            "- investigate the timeout\n",
            "- investigate\n",
        ))
        .unwrap();
        assert!(
            collapse_progressive_free_text_heads(&entries, &snapshot).is_none(),
            "a duplicated committed prefix is intentional authored multiplicity"
        );
    }

    #[test]
    fn progressive_free_text_heads_preserve_a_fresh_two_item_prefix_pair() {
        let entries = parse("- investigate\n- investigate the timeout\n").unwrap();
        assert!(
            collapse_progressive_free_text_heads(&entries, &[]).is_none(),
            "two fresh prefix-shaped prompts are not enough evidence of a projection retry chain"
        );
    }

    #[test]
    fn progressive_free_text_heads_collapse_long_raced_pair_in_either_order() {
        let current = "In sample-app, describe setup and add installation usage docs with Python 3.14 and other dependencies.";
        let stale =
            "In sample-app, describe setup and add installation usage docs with Python 3.14.";
        for body in [
            format!("- {current}\n- {stale}\n"),
            format!("- {stale}\n- {current}\n"),
        ] {
            let entries = parse(&body).unwrap();
            let collapsed = collapse_progressive_free_text_heads(&entries, &[])
                .expect("the retained current spelling must replace the stale revision");
            assert_eq!(render(&collapsed), format!("- {current}\n"));
        }
    }

    #[test]
    fn progressive_free_text_heads_collapse_a_midword_prefix_pair() {
        let current = "Is there a UI that shows which reports are downloaded for offline usage?";
        let stale = "Is there a UI that shows which reports are downloaded for off";
        for body in [
            format!("- {current}\n- {stale}\n"),
            format!("- {stale}\n- {current}\n"),
        ] {
            let entries = parse(&body).unwrap();
            let collapsed = collapse_progressive_free_text_heads(&entries, &[])
                .expect("a mid-word prefix is one typed row, not a second head");
            assert_eq!(render(&collapsed), format!("- {current}\n"));
        }
    }

    #[test]
    fn raced_free_text_revisions_collapse_interleaved_sdk_demo_edits() {
        let oauth = "I signed in the Boss Room demo. Are we using the real OAuth flow on localhost using the SBX credentials?";
        let chat_seed = "I sent a test message to the Boss Room demo. ![img_41.png](img_41.png)";
        let chat_website = "I sent a test message to the Boss Room demo. It still says \"you(sending)\". Is the chat integrated and working? ![img_41.png](img_41.png). What room was created? Can I see it on my localhost chat rooms on the haiven website?";
        let chat_frontend = "I sent a test message to the Boss Room demo. It still says \"you(sending)\". Is the chat integrated and working? ![img_41.png](img_41.png). What room was created? Can I see it on my localhost chat rooms on the haiven frontend?";
        let snapshot = parse(&format!("- 🟡 {oauth}\n- 🟡 {chat_seed}\n")).unwrap();
        let raced = parse(&format!(
            "- ⚠️ {oauth}\n- ⚠️ {oauth}\n- ⚠️ {chat_website}\n- ⚠️ {oauth}\n- 🟡 {chat_frontend}\n"
        ))
        .unwrap();

        let deduped = dedup_free_text_heads(&raced, &snapshot)
            .expect("exact raced copies should collapse to snapshot multiplicity");
        let collapsed = collapse_raced_free_text_revisions(&deduped, &snapshot)
            .expect("interleaved descendants should collapse to one latest revision");
        assert_eq!(
            render(&collapsed),
            format!("- ⚠️ {oauth}\n- 🟡 {chat_frontend}\n")
        );
    }

    #[test]
    fn raced_free_text_revisions_preserve_ambiguous_or_authored_families() {
        let snapshot = parse(concat!(
            "- This sufficiently long baseline prompt names the alpha deployment target.\n",
            "- This sufficiently long baseline prompt names the alpha deployment target.\n",
            "- This sufficiently long baseline prompt names the beta deployment target.\n",
        ))
        .unwrap();
        let entries = parse(concat!(
            "- This sufficiently long baseline prompt names the alpha deployment target with checks.\n",
            "- This sufficiently long baseline prompt names the alpha deployment target with logs.\n",
            "- This sufficiently long baseline prompt names the alpha and beta deployment target.\n",
        ))
        .unwrap();

        assert!(
            collapse_raced_free_text_revisions(&entries, &snapshot).is_none(),
            "duplicate snapshot families and ambiguous descendants must remain operator-authored work"
        );
    }

    #[test]
    fn progressive_free_text_heads_do_not_cross_distinct_or_id_backed_items() {
        let entries = parse(concat!(
            "- investigate\n",
            "- keep this separate\n",
            "- investigate the timeout\n",
            "- do [#investigate] investigate\n",
            "- do [#investigate] investigate the timeout\n",
        ))
        .unwrap();
        assert!(collapse_progressive_free_text_heads(&entries, &[]).is_none());
    }

    #[test]
    fn dedup_free_text_heads_keeps_live_and_struck_pair() {
        // A live + struck line of the same text is a legitimate "in progress +
        // done" pair (different variant key), not a convergence duplicate.
        let entries = parse("- review the draft\n- ~~review the draft~~\n").unwrap();
        assert!(
            dedup_free_text_heads(&entries, &[]).is_none(),
            "live + struck same-text pair must be preserved"
        );
    }

    #[test]
    fn dedup_free_text_heads_collapses_multiline_phantom_pin_flood() {
        // #rt83qflood: a multiline `:round_pushpin:` actor-switch paste block (a
        // pinned operator line plus a fenced route-error body) re-emits verbatim
        // under stale-CRDT / supervisor convergence, flooding the queue with
        // near-identical copies. Before the multiline extension `free_text_dedup_key`
        // returned `None` for multiline prompts, so these were never deduped. The
        // operator committed ONE; the phantom copies — including a `:pushpin:` pin
        // variant and a whitespace-only variant — collapse back to the authored
        // multiplicity, just like the single-line free-text case.
        let pin = concat!(
            "---\n",
            ":round_pushpin: switch harness on sampleportal\n",
            "route defer error\n",
            "---\n",
        );
        let snapshot = parse(pin).unwrap();
        let entries = parse(concat!(
            // authored copy
            "---\n:round_pushpin: switch harness on sampleportal\nroute defer error\n---\n",
            // phantom: pin-variant (:pushpin:) — strip_priority_markers collapses it
            "---\n:pushpin: switch harness on sampleportal\nroute defer error\n---\n",
            // phantom: whitespace-only variant — normalize_multiline_dedup_text collapses it
            "---\n:round_pushpin:   switch harness on sampleportal\n\nroute defer error\n---\n",
        ))
        .unwrap();
        let deduped = dedup_free_text_heads(&entries, &snapshot)
            .expect("multiline phantom-pin copies beyond authored count must collapse");
        let multiline_pins = deduped
            .iter()
            .filter(|e| matches!(e, QueueEntry::Prompt(p) if p.multiline))
            .count();
        assert_eq!(
            multiline_pins, 1,
            "3 phantom multiline pins (pin + whitespace variants) collapse to the 1 authored copy: {deduped:?}"
        );
    }

    #[test]
    fn dedup_free_text_heads_preserves_distinct_multiline_pins() {
        // Two genuinely-distinct multiline pins (different bodies) are not a
        // convergence artifact and must both survive — the snapshot-authored
        // multiplicity guard keys them separately.
        let entries = parse(concat!(
            "---\n:round_pushpin: switch harness on sampleportal\nroute defer error\n---\n",
            "---\n:round_pushpin: restart supervisor on sampleorders\ndifferent body\n---\n",
        ))
        .unwrap();
        assert!(
            dedup_free_text_heads(&entries, &entries).is_none(),
            "distinct multiline pins must both be preserved"
        );
    }

    #[test]
    fn operator_authored_identity_set_does_not_pin_new_prompt_text() {
        // #qauthorder/#qauthorderpin: brand-new operator free-text and id-backed
        // lines are NOT auto-pinned; they are position-locked by stable identity
        // in the sort instead.
        let snapshot = parse("- do [#a]\n").unwrap();
        let current = parse("- do [#a]\n- hold this slot, do not bubble\n- do [#b]\n").unwrap();
        let synced: std::collections::HashSet<String> = std::collections::HashSet::new();
        let identities = operator_authored_prompt_identities(&snapshot, &current, &synced);
        let expected: std::collections::HashSet<String> = [
            "hold this slot, do not bubble".to_string(),
            "do [#b]".to_string(),
        ]
        .into_iter()
        .collect();
        assert_eq!(identities, expected);
        assert_eq!(
            render(&current),
            "- do [#a]\n- hold this slot, do not bubble\n- do [#b]\n",
            "operator-authored text stays marker-free"
        );
    }

    #[test]
    fn operator_authored_id_backed_line_is_position_locked_in_priority_sort() {
        // #qauthorderpin: the operator manually inserted an id-backed queue head
        // in the middle. Even if its backlog rank would make it bubble to the
        // front, the identity-aware priority sort holds that authored slot and
        // reorders only the other prompts around it.
        let entries = parse("- do [#a]\n- do [#manual]\n- do [#b]\n").unwrap();
        let mut rank = std::collections::HashMap::new();
        rank.insert("manual".to_string(), 1u8);
        rank.insert("b".to_string(), 2u8);
        rank.insert("a".to_string(), 9u8);
        let backlog: std::collections::HashSet<String> =
            ["manual".to_string(), "a".to_string(), "b".to_string()]
                .into_iter()
                .collect();
        let authored: std::collections::HashSet<String> =
            ["do [#manual]".to_string()].into_iter().collect();
        let sorted =
            sort_prompts_by_priority_with_operator_authored(&entries, &rank, &backlog, &authored)
                .expect("non-authored prompts reorder around the manual slot");
        assert_eq!(
            render(&sorted),
            "- do [#b]\n- do [#manual]\n- do [#a]\n",
            "manual id-backed prompt keeps slot 1 without a visible pin"
        );
    }

    #[test]
    fn in_progress_head_is_position_locked_in_priority_sort() {
        let entries = parse("- 🚧 do [#active]\n- do [#tail]\n- do [#sent]\n").unwrap();
        let mut rank = std::collections::HashMap::new();
        rank.insert("sent".to_string(), 0u8);
        rank.insert("tail".to_string(), 1u8);
        rank.insert("active".to_string(), 9u8);
        let backlog: std::collections::HashSet<String> =
            ["active".to_string(), "sent".to_string(), "tail".to_string()]
                .into_iter()
                .collect();
        let sorted = sort_prompts_by_priority(&entries, &rank, &backlog)
            .expect("future prompts reorder behind the active head");
        assert_eq!(
            render(&sorted),
            "- 🚧 do [#active]\n- do [#sent]\n- do [#tail]\n",
            "maintenance must never promote sent work over the active head"
        );
    }

    #[test]
    fn in_progress_head_outranks_new_dependency_order() {
        let entries = parse("- 🚧 do [#active]\n- do [#tail]\n- do [#blocker]\n").unwrap();
        let mut rank = std::collections::HashMap::new();
        rank.insert("blocker".to_string(), 0u8);
        rank.insert("active".to_string(), 9u8);
        rank.insert("tail".to_string(), 5u8);
        let mut deps: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        deps.insert("active".to_string(), vec!["blocker".to_string()]);
        let backlog: std::collections::HashSet<String> = [
            "active".to_string(),
            "blocker".to_string(),
            "tail".to_string(),
        ]
        .into_iter()
        .collect();
        let sorted = sort_prompts_by_dag_with_operator_authored(
            &entries,
            &rank,
            &deps,
            &backlog,
            &std::collections::HashSet::new(),
        )
        .expect("future prompts reorder behind the active head");
        assert_eq!(
            render(&sorted),
            "- 🚧 do [#active]\n- do [#blocker]\n- do [#tail]\n",
            "a dependency learned after dispatch cannot preempt active work"
        );
    }

    #[test]
    fn operator_authored_id_backed_line_is_position_locked_in_dag_path() {
        // Same anchoring on the auto-DAG path: dependency edges can reorder the
        // movable prompts around the operator-authored id line without injecting
        // `:pushpin:`.
        let entries = parse("- do [#a]\n- do [#manual]\n- do [#b]\n").unwrap();
        let mut rank = std::collections::HashMap::new();
        rank.insert("a".to_string(), 1u8);
        rank.insert("manual".to_string(), 2u8);
        rank.insert("b".to_string(), 3u8);
        let mut deps: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        deps.insert("a".to_string(), vec!["b".to_string()]); // #a after #b
        let backlog: std::collections::HashSet<String> =
            ["manual".to_string(), "a".to_string(), "b".to_string()]
                .into_iter()
                .collect();
        let authored: std::collections::HashSet<String> =
            ["do [#manual]".to_string()].into_iter().collect();
        let sorted =
            sort_prompts_by_dag_with_operator_authored(&entries, &rank, &deps, &backlog, &authored)
                .expect("dependency edge reorders movable prompts around the manual slot");
        assert_eq!(
            render(&sorted),
            "- do [#b]\n- do [#manual]\n- do [#a]\n",
            "manual id-backed prompt keeps slot 1 in DAG ordering"
        );
    }

    #[test]
    fn free_text_operator_line_is_position_locked_in_priority_sort() {
        // #qauthorder: a free-text line authored between two do-prompts stays at
        // its slot while the do-prompts reorder around it by rank — it neither
        // bubbles to the top nor sinks.
        let entries = parse("- do [#a]\n- operator note in the middle\n- do [#b]\n").unwrap();
        let mut rank = std::collections::HashMap::new();
        rank.insert("a".to_string(), 5u8);
        rank.insert("b".to_string(), 1u8); // better rank → wants to be first
        let sorted = sort_prompts_by_priority(&entries, &rank, &std::collections::HashSet::new())
            .expect("do-prompts reorder around the anchored free-text line");
        assert_eq!(
            render(&sorted),
            "- do [#b]\n- operator note in the middle\n- do [#a]\n",
            "free-text anchored at slot 1; do-prompts fill the rest by rank"
        );
    }

    #[test]
    fn free_text_operator_line_position_locked_in_dag_path() {
        // The same anchoring holds on the auto-dag path: a free-text line stays
        // put while `after=` edges reorder the do-prompts around it.
        let entries = parse("- do [#a]\n- operator note\n- do [#b]\n").unwrap();
        let mut rank = std::collections::HashMap::new();
        rank.insert("a".to_string(), 1u8);
        rank.insert("b".to_string(), 5u8);
        let mut deps: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        deps.insert("a".to_string(), vec!["b".to_string()]); // #a after #b
        let sorted = sort_prompts_by_dag(&entries, &rank, &deps, &std::collections::HashSet::new())
            .expect("dep edge reorders the do-prompts around the anchor");
        assert_eq!(
            render(&sorted),
            "- do [#b]\n- operator note\n- do [#a]\n",
            "free-text anchored at slot 1; #b precedes #a by edge"
        );
    }

    #[test]
    fn dedup_bare_id_reference_heads_noop_without_bare_duplicates() {
        let entries = parse("- do [#a]\n- do [#a]\n- [#b]\n- #c continue\n").unwrap();
        assert!(
            dedup_bare_id_reference_heads(&entries).is_none(),
            "no bare-ref duplicates (do-dups are intentional) → no mutation"
        );
    }

    #[test]
    fn sync_does_not_readd_id_already_present_as_pinned_head() {
        // The operator's requirement (`agent:backlog` with a `queue` attribute must
        // not re-add an item already present in the queue) holds even when the
        // existing head carries a leading pin marker: `entry_do_id` reads the id
        // from anywhere in the text, so Append/Prepend skip it.
        let entries = parse("- :pushpin: do [#foo]\n").unwrap();
        assert!(
            sync_backlog_into_queue(&entries, &ids(&["foo"]), BacklogQueueSyncMode::Append)
                .is_none(),
            "id already present as a pinned head must not be re-appended"
        );
        assert!(
            sync_backlog_into_queue(&entries, &ids(&["foo"]), BacklogQueueSyncMode::Prepend)
                .is_none(),
            "id already present as a pinned head must not be re-prepended"
        );
    }

    #[test]
    fn dedup_pin_variant_do_heads_collapses_pin_plus_bare_twin() {
        // #qdedupsync live repro: the queue held `:pushpin: do [#6b5hwire]` AND a
        // bare `do [#6b5hwire]` — same id, differing only by the pin marker (a
        // pin-accumulation artifact). They collapse to a single instance kept at
        // the earliest position, carrying the strongest (operator) pin.
        let entries = parse(concat!(
            "- do [#6b5h]\n",
            "- do [#6b5hwire]\n",           // bare twin, earliest for this id
            "- :pushpin: do [#6b5hwire]\n", // pinned twin → collapse, strongest pin wins
            "- do [#tb4q]\n",
        ))
        .unwrap();
        let deduped = dedup_pin_variant_do_heads(&entries)
            .expect("pin-variant `do [#id]` duplicates should collapse");
        assert_eq!(
            render(&deduped),
            concat!(
                "- do [#6b5h]\n",
                "- :pushpin: do [#6b5hwire]\n", // kept at earliest position, strongest pin
                "- do [#tb4q]\n",
            ),
            "pin+bare twin collapses to one strongest-pin head at the earliest slot: {deduped:?}"
        );
    }

    #[test]
    fn dedup_pin_variant_survivor_keeps_its_nested_ordered_slot() {
        let entries = parse(concat!(
            "- release train\n",
            "  2. do [#ship]\n",
            "- :pushpin: do [#ship]\n",
        ))
        .unwrap();
        let deduped = dedup_pin_variant_do_heads(&entries).unwrap();

        assert_eq!(
            render(&deduped),
            "- release train\n  2. :pushpin: do [#ship]\n"
        );
        let survivor = prompts(&deduped)[0];
        assert_eq!(survivor.indent, 2);
        assert_eq!(survivor.ordered_marker.as_deref(), Some("2."));
    }

    #[test]
    fn dedup_pin_variant_do_heads_preserves_identical_run_twice() {
        // Two textually IDENTICAL `do [#id]` heads are intentional "run it twice"
        // intent (#queue-dedup-destroys-intentional-duplicates) — they must survive.
        let entries = parse("- do [#a]\n- do [#a]\n- :pushpin: do [#b]\n").unwrap();
        assert!(
            dedup_pin_variant_do_heads(&entries).is_none(),
            "identical do-dups (no pin disagreement) must be preserved as run-twice intent"
        );
    }

    #[test]
    fn dedup_pin_variant_do_heads_prefers_operator_over_agent_pin() {
        // When the same id appears with an agent pin AND an operator pin, the
        // operator pin (`:pushpin:`) is the strongest and survives.
        let entries = parse(concat!(
            "- :round_pushpin: do [#x]\n", // agent pin, earliest
            "- :pushpin: do [#x]\n",       // operator pin → strongest
        ))
        .unwrap();
        let deduped = dedup_pin_variant_do_heads(&entries)
            .expect("agent+operator pin variants of one id should collapse");
        assert_eq!(
            render(&deduped),
            "- :pushpin: do [#x]\n",
            "operator pin is strongest and is kept at the earliest slot: {deduped:?}"
        );
    }

    #[test]
    fn dedup_pin_variant_do_heads_ignores_free_text_and_distinct_ids() {
        // Free-text heads and distinct id heads are never grouped/collapsed.
        let entries =
            parse("- do [#a]\n- do [#b]\n- a free text question?\n- #c continue the drain\n")
                .unwrap();
        assert!(
            dedup_pin_variant_do_heads(&entries).is_none(),
            "distinct ids + free-text must not collapse"
        );
    }

    #[test]
    fn parse_single_line_items() {
        let body = "- do #fix1\n- do #fix2\n- run tests\n";
        let entries = parse(body).unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(
            entries[0],
            QueueEntry::Prompt(QueuePrompt {
                note: None,
                text: "do #fix1".to_string(),
                multiline: false,
                indent: 0,
                ordered_marker: None,
            })
        );
        assert_eq!(
            entries[1],
            QueueEntry::Prompt(QueuePrompt {
                note: None,
                text: "do #fix2".to_string(),
                multiline: false,
                indent: 0,
                ordered_marker: None,
            })
        );
        assert_eq!(
            entries[2],
            QueueEntry::Prompt(QueuePrompt {
                note: None,
                text: "run tests".to_string(),
                multiline: false,
                indent: 0,
                ordered_marker: None,
            })
        );
    }

    #[test]
    fn parse_multiline_tilde_prompt() {
        let body = "~~~prompt\nReview the changes in src/.\nCheck for edge cases.\n~~~\n";
        let entries = parse(body).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0],
            QueueEntry::Prompt(QueuePrompt {
                note: None,
                text: "Review the changes in src/.\nCheck for edge cases.".to_string(),
                multiline: true,
                indent: 0,
                ordered_marker: None,
            })
        );
    }

    #[test]
    fn parse_multiline_dash_prompt() {
        let body = "---\nReview the changes.\nThen run cargo test.\n---\n";
        let entries = parse(body).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0],
            QueueEntry::Prompt(QueuePrompt {
                note: None,
                text: "Review the changes.\nThen run cargo test.".to_string(),
                multiline: true,
                indent: 0,
                ordered_marker: None,
            })
        );
    }

    /// `#queue-unwrapped-fenced-task`: the document UI may contain a complete
    /// task pasted directly into `agent:queue`, with evidence in a Markdown
    /// fence and the request after it. It must become one actionable head.
    #[test]
    fn parse_recovers_unwrapped_prose_fence_and_trailing_request() {
        let body = concat!(
            "This message is from Dillon about our backend release gate:\n",
            "```\n",
            "Release Please must still create its PR.\n",
            "Gate the merge instead of the generator action.\n",
            "```\n\n",
            "Please describe what we should do here.\n",
        );
        let entries = parse(body).unwrap();
        let prompts = prompts(&entries);

        assert_eq!(prompts.len(), 1);
        assert_eq!(prompts[0].text, body.trim_end());
        assert!(prompts[0].multiline);
        assert_eq!(
            parse_spans(body).unwrap()[0].1,
            0..body.trim_end_matches('\n').len() + 1,
            "the recovered prompt owns the exact visible source span"
        );
    }

    /// Regression for the live `backend.md` closeout report: completed rows may
    /// precede a request whose evidence contains list-looking console text, and
    /// an editor may leave a trailing empty list placeholder. The report is one
    /// head; neither the evidence bullets nor the placeholder are runnable, and
    /// the placeholder is not retained as an inert queue node.
    #[test]
    fn parse_recovers_prefixed_request_after_completed_rows_without_dispatching_fenced_bullets() {
        let task = concat!(
            "Please fix agent-doc causes of turn closeout not completing in backend.md.\n",
            "```\n",
            "Verified the prior work.\n",
            "- / 0 FAIL, the pinned-publication test\n",
            "2. #stalewtclean remains deferred\n",
            "```"
        );
        let body = format!("- ~~do [#fixed]~~\n{task}\n- \n");
        let entries = parse(&body).unwrap();
        let parsed_prompts = prompts(&entries);

        assert_eq!(parsed_prompts.len(), 1);
        assert_eq!(parsed_prompts[0].text, task);
        assert!(parsed_prompts[0].multiline);
        assert!(matches!(entries.first(), Some(QueueEntry::Completed(_))));
        assert_eq!(entries.len(), 2);
    }

    #[test]
    fn balanced_markdown_evidence_fence_keeps_list_looking_lines_inert() {
        let body = concat!(
            "route diagnostics\n",
            "```\n",
            "- / 0 FAIL, not a queue prompt\n",
            "2. still diagnostic output\n",
            "```\n",
        );
        let entries = parse(body).unwrap();

        assert!(prompts(&entries).is_empty());
        assert_eq!(render(&entries), body);
    }

    #[test]
    fn unwrapped_fenced_console_dump_without_trailing_request_stays_inert() {
        let body = concat!(
            "route diagnostics\n",
            "```\n",
            "[route] target tmux session: 0\n",
            "```\n",
        );
        let entries = parse(body).unwrap();

        assert!(prompts(&entries).is_empty());
        assert!(
            entries
                .iter()
                .all(|entry| matches!(entry, QueueEntry::Freeform(_)))
        );
    }

    #[test]
    fn unwrapped_fenced_recovery_does_not_swallow_real_queue_items() {
        let body = concat!(
            "Context:\n",
            "```\n",
            "diagnostic output\n",
            "```\n",
            "Please review this.\n",
            "- do [#real]\n",
        );
        let entries = parse(body).unwrap();
        let prompts = prompts(&entries);

        assert_eq!(prompts.len(), 1);
        assert_eq!(prompts[0].text, "do [#real]");
    }

    #[test]
    fn parse_mixed_syntax() {
        let body = "- do #fix1\n---\nReview changes.\n---\n- run tests\n";
        let entries = parse(body).unwrap();
        assert_eq!(entries.len(), 3);
        assert!(matches!(&entries[0], QueueEntry::Prompt(p) if !p.multiline));
        assert!(matches!(&entries[1], QueueEntry::Prompt(p) if p.multiline));
        assert!(matches!(&entries[2], QueueEntry::Prompt(p) if !p.multiline));
    }

    #[test]
    fn parse_normalizes_stray_leading_backtick_on_item() {
        // #queue-line-leading-backtick-drop: a queue item mistyped with a stray
        // leading backtick (`` `- text ``, the operator's code-span tick landing
        // before the bullet) must parse as a real prompt — not be silently kept
        // as inert Freeform and skipped — and re-render canonically as `- text`.
        let body = "`- There is significant blocking with the sync pipeline.\n- run tests\n";
        let entries = parse(body).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(
            entries[0],
            QueueEntry::Prompt(QueuePrompt {
                note: None,
                text: "There is significant blocking with the sync pipeline.".to_string(),
                multiline: false,
                indent: 0,
                ordered_marker: None,
            })
        );
        assert!(matches!(&entries[1], QueueEntry::Prompt(p) if p.text == "run tests"));
        // Re-render strips the stray backtick (self-heal to canonical `- `).
        let rendered = render(&entries);
        assert!(
            rendered.contains("- There is significant blocking"),
            "{rendered}"
        );
        assert!(!rendered.contains("`-"), "{rendered}");
    }

    #[test]
    fn parse_does_not_promote_balanced_inline_code_string_to_queue_item() {
        let quoted = "- ### /agent-doc did not start a session cycle. Connected admission failed three times, so no document was   5:01 PM [#subagent-operator-request-connected-admission-persist]";
        let body = format!("`{quoted}`\n- run tests\n");
        let entries = parse(&body).unwrap();

        assert_eq!(entries.len(), 2, "{entries:?}");
        assert_eq!(entries[0], QueueEntry::Freeform(format!("`{quoted}`")));
        assert!(matches!(&entries[1], QueueEntry::Prompt(prompt) if prompt.text == "run tests"));
        assert_eq!(prompts(&entries).len(), 1, "{entries:?}");

        // The AST range, rather than a same-line closing-tick heuristic, also
        // protects a list-shaped string on a later line of one code span.
        let multiline = format!("`quoted status\n{quoted}\nstill quoted`\n- run tests\n");
        let entries = parse(&multiline).unwrap();
        assert_eq!(prompts(&entries).len(), 1, "{entries:?}");
        assert!(matches!(prompts(&entries).as_slice(), [prompt] if prompt.text == "run tests"));
    }

    #[test]
    fn parse_completed_single_line_item() {
        // Legacy single-tilde input parses as Completed; render canonicalizes to
        // double-tilde markdown strikethrough (#queue-strike-on-complete).
        let body = "- ~do #fix1~\n- do #fix2\n";
        let entries = parse(body).unwrap();
        assert_eq!(entries.len(), 2);
        assert!(matches!(&entries[0], QueueEntry::Completed(p) if p.text == "do #fix1"));
        assert!(matches!(&entries[1], QueueEntry::Prompt(p) if p.text == "do #fix2"));
        assert_eq!(prompts(&entries).len(), 1);
        assert_eq!(render(&entries), "- ~~do #fix1~~\n- do #fix2\n");
    }

    #[test]
    fn parse_completed_annotated_free_text_item() {
        // `#qstrikenote`: the visible auto-struck explanation lives outside the
        // `~~...~~` wrapper, but the queue runtime must still treat the row as
        // completed. Otherwise maintenance/journal replay sees it as a live
        // prompt and can re-strike it into `~~~~text~~ note~~`.
        let body = "- ~~JB `File Cache Conflict` occurrences~~ — auto-struck: answered this cycle (#ftstrike)\n";
        let entries = parse(body).unwrap();

        assert_eq!(entries.len(), 1);
        assert!(
            matches!(&entries[0], QueueEntry::Completed(p) if p.text == "JB `File Cache Conflict` occurrences"),
            "{entries:?}"
        );
        assert_eq!(prompts(&entries).len(), 0);
    }

    /// `#strucknotekeep`: the auto-struck note outside the strike wrapper is
    /// part of the struck row's document text. A full parse -> render of the
    /// queue body (preflight `queue=sync` rebuild, free-text admission) must
    /// write it back byte for byte, while the work text stays note-free.
    #[test]
    fn struck_row_note_survives_a_full_queue_body_rerender() {
        let body = concat!(
            "- ### ~~do [#a]~~ — auto-struck: acknowledged; backlog #a stays open: PR 421 is unmerged\n",
            "- ### ~~JB `File Cache Conflict` occurrences~~ — auto-struck: answered this cycle (#ftstrike); response: [#r-0648593c3bc4]\n",
            "  1. ~~nested child~~ — auto-struck: response: [#r-0123456789ab]\n",
            "- ### ~~plain struck~~\n",
            "- ### live work\n",
        );
        let entries = parse(body).unwrap();
        let QueueEntry::Completed(first) = &entries[0] else {
            panic!("{entries:?}");
        };
        assert_eq!(first.text, "do [#a]");
        assert_eq!(
            first.note.as_deref(),
            Some("acknowledged; backlog #a stays open: PR 421 is unmerged")
        );
        assert!(
            matches!(&entries[3], QueueEntry::Completed(p) if p.note.is_none()),
            "{entries:?}"
        );
        assert!(
            matches!(&entries[4], QueueEntry::Prompt(p) if p.note.is_none()),
            "{entries:?}"
        );
        assert_eq!(super::render(&entries), body);
    }

    /// `#strucknotekeep`: the `~~~~text~~ — auto-struck: note~~` restrike
    /// artifact heals to the canonical outside-the-wrapper shape and keeps
    /// its note instead of losing it.
    #[test]
    fn restrike_artifact_heals_and_keeps_its_note() {
        let body = "- ~~~~do [#a]~~ — auto-struck: answered this cycle (#ftstrike)~~\n";
        let entries = parse(body).unwrap();
        assert_eq!(
            super::render(&entries),
            "- ### ~~do [#a]~~ — auto-struck: answered this cycle (#ftstrike)\n"
        );
    }

    #[test]
    fn parse_completed_nested_annotated_restrike_artifact() {
        let body = "- ~~~~JB `File Cache Conflict` occurrences~~ — auto-struck: answered this cycle (#ftstrike)~~\n";
        let entries = parse(body).unwrap();

        assert!(
            matches!(&entries[0], QueueEntry::Completed(p) if p.text == "JB `File Cache Conflict` occurrences"),
            "{entries:?}"
        );
    }

    #[test]
    fn stop_fence_after_completed_residue_is_live_head() {
        let body = "- ~do #fix1~\n--- stop\n- do #fix2\n";
        let entries = parse(body).unwrap();

        assert!(has_stop_fence_at_head(&entries));
    }

    #[test]
    fn time_gate_after_completed_residue_is_live_head() {
        let body = "- ~do #fix1~\n--- start at 17:00 ET\n- do #fix2\n";
        let entries = parse(body).unwrap();

        assert_eq!(time_gate_at_head(&entries), Some("17:00 ET"));
    }

    #[test]
    fn parse_preset_directive() {
        let body = "preset spec-test-build-install-commit-push\n- do #fix1\n";
        let entries = parse(body).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(
            entries[0],
            QueueEntry::Preset("spec-test-build-install-commit-push".to_string())
        );
        assert_eq!(prompts(&entries).len(), 1);
        assert_eq!(render(&entries), body);
    }

    #[test]
    fn parse_dispatch_directive() {
        let body = "dispatch #spec-test-build-install-commit-push\n- do #fix1\n";
        let entries = parse(body).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(
            entries[0],
            QueueEntry::Dispatch("#spec-test-build-install-commit-push".to_string())
        );
        assert_eq!(prompts(&entries).len(), 1);
        assert_eq!(render(&entries), body);
    }

    #[test]
    fn parse_bare_slash_command_as_prompt() {
        let body = "\n  /clear  \n";
        let entries = parse(body).unwrap();
        assert_eq!(entries.len(), 1);
        assert!(matches!(&entries[0], QueueEntry::Prompt(p) if p.text == "/clear"));
        assert_eq!(first_prompt(&entries).unwrap().text, "/clear");
        // `#qbulletlesshead`: the legacy BARE form still parses, but renders back
        // as a real list item so the bullet-only `item_nodes` enumerator can see
        // (and therefore strike) it. Reading the old shape and writing the sound
        // one is what lets existing documents self-heal.
        assert_eq!(render(&entries), "- /clear\n");
    }

    /// `#qbulletlesshead`: every renderable queue head must be a list item, so
    /// `parse_spans` and the bullet-only `markdown_ast` `item_nodes` enumerator
    /// agree on segmentation. When they disagreed, the residue guard INTERRUPTed
    /// closeout on a head `queue consume` could not address — and consume struck
    /// the NEXT list item instead, marking unrun work complete.
    #[test]
    fn every_rendered_queue_head_is_a_list_item() {
        let body = "/goal fix the thing\n- do [#alpha]\n";
        let rendered = render(&parse(body).unwrap());
        for line in rendered.lines().filter(|line| !line.trim().is_empty()) {
            assert!(
                line.trim_start().starts_with("- "),
                "queue head must render as a list item: {line:?}"
            );
        }
        assert_eq!(rendered, "- /goal fix the thing\n- do [#alpha]\n");

        // Idempotent: re-parsing the healed shape does not double-bullet it.
        assert_eq!(render(&parse(&rendered).unwrap()), rendered);
    }

    /// A consumed slash-command head must strike in the normal list shape, which
    /// is what lets the strike be recognized as bookkeeping instead of churning
    /// back as a fresh prompt (`#qstrikechurn`).
    #[test]
    fn a_consumed_slash_command_head_strikes_as_a_list_item() {
        let entries = parse("- ~~/goal fix the thing~~\n").unwrap();
        assert!(matches!(&entries[0], QueueEntry::Completed(p) if p.text == "/goal fix the thing"));
        assert_eq!(render(&entries), "- ~~/goal fix the thing~~\n");
    }

    #[test]
    fn parse_bare_non_slash_line_remains_freeform() {
        let body = "clear the context\n";
        let entries = parse(body).unwrap();
        assert_eq!(
            entries,
            vec![QueueEntry::Freeform("clear the context".to_string())]
        );
        assert!(first_prompt(&entries).is_none());
        assert_eq!(render(&entries), body);
    }

    #[test]
    fn parse_separator_terminated_freetext_as_multiline_prompt() {
        let body = concat!(
            "JB `Run Agent Doc` on agent-loop.md after switching from claude to codex.\n",
            "The actor record did not switch.\n",
            "```\n",
            "Error: authoritative actor record is bound to harness claude-code, not codex\n",
            "```\n",
            "---\n",
            "- do [#next]\n",
        );
        let entries = parse(body).unwrap();
        let prompts = prompts(&entries);
        assert_eq!(prompts.len(), 2);
        assert!(prompts[0].multiline);
        assert!(prompts[0].text.contains("actor record did not switch"));
        assert_eq!(prompts[1].text, "do [#next]");
    }

    #[test]
    fn parse_empty_queue() {
        let body = "";
        let entries = parse(body).unwrap();
        assert!(entries.is_empty());
    }

    #[test]
    fn parse_blank_lines_only() {
        let body = "\n\n\n";
        let entries = parse(body).unwrap();
        assert!(entries.is_empty());
    }

    #[test]
    fn parse_start_fence_bare() {
        let body = "--- start\n- do #fix1\n";
        let entries = parse(body).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0], QueueEntry::StartFence(None));
    }

    #[test]
    fn parse_start_fence_with_time() {
        let body = "--- start at 17:00 ET\n- run nightly tests\n";
        let entries = parse(body).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(
            entries[0],
            QueueEntry::StartFence(Some("17:00 ET".to_string()))
        );
    }

    #[test]
    fn parse_start_fence_without_at() {
        let body = "--- start 17:00 ET\n- run tests\n";
        let entries = parse(body).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(
            entries[0],
            QueueEntry::StartFence(Some("17:00 ET".to_string()))
        );
    }

    #[test]
    fn parse_tilde_start_fence() {
        let body = "~~~start\n- do #fix1\n";
        let entries = parse(body).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0], QueueEntry::StartFence(None));
    }

    #[test]
    fn parse_stop_fence() {
        let body = "- do #fix1\n--- stop\n- do #fix2\n";
        let entries = parse(body).unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[1], QueueEntry::StopFence);
    }

    #[test]
    fn parse_tilde_stop_fence() {
        let body = "- do #fix1\n~~~stop\n- do #fix2\n";
        let entries = parse(body).unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[1], QueueEntry::StopFence);
    }

    #[test]
    fn parse_multiple_time_gates() {
        let body =
            "- do #fix1\n--- start 17:00 ET\n- run nightly\n--- start 18:00 ET\n- coverage\n";
        let entries = parse(body).unwrap();
        assert_eq!(entries.len(), 5);
        assert_eq!(
            entries[1],
            QueueEntry::StartFence(Some("17:00 ET".to_string()))
        );
        assert_eq!(
            entries[3],
            QueueEntry::StartFence(Some("18:00 ET".to_string()))
        );
    }

    #[test]
    fn parse_auto_attribute() {
        let mut attrs = std::collections::HashMap::new();
        attrs.insert("auto".to_string(), String::new());
        assert!(has_auto_attr(&attrs));

        let empty = std::collections::HashMap::new();
        assert!(!has_auto_attr(&empty));
    }

    #[test]
    fn parse_preserves_unexpected_content_as_freeform() {
        // Previously this bailed; now unrecognized lines are preserved as
        // non-actionable Freeform so a polluted queue cannot brick the
        // consume/resume/dispatch guards that parse it.
        let body = "random text that is not a list item or fence\n";
        let entries = parse(body).expect("unexpected content is tolerated as Freeform");
        assert_eq!(entries.len(), 1);
        assert!(matches!(entries[0], QueueEntry::Freeform(_)));
        assert!(prompts(&entries).is_empty());
    }

    #[test]
    fn empty_list_placeholders_never_become_queue_nodes_or_rendered_rows() {
        let body = concat!(
            "- first real item\n",
            "- \n",
            "- second real item\n",
            "  -\n",
            "1.\n",
        );

        let entries = parse(body).unwrap();

        // Top-level `- ` and `1.` are editor placeholders. The nested `  -` is a
        // blank subitem the operator keeps (`#blanksubitem`); like `%% %%`, it
        // holds a parent that has no other child.
        assert_eq!(
            prompts(&entries)
                .iter()
                .map(|prompt| prompt.text.as_str())
                .collect::<Vec<_>>(),
            vec!["first real item"]
        );
        assert_eq!(
            render(&entries),
            "- first real item\n- second real item\n  -\n"
        );
        assert_eq!(parse_spans(body).unwrap().len(), 3);
        assert_eq!(
            render(&[
                QueueEntry::Freeform("-".to_string()),
                QueueEntry::Freeform("1.".to_string()),
                QueueEntry::Freeform("neighboring note".to_string()),
            ]),
            "neighboring note\n",
            "directly constructed placeholders must not bypass the parser guard"
        );
    }

    /// An empty Obsidian comment (`%% %%`, `%%%%`) is a comment leaf, not a
    /// placeholder (`#commentleaf`). A titled note and a bare `%%` multiline
    /// comment stay too, and so does a nested blank subitem (`#blanksubitem`).
    /// A top-level blank bullet is still dropped.
    #[test]
    fn empty_obsidian_comment_leaves_and_blank_subitems_stay() {
        let body = concat!(
            "- ### https://github.com/haiven-dev/haiven-api/pull/942\n",
            "  - %% feat(auth): keep this title %%\n",
            "  - %% author: tmstorm %%\n",
            "  - #review\n",
            "  - %% %%\n",
            "  - %%%%\n",
            "  - %%   %%\n",
            "  - %%\n",
            "    still a multiline comment\n",
            "    %%\n",
            "  - #addres\n",
            "  - \n",
            "- \n",
        );
        let rendered = render(&parse(body).unwrap());
        assert!(
            rendered.contains("%% feat(auth): keep this title %%"),
            "{rendered}"
        );
        assert!(rendered.contains("%% author: tmstorm %%"), "{rendered}");
        assert!(rendered.contains("#review"), "{rendered}");
        assert!(rendered.contains("#addres"), "{rendered}");
        assert!(rendered.contains("still a multiline comment"), "{rendered}");
        assert!(rendered.contains("%% %%"), "{rendered}");
        assert!(rendered.contains("%%%%"), "{rendered}");
        assert!(rendered.contains("%%   %%"), "{rendered}");
        assert!(
            rendered.ends_with("  - #addres\n  - \n"),
            "the nested blank subitem must stay in place:\n{rendered}"
        );
        assert!(
            !rendered.lines().any(|line| line == "- " || line == "-"),
            "a top-level blank bullet was written back:\n{rendered}"
        );
        let stripped = strip_unspanned_empty_list_placeholders(body).unwrap();
        assert!(
            stripped.contains("%% feat(auth): keep this title %%"),
            "{stripped}"
        );
        assert!(stripped.contains("still a multiline comment"), "{stripped}");
        assert!(stripped.contains("#addres"), "{stripped}");
        assert!(stripped.contains("%% %%"), "{stripped}");
        assert!(stripped.contains("%%%%"), "{stripped}");
        assert!(stripped.contains("%%   %%"), "{stripped}");
        assert!(
            stripped.ends_with("  - #addres\n  - \n"),
            "the nested blank subitem must survive placeholder stripping:\n{stripped}"
        );
        assert!(
            !stripped.lines().any(|line| line == "- " || line == "-"),
            "a top-level blank bullet survived placeholder stripping:\n{stripped}"
        );
    }

    #[test]
    fn unclosed_prompt_fence_opener_preserved_as_freeform() {
        // Previously bailed; now an unclosed fence opener is preserved as a
        // Freeform separator so a polluted queue cannot brick the parse.
        let body = "~~~prompt\nSome content without closing fence\n";
        let entries = parse(body).expect("unclosed fence is tolerated");
        assert!(prompts(&entries).is_empty());
        assert!(entries.iter().any(|e| matches!(e, QueueEntry::Freeform(_))));
    }

    #[test]
    fn unclosed_dash_fence_opener_preserved_as_freeform() {
        let body = "---\nContent without closing dashes\n";
        let entries = parse(body).expect("unclosed --- fence is tolerated");
        assert!(prompts(&entries).is_empty());
        assert!(
            entries
                .iter()
                .any(|e| matches!(e, QueueEntry::Freeform(s) if s.trim() == "---"))
        );
    }

    #[test]
    fn render_single_line() {
        let entries = vec![QueueEntry::Prompt(QueuePrompt {
            note: None,
            text: "do #fix1".to_string(),
            multiline: false,
            indent: 0,
            ordered_marker: None,
        })];
        assert_eq!(render(&entries), "- do #fix1\n");
    }

    #[test]
    fn render_multiline() {
        let entries = vec![QueueEntry::Prompt(QueuePrompt {
            note: None,
            text: "Review changes.\nRun tests.".to_string(),
            multiline: true,
            indent: 0,
            ordered_marker: None,
        })];
        assert_eq!(render(&entries), "---\nReview changes.\nRun tests.\n---\n");
    }

    #[test]
    fn render_start_fence() {
        let entries = vec![QueueEntry::StartFence(None)];
        assert_eq!(render(&entries), "--- start\n");
    }

    #[test]
    fn render_start_fence_with_time() {
        let entries = vec![QueueEntry::StartFence(Some("17:00 ET".to_string()))];
        assert_eq!(render(&entries), "--- start at 17:00 ET\n");
    }

    #[test]
    fn render_stop_fence() {
        let entries = vec![QueueEntry::StopFence];
        assert_eq!(render(&entries), "--- stop\n");
    }

    #[test]
    fn render_mixed() {
        let entries = vec![
            QueueEntry::Prompt(QueuePrompt {
                note: None,
                text: "do #fix1".to_string(),
                multiline: false,
                indent: 0,
                ordered_marker: None,
            }),
            QueueEntry::StopFence,
            QueueEntry::Prompt(QueuePrompt {
                note: None,
                text: "do #fix2".to_string(),
                multiline: false,
                indent: 0,
                ordered_marker: None,
            }),
        ];
        assert_eq!(render(&entries), "- do #fix1\n--- stop\n- do #fix2\n");
    }

    #[test]
    fn mark_first_prompt_completed_preserves_later_prompts() {
        let entries = vec![
            QueueEntry::Preset("spec".to_string()),
            QueueEntry::Prompt(QueuePrompt {
                note: None,
                text: "do #fix1".to_string(),
                multiline: false,
                indent: 0,
                ordered_marker: None,
            }),
            QueueEntry::Prompt(QueuePrompt {
                note: None,
                text: "do #fix2".to_string(),
                multiline: false,
                indent: 0,
                ordered_marker: None,
            }),
        ];
        let result = mark_first_prompt_completed(&entries);
        assert_eq!(render(&result), "preset spec\n- ~~do #fix1~~\n- do #fix2\n");
        assert_eq!(prompts(&result).len(), 1);
    }

    #[test]
    fn mark_first_prompt_completed_preserves_dispatch_directive() {
        let entries = vec![
            QueueEntry::Dispatch("#spec".to_string()),
            QueueEntry::Prompt(QueuePrompt {
                note: None,
                text: "do #fix1".to_string(),
                multiline: false,
                indent: 0,
                ordered_marker: None,
            }),
            QueueEntry::Prompt(QueuePrompt {
                note: None,
                text: "do #fix2".to_string(),
                multiline: false,
                indent: 0,
                ordered_marker: None,
            }),
        ];
        let result = mark_first_prompt_completed(&entries);
        assert_eq!(
            render(&result),
            "dispatch #spec\n- ~~do #fix1~~\n- do #fix2\n"
        );
        assert_eq!(prompts(&result).len(), 1);
    }

    #[test]
    fn roundtrip_preserves_structure() {
        let body = "- do #fix1\n--- start at 17:00 ET\n- run nightly\n--- stop\n- do #fix2\n";
        let entries = parse(body).unwrap();
        let rendered = render(&entries);
        let reparsed = parse(&rendered).unwrap();
        assert_eq!(entries, reparsed);
    }

    #[test]
    fn prompts_filters_to_prompt_entries() {
        let entries = vec![
            QueueEntry::StartFence(None),
            QueueEntry::Prompt(QueuePrompt {
                note: None,
                text: "task1".to_string(),
                multiline: false,
                indent: 0,
                ordered_marker: None,
            }),
            QueueEntry::StopFence,
            QueueEntry::Prompt(QueuePrompt {
                note: None,
                text: "task2".to_string(),
                multiline: false,
                indent: 0,
                ordered_marker: None,
            }),
        ];
        let p = prompts(&entries);
        assert_eq!(p.len(), 2);
        assert_eq!(p[0].text, "task1");
        assert_eq!(p[1].text, "task2");
    }

    #[test]
    fn first_prompt_skips_control_fences() {
        let entries = vec![
            QueueEntry::StartFence(None),
            QueueEntry::Prompt(QueuePrompt {
                note: None,
                text: "task1".to_string(),
                multiline: false,
                indent: 0,
                ordered_marker: None,
            }),
        ];
        assert_eq!(first_prompt(&entries).unwrap().text, "task1");
    }

    #[test]
    fn first_prompt_none_when_empty() {
        let entries: Vec<QueueEntry> = vec![];
        assert!(first_prompt(&entries).is_none());
    }

    #[test]
    fn remove_first_prompt_preserves_control_fences() {
        let entries = vec![
            QueueEntry::StartFence(None),
            QueueEntry::Prompt(QueuePrompt {
                note: None,
                text: "task1".to_string(),
                multiline: false,
                indent: 0,
                ordered_marker: None,
            }),
            QueueEntry::Prompt(QueuePrompt {
                note: None,
                text: "task2".to_string(),
                multiline: false,
                indent: 0,
                ordered_marker: None,
            }),
        ];
        let result = remove_first_prompt(&entries);
        assert_eq!(result.len(), 2);
        assert_eq!(result[0], QueueEntry::StartFence(None));
        assert!(matches!(&result[1], QueueEntry::Prompt(p) if p.text == "task2"));
    }

    #[test]
    fn empty_multiline_fence_is_skipped() {
        let body = "---\n\n---\n- do #fix1\n";
        let entries = parse(body).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0],
            QueueEntry::Prompt(QueuePrompt {
                note: None,
                text: "do #fix1".to_string(),
                multiline: false,
                indent: 0,
                ordered_marker: None,
            })
        );
    }

    #[test]
    fn blank_lines_between_items_ignored() {
        let body = "- do #fix1\n\n\n- do #fix2\n";
        let entries = parse(body).unwrap();
        assert_eq!(entries.len(), 2);
    }

    // --- Activation resolution tests ---

    fn make_prompt(text: &str) -> QueueEntry {
        QueueEntry::Prompt(QueuePrompt {
            note: None,
            text: text.to_string(),
            multiline: false,
            indent: 0,
            ordered_marker: None,
        })
    }

    // `#completed-queue-residue-regression` / `#queue-auto-no-continue`: a new
    // item inserted/reordered ahead of the still-present in-flight head is a
    // re-prioritization, not an in-place head edit, so it must NOT register as
    // `item_modified` (which would halt + strand the whole queue as residue).
    #[test]
    fn head_prompt_modified_false_when_new_item_inserted_ahead_of_present_head() {
        let snapshot = vec![make_prompt("do [#bbb]"), make_prompt("do [#ddd]")];
        let file = vec![
            make_prompt("do [#ccc]"),
            make_prompt("do [#bbb]"),
            make_prompt("do [#ddd]"),
        ];
        assert!(!detect_head_prompt_modified(&snapshot, &file));
    }

    #[test]
    fn head_prompt_modified_false_on_reorder_promoting_existing_item() {
        // Operator promoted #ddd above #bbb; #bbb is still present → reprioritize.
        let snapshot = vec![make_prompt("do [#bbb]"), make_prompt("do [#ddd]")];
        let file = vec![make_prompt("do [#ddd]"), make_prompt("do [#bbb]")];
        assert!(!detect_head_prompt_modified(&snapshot, &file));
    }

    #[test]
    fn head_prompt_modified_true_when_head_text_edited_in_place() {
        // The snapshot head text is gone from the queue (edited in place) → halt.
        let snapshot = vec![make_prompt("do [#bbb]"), make_prompt("do [#ddd]")];
        let file = vec![
            make_prompt("do [#bbb] with extra operator notes"),
            make_prompt("do [#ddd]"),
        ];
        assert!(detect_head_prompt_modified(&snapshot, &file));
    }

    #[test]
    fn head_prompt_modified_false_when_head_unchanged() {
        let snapshot = vec![make_prompt("do [#bbb]"), make_prompt("do [#ddd]")];
        let file = vec![make_prompt("do [#bbb]"), make_prompt("do [#ddd]")];
        assert!(!detect_head_prompt_modified(&snapshot, &file));
    }

    /// `#f4d5`: the destructive-cascade shape. An operator `queue: start`
    /// against a body whose prompts a previous cycle failed to persist yields
    /// `active: false` WITH `consumed_start_fence: true`. Preflight must read
    /// that fence and hold the activation instead of inferring "drained" from
    /// stale emptiness and reverting the operator to `queue: stop`.
    #[test]
    fn start_fence_over_unpersisted_body_still_reports_the_consumed_fence() {
        let entries = vec![QueueEntry::StartFence(None)];
        let act = resolve_activation(&entries, false, false, true);
        assert!(
            !act.active,
            "no remaining prompts, so activation resolves inactive"
        );
        assert!(
            act.consumed_start_fence,
            "the operator's start fence was consumed and MUST stay observable — \
             it is the only evidence that this emptiness may be unpersisted state \
             rather than a real drain"
        );
    }

    #[test]
    fn activation_auto_with_prompts() {
        let entries = vec![make_prompt("do #fix1"), make_prompt("do #fix2")];
        let act = resolve_activation(&entries, true, false, false);
        assert!(act.active);
        assert_eq!(act.trigger, Some(QueueTrigger::Auto));
        assert!(!act.consumed_start_fence);
        assert_eq!(act.entries_after.len(), 2);
    }

    #[test]
    fn activation_auto_empty_queue() {
        let entries: Vec<QueueEntry> = vec![];
        let act = resolve_activation(&entries, true, false, false);
        assert!(!act.active);
        assert!(act.trigger.is_none());
    }

    #[test]
    fn activation_start_fence_bare() {
        let entries = vec![QueueEntry::StartFence(None), make_prompt("do #fix1")];
        let act = resolve_activation(&entries, false, false, false);
        assert!(act.active);
        assert_eq!(act.trigger, Some(QueueTrigger::StartFence));
        assert!(act.consumed_start_fence);
        assert_eq!(act.entries_after.len(), 1);
        assert!(matches!(&act.entries_after[0], QueueEntry::Prompt(p) if p.text == "do #fix1"));
    }

    #[test]
    fn activation_start_fence_bare_no_prompts_after() {
        let entries = vec![QueueEntry::StartFence(None)];
        let act = resolve_activation(&entries, false, false, false);
        assert!(!act.active);
        assert!(act.trigger.is_none());
        assert!(act.consumed_start_fence);
        assert!(act.entries_after.is_empty());
    }

    #[test]
    fn activation_start_fence_with_time_defers() {
        let entries = vec![
            QueueEntry::StartFence(Some("17:00 ET".to_string())),
            make_prompt("run nightly"),
        ];
        let act = resolve_activation(&entries, false, false, false);
        assert!(!act.active);
        assert!(act.deferred);
        assert_eq!(act.start_at, Some("17:00 ET".to_string()));
        assert!(!act.consumed_start_fence);
        assert_eq!(act.entries_after.len(), 2);
    }

    #[test]
    fn activation_exchange_trigger() {
        let entries = vec![make_prompt("do #fix1")];
        let act = resolve_activation(&entries, false, true, false);
        assert!(act.active);
        assert_eq!(act.trigger, Some(QueueTrigger::ExchangeRequest));
    }

    #[test]
    fn activation_exchange_trigger_empty_queue() {
        let entries: Vec<QueueEntry> = vec![];
        let act = resolve_activation(&entries, false, true, false);
        assert!(!act.active);
    }

    #[test]
    fn activation_persisted_active() {
        let entries = vec![make_prompt("do #fix1")];
        let act = resolve_activation(&entries, false, false, true);
        assert!(act.active);
        assert_eq!(act.trigger, Some(QueueTrigger::Persisted));
    }

    #[test]
    fn activation_persisted_empty_queue() {
        let entries: Vec<QueueEntry> = vec![];
        let act = resolve_activation(&entries, false, false, true);
        assert!(!act.active);
    }

    #[test]
    fn activation_canonical_queue_start_drives_persisted_active() {
        // End-to-end (#queue-state-unify): `queue: start` in frontmatter folds
        // onto `queue_active`, which feeds `resolve_activation` as
        // `persisted_active`, activating the queue with the Persisted trigger
        // (auto-loop-continuation eligible).
        let (fm, _) = agent_doc_frontmatter::frontmatter::parse(
            "---\nagent_doc_format: template\nqueue: start\n---\n\n",
        )
        .unwrap();
        let persisted_active = fm.queue_active.unwrap_or(false);
        assert!(persisted_active, "queue: start must set queue_active");

        let entries = vec![make_prompt("do #fix1")];
        let act = resolve_activation(&entries, false, false, persisted_active);
        assert!(act.active);
        assert_eq!(act.trigger, Some(QueueTrigger::Persisted));
    }

    #[test]
    fn marker_control_detects_start_go_stop() {
        use agent_doc_frontmatter::frontmatter::QueueControl;
        let mut attrs = std::collections::HashMap::new();
        assert_eq!(marker_control(&attrs), None);
        attrs.insert("go".to_string(), String::new());
        assert_eq!(marker_control(&attrs), Some(QueueControl::Start));
        attrs.clear();
        attrs.insert("start".to_string(), String::new());
        assert_eq!(marker_control(&attrs), Some(QueueControl::Start));
        attrs.clear();
        attrs.insert("stop".to_string(), String::new());
        assert_eq!(marker_control(&attrs), Some(QueueControl::Pause));
        // stop wins over start/go if both are present.
        attrs.insert("go".to_string(), String::new());
        assert_eq!(marker_control(&attrs), Some(QueueControl::Pause));
        // `#heldloopstophook`: a repeating queue's `stop` holds it too.
        attrs.clear();
        attrs.insert("loop".to_string(), String::new());
        attrs.insert("stop".to_string(), String::new());
        assert_eq!(marker_control(&attrs), Some(QueueControl::Pause));
        attrs.insert("go".to_string(), String::new());
        assert_eq!(marker_control(&attrs), Some(QueueControl::Pause));
        attrs.remove("stop");
        assert_eq!(marker_control(&attrs), Some(QueueControl::Start));
    }

    #[test]
    fn strip_control_from_tag_removes_control_tokens() {
        assert_eq!(
            strip_control_from_tag("<!-- agent:queue preset=\"#p\" go -->"),
            "<!-- agent:queue preset=\"#p\" -->"
        );
        assert_eq!(
            strip_control_from_tag("<!-- agent:queue preset=\"#p\"=true go=true -->"),
            "<!-- agent:queue preset=\"#p\" -->"
        );
        assert_eq!(
            strip_control_from_tag("<!-- agent:queue start -->"),
            "<!-- agent:queue -->"
        );
        assert_eq!(
            strip_control_from_tag("<!-- agent:queue stop -->"),
            "<!-- agent:queue -->"
        );
        // No control token → unchanged.
        assert_eq!(
            strip_control_from_tag("<!-- agent:queue auto -->"),
            "<!-- agent:queue auto -->"
        );
    }

    #[test]
    fn activation_canonical_queue_pause_deactivates() {
        let (fm, _) = agent_doc_frontmatter::frontmatter::parse(
            "---\nqueue: pause\nqueue_active: true\n---\n\n",
        )
        .unwrap();
        // Canonical `queue: pause` wins over a stale `queue_active: true`.
        assert_eq!(fm.queue_active, Some(false));
        let entries = vec![make_prompt("do #fix1")];
        let act = resolve_activation(&entries, false, false, fm.queue_active.unwrap_or(false));
        assert!(!act.active);
    }

    #[test]
    fn activation_auto_takes_precedence_over_exchange() {
        let entries = vec![make_prompt("task")];
        let act = resolve_activation(&entries, true, true, false);
        assert_eq!(act.trigger, Some(QueueTrigger::Auto));
    }

    #[test]
    fn activation_start_fence_takes_precedence_over_exchange() {
        let entries = vec![QueueEntry::StartFence(None), make_prompt("task")];
        let act = resolve_activation(&entries, false, true, false);
        assert_eq!(act.trigger, Some(QueueTrigger::StartFence));
        assert!(act.consumed_start_fence);
    }

    #[test]
    fn activation_none_when_no_triggers() {
        let entries = vec![make_prompt("task")];
        let act = resolve_activation(&entries, false, false, false);
        assert!(!act.active);
        assert!(act.trigger.is_none());
    }

    /// `#a2zx`: repeated boolean flags accumulate permanently because nothing
    /// collapsed a flag that was already present. These are the exact malformed
    /// tags the live `agent-doc-bugs2.md` grew.
    #[test]
    fn normalize_queue_tag_attrs_dedups_repeated_boolean_flags() {
        assert_eq!(
            normalize_queue_tag_attrs(
                "<!-- agent:queue priority preset=\"#spec-test\" priority go -->"
            ),
            "<!-- agent:queue priority preset=\"#spec-test\" go -->",
            "a repeated flag must collapse, preserving first-occurrence order"
        );
        assert_eq!(
            normalize_queue_tag_attrs("<!-- agent:backlog priority priority queue -->"),
            "<!-- agent:backlog priority queue -->"
        );
        // `key=true` normalizes to a bare flag, so it must dedup against one.
        assert_eq!(
            normalize_queue_tag_attrs("<!-- agent:queue priority priority=true go -->"),
            "<!-- agent:queue priority go -->"
        );
        // Idempotent: a clean tag is unchanged.
        assert_eq!(
            normalize_queue_tag_attrs("<!-- agent:queue priority go -->"),
            "<!-- agent:queue priority go -->"
        );
    }

    /// A repeated `key=value` may be a genuine conflict between two different
    /// values, so it must NOT be silently resolved to the first.
    #[test]
    fn normalize_queue_tag_attrs_leaves_repeated_valued_attrs_alone() {
        let tag = "<!-- agent:queue preset=\"#a\" preset=\"#b\" -->";
        assert_eq!(normalize_queue_tag_attrs(tag), tag);
    }

    /// GH #227 (operator decision): `preset=""` is the operator's explicit "no
    /// preset". Every queue-tag rewriter preserves it byte for byte.
    #[test]
    fn queue_tag_rewriters_preserve_explicit_empty_preset() {
        let tag = "<!-- agent:queue subagents preset=\"\" priority go -->\n";
        assert_eq!(normalize_queue_tag_attrs(tag), tag);
        assert_eq!(set_control_in_tag(tag, Some("go")), tag);
        assert_eq!(
            strip_control_from_tag(tag),
            "<!-- agent:queue subagents preset=\"\" priority -->\n"
        );
        assert_eq!(
            set_control_in_tag(
                "<!-- agent:queue subagents preset=\"\" priority -->",
                Some("go")
            ),
            "<!-- agent:queue subagents preset=\"\" priority go -->"
        );
        assert_eq!(
            strip_auto_from_tag("<!-- agent:queue auto preset=\"\" -->"),
            "<!-- agent:queue preset=\"\" -->"
        );
    }

    #[test]
    fn strip_auto_from_tag_removes_auto() {
        assert_eq!(
            strip_auto_from_tag("<!-- agent:queue auto -->"),
            "<!-- agent:queue -->"
        );
        assert_eq!(
            strip_auto_from_tag("<!-- agent:queue auto patch=append -->"),
            "<!-- agent:queue patch=append -->"
        );
        assert_eq!(
            strip_auto_from_tag("<!-- agent:queue auto=true priority=true -->"),
            "<!-- agent:queue priority -->"
        );
    }

    #[test]
    fn strip_auto_from_tag_noop_without_auto() {
        assert_eq!(
            strip_auto_from_tag("<!-- agent:queue -->"),
            "<!-- agent:queue -->"
        );
    }

    #[test]
    fn normalize_queue_tag_attrs_repairs_boolean_true_regression() {
        assert_eq!(
            normalize_queue_tag_attrs(
                "<!-- agent:queue priority=true keep=true preset=\"#spec-test-build-install-commit-push\"=true go=true -->"
            ),
            "<!-- agent:queue priority keep preset=\"#spec-test-build-install-commit-push\" go -->"
        );
    }

    // --- Phase 3: halt detection tests ---

    #[test]
    fn detect_head_modified_same_prompt() {
        let snap = vec![make_prompt("do #fix1"), make_prompt("do #fix2")];
        let file = vec![make_prompt("do #fix1"), make_prompt("do #fix2")];
        assert!(!detect_head_prompt_modified(&snap, &file));
    }

    #[test]
    fn detect_head_modified_different_prompt() {
        let snap = vec![make_prompt("do #fix1"), make_prompt("do #fix2")];
        let file = vec![make_prompt("do #fix1 EDITED"), make_prompt("do #fix2")];
        assert!(detect_head_prompt_modified(&snap, &file));
    }

    #[test]
    fn detect_head_modified_prompt_removed() {
        let snap = vec![make_prompt("do #fix1"), make_prompt("do #fix2")];
        let file = vec![make_prompt("do #fix2")];
        assert!(detect_head_prompt_modified(&snap, &file));
    }

    #[test]
    fn detect_head_modified_both_empty() {
        let snap: Vec<QueueEntry> = vec![];
        let file: Vec<QueueEntry> = vec![];
        assert!(!detect_head_prompt_modified(&snap, &file));
    }

    #[test]
    fn detect_head_modified_snap_empty_file_has() {
        let snap: Vec<QueueEntry> = vec![];
        let file = vec![make_prompt("new item")];
        assert!(detect_head_prompt_modified(&snap, &file));
    }

    #[test]
    fn detect_head_modified_ignores_later_changes() {
        let snap = vec![make_prompt("do #fix1"), make_prompt("do #fix2")];
        let file = vec![make_prompt("do #fix1"), make_prompt("do #fix2 EDITED")];
        assert!(!detect_head_prompt_modified(&snap, &file));
    }

    #[test]
    fn detect_head_modified_skips_control_fences() {
        let snap = vec![QueueEntry::StopFence, make_prompt("task")];
        let file = vec![QueueEntry::StopFence, make_prompt("task")];
        assert!(!detect_head_prompt_modified(&snap, &file));
    }

    #[test]
    fn stop_fence_at_head_detected() {
        let entries = vec![QueueEntry::StopFence, make_prompt("task")];
        assert!(has_stop_fence_at_head(&entries));
    }

    #[test]
    fn stop_fence_not_at_head() {
        let entries = vec![make_prompt("task"), QueueEntry::StopFence];
        assert!(!has_stop_fence_at_head(&entries));
    }

    #[test]
    fn stop_fence_empty_entries() {
        let entries: Vec<QueueEntry> = vec![];
        assert!(!has_stop_fence_at_head(&entries));
    }

    #[test]
    fn time_gate_at_head_detected() {
        let entries = vec![
            QueueEntry::StartFence(Some("17:00 ET".to_string())),
            make_prompt("task"),
        ];
        assert_eq!(time_gate_at_head(&entries), Some("17:00 ET"));
    }

    #[test]
    fn time_gate_at_head_bare_start_not_time_gate() {
        let entries = vec![QueueEntry::StartFence(None), make_prompt("task")];
        assert_eq!(time_gate_at_head(&entries), None);
    }

    #[test]
    fn time_gate_at_head_prompt_first() {
        let entries = vec![
            make_prompt("task"),
            QueueEntry::StartFence(Some("17:00 ET".to_string())),
        ];
        assert_eq!(time_gate_at_head(&entries), None);
    }

    #[test]
    fn parse_preserves_unrecognized_freetext_as_freeform_instead_of_failing() {
        // A queue polluted with prose (the contamination class) must not fail
        // every consume/resume guard that parses the queue.
        let body = "JB `Run Agent Doc` error:\n- do [#existing]\nThe response should contain the prompt.\n";
        let entries = parse(body).expect("polluted queue must parse, not bail");
        // The free-text lines are preserved as Freeform.
        assert_eq!(
            entries
                .iter()
                .filter(|e| matches!(e, QueueEntry::Freeform(_)))
                .count(),
            2
        );
        // The real prompt item is still recognized and actionable.
        let prompts = prompts(&entries);
        assert_eq!(prompts.len(), 1);
        assert_eq!(prompts[0].text, "do [#existing]");
    }

    #[test]
    fn freeform_round_trips_through_render() {
        let body = "stray prose line\n- do [#real]\n";
        let rendered = render(&parse(body).unwrap());
        assert!(rendered.contains("stray prose line"));
        assert!(rendered.contains("- do [#real]"));
        // Re-parsing the rendered output is stable.
        let reparsed = parse(&rendered).unwrap();
        assert_eq!(prompts(&reparsed).len(), 1);
        assert_eq!(
            reparsed
                .iter()
                .filter(|e| matches!(e, QueueEntry::Freeform(_)))
                .count(),
            1
        );
    }

    #[test]
    fn freeform_is_not_an_actionable_prompt() {
        let entries = vec![
            QueueEntry::Freeform("just a note".to_string()),
            QueueEntry::Freeform("another note".to_string()),
        ];
        assert!(prompts(&entries).is_empty());
        assert!(first_prompt(&entries).is_none());
    }

    #[test]
    fn unclosed_bare_fence_does_not_swallow_real_items_beneath_it() {
        // The exact live-corruption shape: a stray `---` separator with no
        // matching close, followed by the real preset + queue items. The `---`
        // must be preserved as Freeform and the items must still parse as
        // actionable prompts (not swallowed into an unclosed fence).
        let body = "---\npreset #spec-test\n- do [#first]\n- do [#second]\n";
        let entries = parse(body).expect("unbalanced fences must not fail the parse");
        let prompts = prompts(&entries);
        assert_eq!(prompts.len(), 2);
        assert_eq!(prompts[0].text, "do [#first]");
        assert_eq!(prompts[1].text, "do [#second]");
        assert!(
            entries
                .iter()
                .any(|e| matches!(e, QueueEntry::Preset(p) if p == "#spec-test"))
        );
        assert!(
            entries
                .iter()
                .any(|e| matches!(e, QueueEntry::Freeform(s) if s.trim() == "---")),
            "the stray --- separator is preserved as Freeform"
        );
    }

    #[test]
    fn unclosed_prompt_fence_is_preserved_as_freeform_separator() {
        // A stray ``` opener with no closer is preserved, and the `- do` item
        // beneath it still parses.
        let body = "```\n- do [#real]\n";
        let entries = parse(body).expect("unclosed prompt fence must not fail the parse");
        assert_eq!(prompts(&entries).len(), 1);
        assert_eq!(prompts(&entries)[0].text, "do [#real]");
    }

    /// #sqedit-race Phase 3: prove the queue parse/render round-trip is a fixed
    /// point on an already-malformed queue — it must **converge, not amplify**.
    ///
    /// The live-corruption shapes a prior supervisor/editor race left behind
    /// (double-pinned heads, stray `~~~done` openers without closers, runs of
    /// empty `---` separators that previously split or dropped a real head like
    /// `#fbwire`) must collapse to a stable canonical form after a single
    /// `#qfoldedhead`: the exact shape committed as `b48c6d6cf` after an editor
    /// paste replaced the bullets of every line but the first with continuation
    /// indent. Sixteen operator-authored ids collapsed into ONE addressable
    /// head, so a single drain would have struck all sixteen.
    #[test]
    fn folded_id_per_line_paste_is_split_back_into_one_head_per_id() {
        let folded = concat!(
            "- Read the handoff completely, then continue its remaining work.\n",
            "- [#recommendedungatereview-b1cb]\n",
            "  [#recommendedungatereview-9g0v]\n",
            "  [#recommendedungatereview-zw66]\n",
        );
        let entries = parse(folded).unwrap();
        // The fold really is a single head before healing.
        let prompt_count = entries
            .iter()
            .filter(|e| matches!(e, QueueEntry::Prompt(_)))
            .count();
        assert_eq!(prompt_count, 2, "fold must present as one id-bearing head");

        let healed = heal_folded_id_per_line_prompts(&entries).expect("fold must be healed");
        assert_eq!(
            render(&healed),
            concat!(
                "- Read the handoff completely, then continue its remaining work.\n",
                "- [#recommendedungatereview-b1cb]\n",
                "- [#recommendedungatereview-9g0v]\n",
                "- [#recommendedungatereview-zw66]\n",
            )
        );
        // Idempotent: a well-segmented queue is left untouched.
        assert!(heal_folded_id_per_line_prompts(&healed).is_none());
    }

    /// The operator's `do ` directive prefix must survive the split verbatim —
    /// healing re-segments lines, it never rewrites their text.
    #[test]
    fn folded_head_split_preserves_the_do_directive_prefix() {
        let folded = "- do [#aaa]\n  do [#bbb]\n";
        let healed =
            heal_folded_id_per_line_prompts(&parse(folded).unwrap()).expect("fold must be healed");
        assert_eq!(render(&healed), "- do [#aaa]\n- do [#bbb]\n");
    }

    /// A genuine multi-line prompt whose continuation lines are prose is NOT a
    /// fold; splitting it would shred one operator prompt into fragments.
    #[test]
    fn multiline_prose_head_is_not_treated_as_a_folded_paste() {
        let prose = "- do [#aaa] and then\n  explain the tradeoffs in the response\n";
        assert!(heal_folded_id_per_line_prompts(&parse(prose).unwrap()).is_none());
    }

    /// After healing, the backlog mirror sees each id on its own head, so the
    /// queue converges instead of the fold hiding fifteen ids forever.
    #[test]
    fn healed_fold_lets_the_backlog_mirror_address_every_id() {
        let folded = "- [#aaa]\n  [#bbb]\n";
        let entries = parse(folded).unwrap();
        let healed = heal_folded_id_per_line_prompts(&entries).expect("fold must be healed");
        let heads: Vec<Vec<String>> = healed
            .iter()
            .filter(|e| matches!(e, QueueEntry::Prompt(_)))
            .map(queue_entry_reference_ids)
            .collect();
        assert_eq!(
            heads,
            vec![vec!["aaa".to_string()], vec!["bbb".to_string()]],
            "each id must be its own addressable head"
        );
    }

    /// `render(parse(x))` pass, and every subsequent pass must be a no-op. If the
    /// round-trip ever grew the body (re-mangled an entry, multiplied a pin, or
    /// re-injected a stray separator) it would feed the qchurn loop forever.
    #[test]
    fn render_parse_is_fixed_point_on_malformed_queue() {
        let normalize =
            |s: &str| render(&parse(s).expect("parse must never fail on a polluted queue"));
        let pin_count = |s: &str| s.matches(":pushpin:").count();

        // The compounded malformed shape: empty `---` separator runs top and
        // bottom, a double-pinned id head, an orphaned `~~~done` opener with no
        // matching closer, a stray `:round_pushpin:` note line, and two real
        // directive heads plus a free-text question that must all survive.
        let malformed = "\
---
---
- :pushpin: :pushpin: do [#dup]
~~~done
- do [#real]
:round_pushpin: orphan note line
---
---
- a genuine free-text question?
";

        let once = normalize(malformed);
        let twice = normalize(&once);

        // (1) The round-trip is a fixed point: a second pass changes nothing.
        assert_eq!(
            once, twice,
            "render(parse(x)) must be a fixed point — got amplification:\n--- once ---\n{once}\n--- twice ---\n{twice}"
        );

        // (2) No real directive/free-text head is dropped (the #fbwire-style
        //     head-loss amplification bug).
        let parsed_once = parse(&once).unwrap();
        let prompts_once = prompts(&parsed_once);
        let texts: Vec<&str> = prompts_once.iter().map(|p| p.text.as_str()).collect();
        assert_eq!(
            prompts_once.len(),
            3,
            "all three real heads must survive normalization, got {texts:?}"
        );
        assert!(texts.iter().any(|t| t.contains("do [#dup]")));
        assert!(texts.iter().any(|t| t.contains("do [#real]")));
        assert!(
            texts
                .iter()
                .any(|t| t.contains("a genuine free-text question?"))
        );

        // (3) Pins converge, never amplify: the double pin is preserved verbatim
        //     (canonical-collapse to a single pin is `apply_operator_pin`'s job
        //     during maintenance), but the count must not grow pass-over-pass.
        assert_eq!(
            pin_count(&once),
            pin_count(&twice),
            "pin markers must not amplify across round-trips"
        );

        // (4) The stray empty `---` separator runs are collapsed away, not
        //     re-injected or re-split into more separators.
        assert!(
            !once.contains("---"),
            "empty `---` separator runs must collapse, not survive/amplify:\n{once}"
        );
    }

    /// #sqedit-race Phase 3 (property form): the round-trip is a fixed point over
    /// a family of independently-malformed queue bodies, so the convergence
    /// guarantee is not specific to one hand-picked corruption shape.
    #[test]
    fn render_parse_fixed_point_property_over_malformed_family() {
        let normalize = |s: &str| render(&parse(s).expect("parse must never fail"));
        let cases = [
            // double pins + trailing empty fence run
            "- :pushpin: :pushpin: do [#a]\n---\n---\n",
            // orphan completed-fence opener wedged above a real item
            "~~~done\n- do [#b]\n",
            // interleaved stray separators and a free-text head
            "---\n- first?\n---\n---\n- second?\n",
            // stray prose note between two id heads
            "- do [#c]\nrandom pasted log line\n- do [#d]\n",
            // a real multiline `---` fenced head sandwiched in separator runs
            "---\n---\nmulti line\nhead body\n---\n- do [#e]\n",
            // #qdedupsync: a pinned + bare same-id `do [#id]` family. render(parse)
            // itself must be a fixed point (it preserves both heads verbatim — the
            // collapse is a separate maintenance step, `dedup_pin_variant_do_heads`),
            // so the round-trip must neither drop nor multiply either variant.
            "- :pushpin: do [#6b5hwire]\n- do [#6b5hwire]\n",
            // #qauthorder: a duplicated free-text operator line (one pin-injected,
            // one struck). render(parse) preserves all variants verbatim — the
            // collapse is a separate maintenance step (`dedup_free_text_heads`) —
            // so the round-trip must neither drop nor multiply any line.
            "- :pushpin: keep operator order\n- keep operator order\n- ~~keep operator order~~\n",
        ];
        for case in cases {
            let once = normalize(case);
            let twice = normalize(&once);
            assert_eq!(
                once, twice,
                "render(parse(x)) must be a fixed point for case:\n{case}\n--- once ---\n{once}\n--- twice ---\n{twice}"
            );
        }
    }

    // ---- Nested queue lists (`#queuenest` / `#f1s3`) ----

    #[test]
    fn canonical_response_tree_owner_is_inert_without_an_executable_child() {
        let entries = parse(concat!(
            "- ### Group\n",
            "  - Response tree root\n",
            "    - **Response [#r-0123456789ab]**\n",
            "      - **Summary:** Work was recorded.\n",
            "  - New sibling task\n",
        ))
        .unwrap();

        assert!(entry_is_group_parent(&entries, 1), "{entries:#?}");
        let executable = executable_prompt_indexes(&entries);
        assert_eq!(executable.len(), 1, "{entries:#?}");
        assert_eq!(
            prompt_of(&entries[executable[0]]).unwrap().text,
            "New sibling task"
        );
    }

    /// Indented tracked items parse as real nested prompts, retaining their
    /// depth. Before this they failed `strip_prefix("- ")` at column 0 and fell
    /// through to inert `Freeform`. (Nested FREE-TEXT rows are the parent's
    /// sub-prompts instead: `#nestedsubprompts`.)
    #[test]
    fn nested_items_parse_with_indent() {
        let body = "- parent epic\n  - do [#first]\n  - do [#second]\n- another top level\n";
        let entries = parse(body).unwrap();

        let items: Vec<(&str, usize)> = entries
            .iter()
            .filter_map(|e| match e {
                QueueEntry::Prompt(p) => Some((p.text.as_str(), p.indent)),
                _ => None,
            })
            .collect();

        assert_eq!(
            items,
            vec![
                ("parent epic", 0),
                ("do [#first]", 2),
                ("do [#second]", 2),
                ("another top level", 0),
            ]
        );
    }

    fn nest_row(text: &str, indent: usize) -> QueueEntry {
        QueueEntry::Prompt(QueuePrompt {
            note: None,
            text: text.to_string(),
            multiline: false,
            indent,
            ordered_marker: None,
        })
    }

    /// `#nestvector`: ancestors from the root, joined with `: `, then the leaf.
    #[test]
    fn nest_vector_joins_root_parent_and_item() {
        let entries = vec![
            nest_row("root parent", 0),
            nest_row("parent", 2),
            nest_row("item", 4),
        ];
        assert_eq!(
            nest_vector_for_prompt_text(&entries, "item").as_deref(),
            Some("root parent: parent: item")
        );
        assert_eq!(nest_vector_for_prompt_text(&entries, "root parent"), None);
        assert_eq!(
            nest_vector_for_prompt_text(&entries, "parent").as_deref(),
            Some("root parent: parent")
        );
        assert!(entry_is_ancestor_of(&entries, 0, 2));
        assert!(entry_is_ancestor_of(&entries, 1, 2));
        assert!(!entry_is_ancestor_of(&entries, 1, 0));
    }

    /// An earlier sibling branch is not an ancestor.
    #[test]
    fn nest_vector_skips_an_earlier_sibling_branch() {
        let entries = vec![
            nest_row("root", 0),
            nest_row("other", 2),
            nest_row("buried", 4),
            nest_row("parent2", 2),
            nest_row("item", 4),
        ];
        assert_eq!(
            nest_vector_for_prompt_text(&entries, "item").as_deref(),
            Some("root: parent2: item")
        );
        assert!(!entry_is_ancestor_of(&entries, 1, 4));
        assert!(!entry_is_ancestor_of(&entries, 2, 4));
        assert!(entry_is_ancestor_of(&entries, 3, 4));
    }

    /// A multi-line leaf keeps its continuation lines after the prefixed first line.
    #[test]
    fn nest_vector_prefixes_only_the_first_line_of_a_multiline_leaf() {
        let entries = vec![
            nest_row("root parent", 0),
            nest_row("first line of the item\ncontinued", 2),
        ];
        assert_eq!(
            nest_vector_for_prompt_text(&entries, "first line of the item\ncontinued").as_deref(),
            Some("root parent: first line of the item\ncontinued")
        );
    }

    /// Id ancestors collapse to `#id`. A `do [#id]` leaf stays the item text.
    #[test]
    fn nest_vector_keeps_a_do_directive_leaf_and_labels_id_ancestors() {
        let body = "- parent epic\n  - do [#first]\n";
        let entries = parse(body).unwrap();
        assert_eq!(
            nest_vector_for_prompt_text(&entries, "do [#first]").as_deref(),
            Some("parent epic: do [#first]")
        );

        let smoked =
            "- 📥 [#vscodecodersmoke]\n  - Where does this file live? My Coder agent is asking.\n";
        let entries = parse(smoked).unwrap();
        let child = "Where does this file live? My Coder agent is asking.";
        assert_eq!(
            nest_vector_for_prompt_text(&entries, child).as_deref(),
            Some("#vscodecodersmoke: Where does this file live? My Coder agent is asking.")
        );
        let struck =
            "- [#vscodecodersmoke]\n  - ~~Where does this file live? My Coder agent is asking.~~\n";
        let entries = parse(struck).unwrap();
        assert!(matches!(entries[1], QueueEntry::Completed(_)));
        assert_eq!(
            nest_vector_for_prompt_text(&entries, child).as_deref(),
            Some("#vscodecodersmoke: Where does this file live? My Coder agent is asking.")
        );
    }

    /// A checklist id behind the box is still `#id`. The leaf keeps its box.
    #[test]
    fn nest_vector_labels_a_checkbox_id_ancestor_as_its_id() {
        let open = "- [ ] [#alpha] parent epic\n  - [ ] [#beta] child work\n";
        let entries = parse(open).unwrap();
        assert_eq!(
            nest_vector_for_prompt_text(&entries, "[ ] [#beta] child work").as_deref(),
            Some("#alpha: [ ] [#beta] child work")
        );

        let gated = "- [/release] [#alpha] parent epic\n  - do [#beta]\n";
        let entries = parse(gated).unwrap();
        assert_eq!(
            nest_vector_for_prompt_text(&entries, "do [#beta]").as_deref(),
            Some("#alpha: do [#beta]")
        );

        let prose = "- [ ] parent epic\n  - [ ] child work\n";
        let entries = parse(prose).unwrap();
        assert_eq!(
            nest_vector_for_prompt_text(&entries, "[ ] child work").as_deref(),
            Some("[ ] parent epic: [ ] child work")
        );
    }

    /// A flat head has no vector; every nested free-text leaf carries lineage.
    #[test]
    fn nest_vector_is_absent_for_flat_heads_and_present_for_nested_leaves() {
        let flat = parse("- ship the fix\n").unwrap();
        assert_eq!(nest_vector_for_prompt_text(&flat, "ship the fix"), None);

        let nested = parse(SUBPROMPT_BODY).unwrap();
        assert!(entry_is_group_parent(&nested, 0));
        assert_eq!(
            nest_vector_for_prompt_text(&nested, "So this is the first subtask.").as_deref(),
            Some("Sync PR and Jira state into this document.: So this is the first subtask.")
        );
    }

    fn assert_nest_submission(submitted: &str, lineage: &str) {
        assert!(
            submitted.starts_with(&format!("{lineage}\n")),
            "expected lineage {lineage:?} at the start of {submitted}"
        );
        assert!(
            submitted
                .contains("Prompt tree (`#nestsubmit`, context only; run the lineage above):\n"),
            "{submitted}"
        );
        assert_ne!(submitted.trim(), lineage);
    }

    /// `#nestsubmit`: the prompt handed to a worker is the lineage plus the tree.
    #[test]
    fn submitted_prompt_uses_the_nest_vector_for_a_nested_leaf() {
        let body = "\
- 📥 https://github.com/haiven-dev/haiven-api/pull/758
  - ☑️ [#subagent:pr767-rebase#1] #rebase
- parent epic
  - do [#first]
";
        let entries = parse(body).unwrap();
        let rebase = submitted_prompt_for_nth(&entries, "#rebase", 0, |_| false);
        assert_nest_submission(
            &rebase,
            "https://github.com/haiven-dev/haiven-api/pull/758: #rebase",
        );
        assert!(rebase.contains("parent epic"), "{rebase}");
        assert!(rebase.contains("do [#first]"), "{rebase}");
        let first = submitted_prompt_for_nth(&entries, "do [#first]", 0, |_| false);
        assert_nest_submission(&first, "parent epic: do [#first]");
        assert!(
            first.contains("https://github.com/haiven-dev/haiven-api/pull/758"),
            "{first}"
        );
        assert_eq!(
            submitted_prompt_for_nth(&entries, "/clear", 0, |_| false),
            "/clear"
        );

        let flat = parse("- ship the fix\n").unwrap();
        assert_eq!(
            submitted_prompt_for_nth(&flat, "ship the fix", 0, |_| false),
            "ship the fix"
        );
        let nested = parse(SUBPROMPT_BODY).unwrap();
        let submitted =
            submitted_prompt_for_nth(&nested, "So this is the first subtask.", 0, |_| false);
        assert_nest_submission(
            &submitted,
            "Sync PR and Jira state into this document.: So this is the first subtask.",
        );

        let multiline = vec![
            nest_row("root parent", 0),
            nest_row("first line of the item\ncontinued", 2),
        ];
        let submitted =
            submitted_prompt_for_nth(&multiline, "first line of the item\ncontinued", 0, |_| {
                false
            });
        assert_nest_submission(&submitted, "root parent: first line of the item\ncontinued");
        assert!(submitted.contains("continued"), "{submitted}");
    }

    /// `#nestsubmit`: a leaf runs with its lineage and the other branch.
    #[test]
    fn submitted_prompt_includes_the_sibling_branch_with_the_lineage() {
        let entries = vec![
            nest_row("root", 0),
            nest_row("other", 2),
            nest_row("buried?", 4),
            nest_row("parent2", 2),
            nest_row("item", 4),
        ];
        let submitted = submitted_prompt_for_nth(&entries, "item", 0, |_| false);
        assert_nest_submission(&submitted, "root: parent2: item");
        assert!(submitted.contains(">   - other\n"), "{submitted}");
        assert!(
            submitted
                .lines()
                .any(|line| line.contains("buried?") && line.ends_with("[context]")),
            "{submitted}"
        );
        assert!(
            submitted.contains(">     - item (this leaf)"),
            "{submitted}"
        );
        assert!(
            !submitted.contains(">     - buried? (this leaf)"),
            "{submitted}"
        );
        let ids = crate::queue_directive::do_directive_target_ids(&[submitted]);
        assert!(
            ids.is_empty(),
            "sibling context is not a directive: {ids:?}"
        );
        assert_eq!(
            submitted_prompt_for_nth(&entries, "item", 0, |_| false)
                .lines()
                .next(),
            Some("root: parent2: item")
        );
    }

    /// A struck earlier duplicate does not supply the parent. A skipped earlier
    /// live row yields the next parent. A batch walks those rows in order.
    #[test]
    fn submitted_prompt_keeps_each_duplicate_leaf_with_its_own_parent() {
        let struck_first = "\
- https://github.com/haiven-dev/haiven-api/pull/736
  - ~~#rebase~~
- https://github.com/haiven-dev/haiven-api/pull/758
  - #rebase
";
        let entries = parse(struck_first).unwrap();
        let submitted = submitted_prompt_for_nth(&entries, "#rebase", 0, |_| false);
        assert_nest_submission(
            &submitted,
            "https://github.com/haiven-dev/haiven-api/pull/758: #rebase",
        );
        assert!(
            submitted.contains("https://github.com/haiven-dev/haiven-api/pull/736"),
            "{submitted}"
        );

        let both_live = "\
- https://github.com/haiven-dev/haiven-api/pull/736
  - ☑️ [#subagent:pr736-rebase#1] #rebase
- https://github.com/haiven-dev/haiven-api/pull/758
  - #rebase
";
        let entries = parse(both_live).unwrap();
        let skipped =
            submitted_prompt_for_nth(&entries, "#rebase", 0, |row| row.contains("pr736-rebase"));
        assert_nest_submission(
            &skipped,
            "https://github.com/haiven-dev/haiven-api/pull/758: #rebase",
        );
        let heads = vec!["#rebase".to_string(), "#rebase".to_string()];
        let submitted = submitted_prompts_in_order(&entries, &heads, |_| false);
        assert_eq!(submitted.len(), 2);
        assert_nest_submission(
            &submitted[0],
            "https://github.com/haiven-dev/haiven-api/pull/736: #rebase",
        );
        assert_nest_submission(
            &submitted[1],
            "https://github.com/haiven-dev/haiven-api/pull/758: #rebase",
        );
        assert!(submitted[0].contains("pull/758"), "{}", submitted[0]);
        assert!(submitted[1].contains("pull/736"), "{}", submitted[1]);
        assert!(
            !submitted[0].contains("pull/758: #rebase"),
            "the first leaf's lineage stays its own parent: {}",
            submitted[0]
        );
    }

    // ---- Nested sub-prompts (`#nestedsubprompts`) ----

    const SUBPROMPT_BODY: &str = concat!(
        "- Sync PR and Jira state into this document.\n",
        "  - So this is the first subtask.\n",
        "  - This is the second subtask.\n",
        "    wrapped onto a second line\n",
        "- separate flat head\n",
    );

    /// Every free-text list row is a distinct entry and overlay node. The
    /// parent becomes context; its nested leaves are independently executable.
    #[test]
    fn nested_free_text_rows_are_leaf_only_entries() {
        let spans = parse_spans(SUBPROMPT_BODY).unwrap();
        assert_eq!(spans.len(), 4, "{spans:?}");
        let QueueEntry::Prompt(parent) = &spans[0].0 else {
            panic!("{spans:?}");
        };
        assert_eq!(parent.text, "Sync PR and Jira state into this document.");
        assert_eq!(parent.indent, 0);
        let entries = parse(SUBPROMPT_BODY).unwrap();
        assert_eq!(render(&entries), SUBPROMPT_BODY);
        let heads: Vec<&str> = prompts(&entries).iter().map(|p| p.text.as_str()).collect();
        assert_eq!(
            heads,
            vec![
                "So this is the first subtask.",
                "This is the second subtask.\n    wrapped onto a second line",
                "separate flat head",
            ]
        );
        assert!(entry_is_group_parent(&entries, 0));

        let doc = format!("<!-- agent:run -->\n{SUBPROMPT_BODY}<!-- /agent:run -->\n");
        let body_start = doc.find('\n').unwrap() + 1;
        let nodes = agent_doc_markdown_ast::mutations::item_nodes(&doc, "queue").unwrap();
        assert_eq!(nodes.len(), spans.len(), "{nodes:#?}");
        for (node, (_, range)) in nodes.iter().zip(spans.iter()) {
            assert_eq!(node.item.start_byte - body_start, range.start);
            assert_eq!(node.item.end_byte - body_start, range.end);
        }
        assert_eq!(nodes[0].item.text, parent.text);
    }

    /// The parent's identity is its parent part: editing, adding or striking
    /// a child keeps the work identity, the overlay node key and the claim
    /// handle.
    #[test]
    fn leaf_edits_never_turn_the_parent_back_into_executable_work() {
        let edited = SUBPROMPT_BODY
            .replace("second subtask.", "second subtask, steered.")
            .replace(
                "- separate flat head\n",
                "  - ~~So this is a new third subtask.~~\n- separate flat head\n",
            );
        let before_entries = parse(SUBPROMPT_BODY).unwrap();
        let after_entries = parse(&edited).unwrap();
        assert!(entry_is_group_parent(&before_entries, 0));
        assert!(entry_is_group_parent(&after_entries, 0));
        assert_eq!(
            prompts(&before_entries)[0].text,
            "So this is the first subtask."
        );
        assert_eq!(
            prompts(&after_entries)[0].text,
            "So this is the first subtask."
        );
        assert_ne!(
            prompts(&before_entries)[1].text,
            prompts(&after_entries)[1].text
        );
        let key = |body: &str| {
            let doc = format!("<!-- agent:run -->\n{body}<!-- /agent:run -->\n");
            agent_doc_markdown_ast::mutations::item_nodes(&doc, "queue").unwrap()[0]
                .node_key
                .clone()
        };
        assert_eq!(key(SUBPROMPT_BODY), key(&edited));
        assert_eq!(
            crate::queue_claim::claim_item_handle(&prompts(&after_entries)[1].text),
            "This is the second subtask, steered.\n    wrapped onto a second line"
        );
    }

    /// Striking a context parent changes only that row. Its executable leaves
    /// remain live and independently addressable.
    #[test]
    fn striking_a_parent_never_retires_its_executable_leaves() {
        let doc = format!("<!-- agent:run -->\n{SUBPROMPT_BODY}<!-- /agent:run -->\n");
        let nodes = agent_doc_markdown_ast::mutations::item_nodes(&doc, "queue").unwrap();
        let struck =
            agent_doc_markdown_ast::mutations::consume_node(&doc, "queue", &nodes[0].node_key)
                .unwrap();
        let struck_block = concat!(
            "- ### ~~Sync PR and Jira state into this document.~~\n",
            "  - So this is the first subtask.\n",
            "  - This is the second subtask.\n",
            "    wrapped onto a second line\n",
        );
        assert!(struck.contains(struck_block), "{struck}");
        let body = &struck[struck.find('\n').unwrap() + 1..struck.find("<!-- /agent:run").unwrap()];
        let entries = parse(body).unwrap();
        assert!(
            matches!(entries[0], QueueEntry::Completed(_)),
            "{entries:?}"
        );
        assert_eq!(entries.len(), 4, "{entries:?}");
        assert_eq!(
            super::render(&entries),
            format!("{struck_block}- ### separate flat head\n")
        );
        assert_eq!(
            prompts(&entries)
                .iter()
                .map(|p| p.text.as_str())
                .collect::<Vec<_>>(),
            vec![
                "So this is the first subtask.",
                "This is the second subtask.\n    wrapped onto a second line",
                "separate flat head",
            ]
        );
        let struck_nodes = agent_doc_markdown_ast::mutations::item_nodes(&struck, "queue").unwrap();
        assert_eq!(struck_nodes.len(), 4);
        assert!(struck_nodes[0].item.struck);
        assert!(!struck_nodes[1].item.struck);

        let patch = agent_doc_markdown_ast::mutations::MutationNodePatch {
            component: "queue".to_string(),
            node_key: struck_nodes[0].node_key.clone(),
            op: agent_doc_markdown_ast::mutations::MutationNodePatchOp::Unstrike,
            content: None,
            expected_content: None,
            before: None,
            after: None,
            order: Vec::new(),
        };
        let restored = agent_doc_markdown_ast::mutations::apply_node_patches(
            &struck,
            std::slice::from_ref(&patch),
        )
        .unwrap();
        assert_eq!(
            restored,
            struck.replace(
                "- ### ~~Sync PR and Jira state into this document.~~",
                "- ### Sync PR and Jira state into this document."
            )
        );
        let restored_body =
            &restored[restored.find('\n').unwrap() + 1..restored.find("<!-- /agent:run").unwrap()];
        assert!(matches!(
            parse(restored_body).unwrap()[0],
            QueueEntry::Prompt(_)
        ));

        // Completing only the parent entry likewise leaves every leaf alone.
        let QueueEntry::Prompt(live) = parse(SUBPROMPT_BODY).unwrap()[0].clone() else {
            unreachable!()
        };
        assert_eq!(
            render(&[QueueEntry::Completed(live)]),
            "- ~~Sync PR and Jira state into this document.~~\n"
        );
    }

    /// Any other strike spelling still retires the children with the parent:
    /// one completed entry whose render normalizes the strike spelling (as a
    /// struck flat row's does) and strikes the children with it.
    #[test]
    fn a_non_canonical_parent_strike_leaves_its_children_live() {
        let body =
            "- ~~parent~~ — auto-struck: answered (#ftstrike)\n  - child one\n  - child two\n";
        let entries = parse(body).unwrap();
        assert_eq!(entries.len(), 3, "{entries:?}");
        assert!(
            matches!(entries[0], QueueEntry::Completed(_)),
            "{entries:?}"
        );
        assert_eq!(
            prompts(&entries)
                .iter()
                .map(|prompt| prompt.text.as_str())
                .collect::<Vec<_>>(),
            vec!["child one", "child two"]
        );
        // `#strucknotekeep`: the parent's auto-struck note survives the render.
        assert_eq!(render(&entries), body);
        let doc = format!("<!-- agent:run -->\n{body}<!-- /agent:run -->\n");
        let nodes = agent_doc_markdown_ast::mutations::item_nodes(&doc, "queue").unwrap();
        assert_eq!(nodes.len(), 3);
        assert!(nodes[0].item.struck);
        assert!(!nodes[1].item.struck);
        assert!(!nodes[2].item.struck);
        let body_start = doc.find('\n').unwrap() + 1;
        assert_eq!(nodes[0].item.start_byte, body_start);
        assert_eq!(
            &doc[nodes[1].item.start_byte..nodes[1].item.end_byte],
            "  - child one\n"
        );
    }

    /// The `agent:run` block from `tasks/sdk/sdk-demo.md` (2026-10-27): a
    /// bare-hashtag free-text parent (a subagent operator-request id, not a
    /// `[#id]` reference) whose first child the response answered.
    const STRUCK_PARENT_ID: &str = "#subagent-operator-request-handoff-integration-id";
    const ANSWERED_CHILD: &str =
        "Describe the choices in more detail. Why do we need a SBX/STG id?";
    const NEW_CHILD: &str = "I don't know if you understand that we moved onto project templates. This means a studio will install a Boss Room project template.";

    fn run_doc(body: &str) -> String {
        format!("<!-- agent:run priority subagents go -->\n{body}<!-- /agent:run -->\n")
    }

    fn run_body(doc: &str) -> &str {
        &doc[doc.find('\n').unwrap() + 1..doc.find("<!-- /agent:run").unwrap()]
    }

    /// `#struckparentkids`: the bare-hashtag head is a free-text parent that
    /// owns its child, and answering it closes the child visibly: the strike
    /// writes `  - ~~child~~`, never a struck parent over a live-looking child.
    #[test]
    fn answering_a_bare_hashtag_parent_strikes_only_its_answer_leaf() {
        let doc = run_doc(&format!("- {STRUCK_PARENT_ID}\n  - {ANSWERED_CHILD}\n"));
        let entries = parse(run_body(&doc)).unwrap();
        assert_eq!(
            entries.len(),
            2,
            "a context parent and answer leaf: {entries:?}"
        );
        assert!(entry_is_group_parent(&entries, 0));
        assert_eq!(prompts(&entries)[0].text, ANSWERED_CHILD);
        let nodes = agent_doc_markdown_ast::mutations::item_nodes(&doc, "queue").unwrap();
        assert_eq!(nodes.len(), 2);
        let struck =
            agent_doc_markdown_ast::mutations::consume_node(&doc, "queue", &nodes[1].node_key)
                .unwrap();
        assert_eq!(
            run_body(&struck),
            format!("- {STRUCK_PARENT_ID}\n  - ~~{ANSWERED_CHILD}~~\n")
        );
        let entries = parse(run_body(&struck)).unwrap();
        assert!(
            matches!(entries[1], QueueEntry::Completed(_)),
            "{entries:?}"
        );
        assert!(prompts(&entries).is_empty());
    }

    /// `#struckparentkids`: a row the operator writes under a closed parent is
    /// new work. The block reopens as ONE live head, verbatim (struck parent
    /// and answered child are its context), in both enumerators; it is a new
    /// work identity, never the answered one; and striking it closes the new
    /// child too, after which the block is completed again.
    #[test]
    fn a_row_added_under_a_closed_parent_is_a_new_live_leaf() {
        let body = format!("- ~~{STRUCK_PARENT_ID}~~\n  - ~~{ANSWERED_CHILD}~~\n  - {NEW_CHILD}\n");
        let doc = run_doc(&body);
        let entries = parse(&body).unwrap();
        assert_eq!(entries.len(), 3, "{entries:?}");
        let QueueEntry::Prompt(head) = &entries[2] else {
            panic!("the new child must be independent live work: {entries:?}");
        };
        assert_eq!(head.text, NEW_CHILD);
        assert_eq!(render(&entries), body);
        assert_eq!(prompts(&entries).len(), 1);
        assert_ne!(
            agent_doc_element_queue::queue_head_identity(&head.text),
            agent_doc_element_queue::queue_head_identity(STRUCK_PARENT_ID),
            "reopened work must not key to the answered (consumed) head"
        );

        let nodes = agent_doc_markdown_ast::mutations::item_nodes(&doc, "queue").unwrap();
        assert_eq!(nodes.len(), 3);
        assert!(!nodes[2].item.struck, "{:#?}", nodes[2]);
        let body_start = doc.find('\n').unwrap() + 1;
        assert_eq!(nodes[2].item.end_byte - body_start, body.len());

        let closed =
            agent_doc_markdown_ast::mutations::consume_node(&doc, "queue", &nodes[2].node_key)
                .unwrap();
        assert_eq!(
            run_body(&closed),
            format!("- ~~{STRUCK_PARENT_ID}~~\n  - ~~{ANSWERED_CHILD}~~\n  - ~~{NEW_CHILD}~~\n")
        );
        assert!(matches!(
            parse(run_body(&closed)).unwrap()[0],
            QueueEntry::Completed(_)
        ));
        // The entries-based completion renders the same shape, never `~~~~`.
        assert_eq!(
            render(&mark_first_n_prompts_completed(&entries, 1)),
            run_body(&closed)
        );
    }

    /// `#struckparentkids`: a canonical child is independent work. Parent
    /// presentation is derived lazily, so a new live child reopens only the
    /// structural parent while the leaf becomes independently executable.
    #[test]
    fn a_new_live_leaf_lazily_reopens_only_its_structural_parent() {
        let legacy = format!("- ~~{STRUCK_PARENT_ID}~~\n  - {ANSWERED_CHILD}\n");
        let entries = parse(&legacy).unwrap();
        assert!(
            matches!(entries[0], QueueEntry::Completed(_)),
            "{entries:?}"
        );
        let projected = project_prompt_runtime_projections(&legacy, &[])
            .unwrap()
            .expect("the stale structural-parent strike is derived away")
            .0;
        assert_eq!(
            projected,
            format!("- ### {STRUCK_PARENT_ID}\n  - {ANSWERED_CHILD}\n")
        );
        assert_eq!(prompts(&entries)[0].text, ANSWERED_CHILD);
        let added = format!("{legacy}  - {NEW_CHILD}\n");
        let projected = project_prompt_runtime_projections(&added, &[])
            .unwrap()
            .expect("adding another leaf keeps the structural parent open")
            .0;
        let entries = parse(&projected).unwrap();
        assert!(matches!(entries[0], QueueEntry::Prompt(_)), "{entries:?}");
        assert_eq!(
            prompts(&entries)
                .iter()
                .map(|prompt| prompt.text.as_str())
                .collect::<Vec<_>>(),
            vec![ANSWERED_CHILD, NEW_CHILD]
        );
    }

    /// Regression from `tasks/tools.md`: PR 29 was struck while four reported
    /// children remained visibly nonterminal. The executable leaves keep their
    /// reports, while the stale structural-parent strike is derived away.
    #[test]
    fn reported_tools_pr_children_lazily_reopen_the_structural_parent() {
        const PARENT: &str = "https://github.com/haiven-dev/haiven-tools/pull/29";
        const REPORTED: [&str; 4] = [
            "[#subagent:pr29_review_threads#1] #address: answer each review item",
            "[#subagent:pr29_resolve_reviews#1] resolve review items",
            "[#subagent:pr29_resolve_preset#1] Draft preset",
            "[#subagent:pr29_fix_ci#1] #fix-ci",
        ];
        let body = format!(
            "- ~~{PARENT}~~\n  - ~~do [#writereviewsuggest]~~\n  - ~~#address~~\n  - ~~#address latest 2~~\n{}",
            REPORTED
                .iter()
                .map(|child| format!("  - ☑️ {child}\n"))
                .collect::<String>()
        );
        let targets = REPORTED
            .iter()
            .map(|child| QueueRowProjection {
                identity: None,
                text: (*child).to_string(),
                marker: agent_doc_document::queue_projection::QueueLifecycleMarker::Reported,
                owner: None,
                blockers: Vec::new(),
            })
            .collect::<Vec<_>>();

        let projected = project_prompt_runtime_projections(&body, &targets)
            .unwrap()
            .expect("reported leaves make the parent incomplete")
            .0;
        assert!(
            projected.starts_with(&format!("- ### {PARENT}\n")),
            "{projected}"
        );
        assert_eq!(projected.matches("☑️").count(), REPORTED.len());
    }

    #[test]
    fn structural_parents_lazily_close_and_reopen_from_leaf_state() {
        let all_done = "- parent\n  - child group\n    - ~~one~~\n    - ~~two~~\n";
        let closed = project_prompt_runtime_projections(all_done, &[])
            .unwrap()
            .expect("all struck leaves close every structural ancestor")
            .0;
        assert_eq!(
            closed,
            "- ### ~~parent~~\n  - ~~child group~~\n    - ~~one~~\n    - ~~two~~\n"
        );

        let with_new_leaf = format!("{closed}    - three\n");
        let reopened = project_prompt_runtime_projections(&with_new_leaf, &[])
            .unwrap()
            .expect("a new leaf reopens every structural ancestor lazily")
            .0;
        assert_eq!(
            reopened,
            "- ### parent\n  - child group\n    - ~~one~~\n    - ~~two~~\n    - three\n"
        );
    }

    #[test]
    fn runtime_projection_drops_strike_note_when_reopening_parent() {
        let closed_group = concat!(
            "- ### ~~previous release~~ — auto-struck: answered this cycle (#ftstrike)\n",
            "  - ~~I approved the previous release.~~\n",
        );
        let body = format!(
            "- ### ~~#release~~ — auto-struck: answered this cycle (#ftstrike)\n  - I approve the release.\n{closed_group}"
        );

        let (projected, _) = project_prompt_runtime_projections(&body, &[])
            .unwrap()
            .expect("the live child reopens its parent");

        assert!(
            projected.starts_with("- ### #release\n  - I approve the release.\n"),
            "{projected}"
        );
        assert!(projected.ends_with(closed_group), "{projected}");
    }

    /// The live rollback: struck `#release` carries an addressed-at receipt and
    /// response rows, and the claim paints `I approve the release.` A fully
    /// struck sibling keeps its note. Marker repair is this same projection.
    #[test]
    fn runtime_projection_reopens_addressed_release_parent_under_claim() {
        use agent_doc_document::queue_projection::{QueueLifecycleMarker, QueueOwnerProjection};

        let body = concat!(
            "- ### ~~#release~~ — auto-struck: answered this cycle (#ftstrike) ⟦addressed-at:2026-12-23T00:37:34.000Z⟧\n",
            "  - **Guidance:** keep one open child\n",
            "  - **Response [#r-435458ecf4d3]**\n",
            "    - **State:** Complete.\n",
            "  - I approve the release.\n",
            "- ### ~~previous release~~ — auto-struck: answered this cycle (#ftstrike) ⟦addressed-at:2026-12-23T00:31:22.000Z⟧\n",
            "  - ~~I approved the previous release.~~\n",
        );
        let targets = [QueueRowProjection {
            identity: None,
            text: "I approve the release.".to_string(),
            marker: QueueLifecycleMarker::Claimed,
            owner: Some(QueueOwnerProjection {
                owner: "subagent:approverelease".to_string(),
                generation: 7,
            }),
            blockers: Vec::new(),
        }];

        let (projected, _) = project_prompt_runtime_projections(body, &targets)
            .expect("claim projection must not reject the reopened parent")
            .expect("the live child reopens #release");

        assert!(projected.starts_with("- ### #release\n"), "{projected}");
        assert!(
            !projected.contains("#release~~"),
            "the reopened parent must not keep its strike: {projected}"
        );
        assert!(
            !projected.contains("00:37:34.000Z"),
            "the reopened parent must not keep its addressed-at receipt: {projected}"
        );
        assert!(
            projected.contains("  - 🟡 [#subagent:approverelease#7] I approve the release.\n"),
            "{projected}"
        );
        assert!(
            projected.contains(
                "- ### ~~previous release~~ — auto-struck: answered this cycle (#ftstrike) ⟦addressed-at:2026-12-23T00:31:22.000Z⟧\n"
            ),
            "{projected}"
        );

        let again = project_prompt_runtime_projections(&projected, &targets)
            .expect("marker repair is the same projection");
        assert!(
            again.is_none(),
            "a second pass changed the document: {}",
            again.unwrap().0
        );
    }

    /// A response continuation before a later `---` fence is one multiline span
    /// that still contains operator rows. Claiming another parent must not
    /// strip those rows' `🙋` or paint `🙋` onto the continuation line.
    /// sdk-dev lost nested workers when this reparse gate fired
    /// (`#multilinefenceprojection`).
    #[test]
    fn runtime_projection_keeps_fenced_operator_rows_while_claiming_a_sibling() {
        use agent_doc_document::queue_projection::{QueueLifecycleMarker, QueueOwnerProjection};

        let body = concat!(
            "- ### ~~#release~~ — auto-struck: answered this cycle (#ftstrike) ⟦addressed-at:2026-12-23T00:37:34.000Z⟧\n",
            "  - I approve the release.\n",
            "- ### plan [#q-aa11bb22cc33]\n",
            "  - **Response [#r-ceace41a5a07]**\n",
            "    - **Summary:** The hosted CI check job is slow.\n",
            "           Total CI time drops from 68–79 to about 15–25 min.\n",
            "        4. **Add `concurrency` groups.**\n",
            "  - 🙋 [#q-ce77e58c72c4] follow-up: operator: Run ``` echo hi ``` [operator-verify]\n",
            "---\n",
            "#sdk-dev-issue example\n",
            "---\n",
        );
        let targets = [QueueRowProjection {
            identity: None,
            text: "I approve the release.".to_string(),
            marker: QueueLifecycleMarker::Claimed,
            owner: Some(QueueOwnerProjection {
                owner: "subagent:approverelease".to_string(),
                generation: 7,
            }),
            blockers: Vec::new(),
        }];

        let (projected, _) = project_prompt_runtime_projections(body, &targets)
            .expect("the multiline span must still round-trip")
            .expect("the live child reopens #release");
        assert!(
            projected.contains("  - 🟡 [#subagent:approverelease#7] I approve the release.\n"),
            "{projected}"
        );
        assert!(
            projected.contains(
                "  - 🙋 [#q-ce77e58c72c4] follow-up: operator: Run ``` echo hi ``` [operator-verify]\n"
            ),
            "{projected}"
        );
        assert!(!projected.contains("🙋 Total CI time"), "{projected}");
        let again = project_prompt_runtime_projections(&projected, &targets)
            .expect("marker repair is the same projection");
        assert!(again.is_none(), "a second pass changed the document");
    }

    /// `#queueinsideresponse`: the live closeout on 2026-12-23 rewrote the
    /// indented plan sentence under [#q-da4cecac6814] into a column-0 `📥`
    /// row between plan items 3 and 4. A later follow-up's ``` and a later
    /// `---` made that sentence a multiline prompt, and painting `📥` on
    /// every bare prompt stripped its indent. The sentence stays response
    /// prose, and a follow-up of the parent lands after the response.
    #[test]
    fn response_continuation_is_not_promoted_inside_the_response_tree() {
        use agent_doc_document::queue_projection::QueueLifecycleMarker;

        const SENTENCE: &str = "           Total CI time drops from 68–79 to about 15–25 min, saving about 50 min per run. Medium cost, 1–2 days. First step: the fast first job.";
        let body = concat!(
            "- ### feature iteration takes too long [#q-da4cecac6814]\n",
            "  - **Response [#r-ceace41a5a07]**\n",
            "    - **Answers:** <!-- agent-doc:response-detail -->\n",
            "      - **The plan (top 5):** <!-- agent-doc:response-detail -->\n",
            "        3. **Split `check` into parallel jobs:** <!-- agent-doc:response-detail -->\n",
            "           - tmux-ci reusing that build. <!-- agent-doc:response-detail -->\n",
            "           Total CI time drops from 68–79 to about 15–25 min, saving about 50 min per run. Medium cost, 1–2 days. First step: the fast first job.\n",
            "        4. **Add `concurrency` groups:** <!-- agent-doc:response-detail -->\n",
            "  - 🙋 [#q-530bca5cf75e] follow-up: operator: run ``` echo hi ``` [operator-verify]\n",
            "---\n",
            "#doc-issue example\n",
            "---\n",
        );
        let entries = parse(body).unwrap();
        assert!(
            prompts(&entries)
                .iter()
                .all(|prompt| !prompt.text.contains("Total CI time")),
            "the plan sentence is response prose: {entries:#?}"
        );
        assert!(
            entries.iter().any(|entry| matches!(
                entry,
                QueueEntry::Freeform(line) if line == SENTENCE
            )),
            "the indented sentence stays one freeform line: {entries:#?}"
        );

        let targets = prompts(&entries)
            .into_iter()
            .filter(|prompt| !prompt.text.starts_with("#doc-issue"))
            .map(|prompt| QueueRowProjection {
                identity: None,
                text: prompt.text.clone(),
                marker: QueueLifecycleMarker::Pending,
                owner: None,
                blockers: Vec::new(),
            })
            .collect::<Vec<_>>();
        let projected = project_prompt_runtime_projections(body, &targets)
            .expect("pending projection round-trips")
            .map(|(text, _)| text)
            .unwrap_or_else(|| body.to_string());
        assert!(
            projected.contains(&format!("{SENTENCE}\n")),
            "pending projection must keep the indented sentence: {projected}"
        );
        assert!(
            !projected.contains("📥 Total CI time"),
            "the sentence must not become a pending queue row: {projected}"
        );
        let sentence_at = projected.find("Total CI time").expect("sentence");
        let item_four = projected
            .find("4. **Add `concurrency` groups:**")
            .expect("plan item 4");
        assert!(
            sentence_at < item_four,
            "plan item 4 stays after the sentence inside the response"
        );

        let doc = format!("<!-- agent:run id=\"main\" -->\n{body}<!-- /agent:run -->\n");
        let with_followup = crate::queue_inbound::plan_queue_followups(
            &doc,
            "main",
            "feature iteration takes too long [#q-da4cecac6814]",
            &["fix the fast first job".to_string()],
        )
        .expect("follow-up inserts");
        let followup_at = with_followup
            .find("fix the fast first job")
            .expect("follow-up row");
        let sentence_at = with_followup.find(SENTENCE).expect("sentence");
        let item_four = with_followup
            .find("4. **Add `concurrency` groups:**")
            .expect("plan item 4");
        assert!(sentence_at < item_four, "{with_followup}");
        assert!(
            item_four < followup_at,
            "a new queue item lands after the response tree: {with_followup}"
        );
        assert!(
            !with_followup.contains("📥 Total CI time"),
            "{with_followup}"
        );
    }

    /// `#keepunstrike`: infra.md and sdk-dev.md mark the queue `subagents keep`.
    /// Completing every nested row must leave the top-level pull-request row
    /// unstruck, including one an earlier pass already struck. A nested group
    /// still closes. Without `keep`, the top-level row still strikes.
    #[test]
    fn keep_leaves_the_top_level_queue_item_unstruck_when_children_complete() {
        let policy = RuntimeProjectionPolicy {
            keep_top_level_unstruck: true,
        };
        let body = concat!(
            "- https://github.com/haiven-dev/haiven-infra/pull/304\n",
            "  - ~~#rebase~~\n",
            "  - ~~#review~~\n",
            "  - child group\n",
            "    - ~~one~~\n",
            "    - ~~two~~\n",
        );
        let kept = project_prompt_runtime_projections_with(body, &[], policy)
            .unwrap()
            .expect("the nested group still closes")
            .0;
        assert_eq!(
            kept,
            concat!(
                "- ### https://github.com/haiven-dev/haiven-infra/pull/304\n",
                "  - ~~#rebase~~\n",
                "  - ~~#review~~\n",
                "  - ~~child group~~\n",
                "    - ~~one~~\n",
                "    - ~~two~~\n",
            )
        );
        assert!(
            !kept.contains("~~https://github.com/haiven-dev/haiven-infra/pull/304~~"),
            "{kept}"
        );

        let already_struck = concat!(
            "- ~~https://github.com/haiven-dev/haiven-sdk/pull/223~~\n",
            "  - ~~#review~~\n",
        );
        let reopened = project_prompt_runtime_projections_with(already_struck, &[], policy)
            .unwrap()
            .expect("keep reopens a derived top-level strike")
            .0;
        assert_eq!(
            reopened,
            concat!(
                "- ### https://github.com/haiven-dev/haiven-sdk/pull/223\n",
                "  - ~~#review~~\n",
            )
        );

        let closed = project_prompt_runtime_projections(body, &[])
            .unwrap()
            .expect("without keep the top-level row still strikes")
            .0;
        assert!(
            closed.contains("- ### ~~https://github.com/haiven-dev/haiven-infra/pull/304~~\n"),
            "{closed}"
        );
        assert!(closed.contains("  - ~~child group~~\n"), "{closed}");
    }

    /// `#opdonereply`: the operator's own `~~done~~` closes the top-level row
    /// even on a `keep` queue. `#keepunstrike` still reopens every other
    /// derived strike.
    #[test]
    fn keep_does_not_reopen_an_operator_done_strike() {
        let policy = RuntimeProjectionPolicy {
            keep_top_level_unstruck: true,
        };
        let body = concat!(
            "- ~~[#q-0d58062d875f] follow-up: operator: remove the duplicate row. [operator-verify] [#q-76f0eded2463] — operator answered “done” (#opdonereply)~~\n",
            "  - ~~done~~\n",
        );
        // A completed parent keeps its strike note. Keep must not reopen it
        // just to paint a heading, and a second pass stays a no-op.
        assert!(
            project_prompt_runtime_projections_with(body, &[], policy)
                .unwrap()
                .is_none(),
            "keep reopened the operator's strike"
        );
        assert!(body.contains("(#opdonereply)~~"));
        let without_note = body.replace(" — operator answered “done” (#opdonereply)", "");
        let reopened = project_prompt_runtime_projections_with(&without_note, &[], policy)
            .unwrap()
            .expect("the same row without the operator strike still reopens")
            .0;
        assert!(!reopened.contains("~~[#q-0d58062d875f]"), "{reopened}");
        assert!(reopened.contains("[operator-verify]"), "{reopened}");
    }

    #[test]
    fn runtime_projection_heads_an_unchanged_kept_parent_with_children() {
        let body = concat!(
            "- https://github.com/haiven-dev/haiven-sdk-unreal/pull/9\n",
            "  - %% fix: remove private repository paths %%\n",
            "  - ~~#rebase ⟦published⟧~~\n",
        );
        let policy = RuntimeProjectionPolicy {
            keep_top_level_unstruck: true,
        };
        let projected = project_prompt_runtime_projections_with(body, &[], policy)
            .unwrap()
            .expect("the missing parent navigation heading is a projection change")
            .0;

        assert_eq!(
            projected,
            concat!(
                "- ### https://github.com/haiven-dev/haiven-sdk-unreal/pull/9\n",
                "  - %% fix: remove private repository paths %%\n",
                "  - ~~#rebase ⟦published⟧~~\n",
            )
        );
        assert!(
            project_prompt_runtime_projections_with(&projected, &[], policy)
                .unwrap()
                .is_none(),
            "the canonical heading is idempotent"
        );
        assert!(
            project_prompt_runtime_projections_with("- standalone leaf\n", &[], policy)
                .unwrap()
                .is_none(),
            "a top-level leaf stays outside this projection"
        );
    }

    #[test]
    fn erroneous_parent_report_is_removed_without_downgrading_reported_leaf() {
        let body = concat!(
            "- ☑️ [#subagent:parent#2] parent ⟦published⟧\n",
            "  - ~~integrated leaf~~\n",
            "  - ☑️ [#subagent:leaf#3] reported leaf ⟦published⟧\n",
        );
        let projected = project_prompt_runtime_projections(body, &[])
            .unwrap()
            .expect("parent lifecycle is derived rather than durable")
            .0;
        assert_eq!(
            projected,
            concat!(
                "- ### parent\n",
                "  - ~~integrated leaf~~\n",
                "  - ☑️ [#subagent:leaf#3] reported leaf ⟦published⟧\n",
            )
        );
    }

    #[test]
    fn discarded_parent_target_never_steals_an_equal_text_leaf_target() {
        use agent_doc_document::queue_projection::QueueLifecycleMarker;
        let body = "- same\n  - same\n";
        let targets = [
            QueueRowProjection {
                identity: None,
                text: "same".to_string(),
                marker: QueueLifecycleMarker::Pending,
                owner: None,
                blockers: Vec::new(),
            },
            QueueRowProjection {
                identity: None,
                text: "same".to_string(),
                marker: QueueLifecycleMarker::Reported,
                owner: None,
                blockers: Vec::new(),
            },
        ];
        let projected = project_prompt_runtime_projections(body, &targets)
            .unwrap()
            .expect("the equal-text leaf receives its own target")
            .0;
        assert_eq!(projected, "- ### same\n  - ☑️ same\n");

        let leaf_only = project_prompt_runtime_projections(body, &targets[1..])
            .unwrap()
            .expect("an absent parent target leaves the equal-text leaf target aligned")
            .0;
        assert_eq!(leaf_only, "- ### same\n  - ☑️ same\n");
    }

    /// A subtree that contains tracked work is a `#f1s3` group, not one
    /// prompt: nothing folds, the tracked leaf stays its own head.
    #[test]
    fn a_tracked_child_keeps_the_group_shape() {
        let body = "- epic\n  - do [#alpha]\n  - remember the logs\n";
        let entries = parse(body).unwrap();
        assert_eq!(entries.len(), 3, "{entries:?}");
        assert!(entry_is_group_parent(&entries, 0));
        let heads: Vec<&str> = prompts(&entries).iter().map(|p| p.text.as_str()).collect();
        assert_eq!(heads, vec!["do [#alpha]", "remember the logs"]);
        assert_eq!(render(&entries), body);
    }

    /// `#nestsubmit`: the api.md `#fix-ci` release leaf stays nested under its
    /// pull request in the document while its submitted prompt carries that
    /// parent lineage. Runtime projection may annotate the leaf, never hoist it.
    #[test]
    fn fix_ci_release_leaf_keeps_its_pull_request_parent() {
        const PARENT: &str = "https://github.com/haiven-dev/haiven-api/pull/717";
        const LEAF: &str = "#fix-ci https://github.com/haiven-dev/haiven-api/pull/717 at head 381f3f911185844d9dc06bf7385b7045d961bd9f: Release";
        let body = format!("- {PARENT}\n  - {LEAF}\n");
        let entries = parse(&body).unwrap();

        assert!(entry_is_group_parent(&entries, 0));
        assert_eq!(render(&entries), body);
        let submitted = submitted_prompt_at(&entries, 1).expect("nested leaf is executable");
        assert!(
            submitted.starts_with(&format!("{PARENT}: {LEAF}\n")),
            "{submitted}"
        );
        assert!(
            submitted.contains(&format!("> - {PARENT}\n>   - {LEAF} (this leaf)")),
            "{submitted}"
        );

        let (projected, _) = project_prompt_runtime_projections(
            &body,
            &[QueueRowProjection {
                identity: None,
                text: LEAF.to_string(),
                marker: agent_doc_document::queue_projection::QueueLifecycleMarker::Running,
                owner: None,
                blockers: Vec::new(),
            }],
        )
        .unwrap()
        .expect("the running leaf receives a marker");
        assert_eq!(projected, format!("- ### {PARENT}\n  - 🚧 {LEAF}\n"));
    }

    /// Lifecycle markers project onto executable leaves only; a stale marker on
    /// the context parent and an unrelated sibling marker are retired.
    #[test]
    fn lifecycle_projection_marks_only_the_selected_leaf() {
        let body = concat!(
            "- 📥 Sync PR and Jira state into this document.\n",
            "  - 🚧 [#subagent:pmsync#1] So this is the first subtask.\n",
            "  - 🟡 [#subagent:pmsync#1] This is the second subtask.\n",
        );
        let head = prompts(&parse(body).unwrap())[0].text.clone();
        let (projected, _) = project_prompt_runtime_projections(
            body,
            &[QueueRowProjection {
                identity: None,
                text: head,
                marker: agent_doc_document::queue_projection::QueueLifecycleMarker::Running,
                owner: None,
                blockers: Vec::new(),
            }],
        )
        .unwrap()
        .expect("projection changed the row");
        assert_eq!(
            projected,
            concat!(
                "- ### Sync PR and Jira state into this document.\n",
                "  - 🚧 So this is the first subtask.\n",
                "  - This is the second subtask.\n",
            )
        );
    }

    /// A bare `📥` on a sub-prompt child is the same legacy projection as an
    /// owner-stamped one. The parent keeps the head's marker (`#nestedsubprompts`).
    #[test]
    fn a_leaf_pending_marker_is_kept_while_the_parent_marker_is_retired() {
        let body = concat!(
            "- 📥 https://example.test/pull/164\n",
            "  - 📥 https://example.test/pull/164 #review\n",
        );
        let head = prompts(&parse(body).unwrap())[0].text.clone();
        let (projected, _) = project_prompt_runtime_projections(
            body,
            &[QueueRowProjection {
                identity: None,
                text: head,
                marker: agent_doc_document::queue_projection::QueueLifecycleMarker::Pending,
                owner: None,
                blockers: Vec::new(),
            }],
        )
        .unwrap()
        .expect("the parent marker is retired");
        assert_eq!(
            projected,
            concat!(
                "- ### https://example.test/pull/164\n",
                "  - 📥 https://example.test/pull/164 #review\n",
            )
        );
    }

    /// `#queuenest`: a group label is never a lifecycle owner, so neither
    /// pending nor a stale claimed/running target paints it. Its leaves keep
    /// their own markers.
    #[test]
    fn a_group_label_is_not_painted_pending() {
        let body = concat!(
            "- 📥 https://example.test/pull/717\n",
            "  - 📥 #rebase\n",
            "  - ☑️ [#subagent:fix#1] #fix-ci\n",
        );
        let entries = parse(body).unwrap();
        assert!(entry_is_group_parent(&entries, 0));
        let targets = entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| match entry {
                QueueEntry::Prompt(prompt) => Some(QueueRowProjection {
                    identity: None,
                    text: prompt.text.clone(),
                    marker: if index == 0 || index == 1 {
                        agent_doc_document::queue_projection::QueueLifecycleMarker::Pending
                    } else {
                        agent_doc_document::queue_projection::QueueLifecycleMarker::Reported
                    },
                    owner: (index == 2).then(|| {
                        agent_doc_document::queue_projection::QueueOwnerProjection {
                            owner: "subagent:fix".to_string(),
                            generation: 1,
                        }
                    }),
                    blockers: Vec::new(),
                }),
                _ => None,
            })
            .collect::<Vec<_>>();
        let (projected, _) = project_prompt_runtime_projections(body, &targets)
            .unwrap()
            .expect("the label loses its pending marker");
        assert_eq!(
            projected,
            concat!(
                "- ### https://example.test/pull/717\n",
                "  - 📥 #rebase\n",
                "  - ☑️ [#subagent:fix#1] #fix-ci\n",
            )
        );

        let mut claimed = targets;
        claimed[0].marker = agent_doc_document::queue_projection::QueueLifecycleMarker::Running;
        claimed[0].owner = Some(agent_doc_document::queue_projection::QueueOwnerProjection {
            owner: "subagent:label".to_string(),
            generation: 1,
        });
        let (projected, _) = project_prompt_runtime_projections(body, &claimed)
            .unwrap()
            .expect("a stale parent claim is derived away");
        assert_eq!(
            projected,
            concat!(
                "- ### https://example.test/pull/717\n",
                "  - 📥 #rebase\n",
                "  - ☑️ [#subagent:fix#1] #fix-ci\n",
            )
        );
    }

    /// A blank subitem between or after children is a comment leaf
    /// (`#blanksubitem`): it keeps its bytes and is never an executable leaf.
    #[test]
    fn nested_placeholders_never_become_executable_leaves() {
        let middle = "- parent\n  - one\n  - \n  - two\n";
        let entries = parse(middle).unwrap();
        assert_eq!(entries.len(), 4, "{entries:?}");
        assert_eq!(entries[2], QueueEntry::Freeform("  - ".to_string()));
        assert_eq!(render(&entries), middle);
        assert_eq!(
            prompts(&entries)
                .iter()
                .map(|p| p.text.as_str())
                .collect::<Vec<_>>(),
            vec!["one", "two"]
        );

        let trailing = parse("- parent\n  - one\n  -\n").unwrap();
        assert_eq!(prompts(&trailing).len(), 1);
        assert_eq!(prompts(&trailing)[0].text, "one");
        assert_eq!(render(&trailing), "- parent\n  - one\n  -\n");
    }

    /// sdk-dev.md gained `      - ` directly under a `%%` comment while a
    /// sibling claim was painted. The placeholder used to be no entry, so a
    /// span-only projection wrote it back under the neighboring row. It is a
    /// blank subitem now (`#blanksubitem`): its own comment-leaf span, so
    /// projection keeps it exactly where the operator put it and a second
    /// pass is a no-op.
    #[test]
    fn runtime_projection_keeps_nested_blank_subitem_in_place() {
        use agent_doc_document::queue_projection::{QueueLifecycleMarker, QueueOwnerProjection};

        let body = concat!(
            "- ### https://github.com/haiven-dev/haiven-sdk/pull/293\n",
            "  - %% fix(promotion): skip a source target that has no sdk-dev %%\n",
            "      - \n",
            "  - real child\n",
        );
        assert_eq!(
            project_prompt_runtime_projections(body, &[]).unwrap(),
            None,
            "a blank subitem is not a gap to clean up"
        );

        let fenced = concat!("- keep the fence\n", "```\n", "      - \n", "```\n",);
        assert_eq!(
            project_prompt_runtime_projections(fenced, &[]).unwrap(),
            None,
            "a placeholder inside a fenced payload is payload, not a queue gap"
        );

        let targets = [QueueRowProjection {
            identity: None,
            text: "real child".to_string(),
            marker: QueueLifecycleMarker::Running,
            owner: Some(QueueOwnerProjection {
                owner: "subagent:public-nosdkdev-pr".to_string(),
                generation: 1,
            }),
            blockers: Vec::new(),
        }];
        let (painted, _) = project_prompt_runtime_projections(body, &targets)
            .unwrap()
            .expect("claim paint");
        assert_eq!(
            painted,
            concat!(
                "- ### https://github.com/haiven-dev/haiven-sdk/pull/293\n",
                "  - %% fix(promotion): skip a source target that has no sdk-dev %%\n",
                "      - \n",
                "  - 🚧 [#subagent:public-nosdkdev-pr#1] real child\n",
            ),
            "painting a sibling must keep the blank subitem where it was"
        );
        assert_eq!(
            project_prompt_runtime_projections(&painted, &targets).unwrap(),
            None,
            "projection is idempotent"
        );

        let empty = vec![QueueEntry::Prompt(QueuePrompt {
            note: None,
            text: String::new(),
            multiline: false,
            indent: 6,
            ordered_marker: None,
        })];
        assert_eq!(render(&empty), "");
    }

    #[test]
    fn nested_list_comments_are_preserved_but_not_runnable() {
        let body = concat!(
            "- parent epic\n",
            "  - [//]: # (markdown note)\n",
            "  - %%should this run?%%\n",
            "  - child task with %%inline note%%\n",
            "  - [//]: # (note) plus runnable work\n"
        );
        let entries = parse(body).unwrap();
        let prompts: Vec<&str> = entries
            .iter()
            .filter_map(|entry| match entry {
                QueueEntry::Prompt(prompt) => Some(prompt.text.as_str()),
                _ => None,
            })
            .collect();

        assert_eq!(
            prompts,
            vec![
                "parent epic",
                "child task with %%inline note%%",
                "[//]: # (note) plus runnable work"
            ]
        );
        assert_eq!(render(&entries), body);
    }

    #[test]
    fn multiline_list_comment_body_is_preserved_but_not_runnable() {
        let body = concat!(
            "- completed item\n",
            "  - %%\n",
            "    ### Re: completed item\n",
            "\n",
            "    - response bullet, not queue work\n",
            "    %%\n",
            "- next task\n",
        );
        let entries = parse(body).unwrap();
        let prompts = entries
            .iter()
            .filter_map(|entry| match entry {
                QueueEntry::Prompt(prompt) => Some(prompt.text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();

        assert_eq!(prompts, vec!["completed item", "next task"]);
        assert_eq!(render(&entries), body);
    }

    #[test]
    fn response_summary_and_selected_choice_are_structured_context_not_task_lineage() {
        let body = concat!(
            "- ~~do [#answered]~~ — auto-struck: response: [#r-0123456789ab]\n",
            "  - **Response [#r-0123456789ab]:** Deployment is blocked. Which target?\n",
            "    - **Choices:**\n",
            "      - **staging**: Deploy to staging.\n",
            "        - Use staging and run the smoke test.\n",
            "      - **production**: Deploy to production.\n",
        );
        let entries = parse(body).unwrap();
        let executable = executable_prompt_indexes(&entries);
        assert_eq!(executable.len(), 1, "{entries:#?}");
        assert_eq!(
            prompts(&entries)
                .iter()
                .map(|prompt| prompt.text.as_str())
                .collect::<Vec<_>>(),
            vec!["Use staging and run the smoke test."]
        );
        let submitted = submitted_prompt_at(&entries, executable[0]).unwrap();
        assert!(submitted.starts_with("#answered: Use staging and run the smoke test."));
        assert!(!submitted.contains("Deployment is blocked"), "{submitted}");
        assert!(!submitted.contains("**staging**"), "{submitted}");
        assert!(!submitted.contains("**production**"), "{submitted}");

        let packet = prompt_context_packet_at(&entries, executable[0]).unwrap();
        assert_eq!(packet.origin.item_id.as_deref(), Some("answered"));
        assert_eq!(
            packet.response.as_ref().unwrap().response_id.as_deref(),
            Some("[#r-0123456789ab]")
        );
        assert_eq!(
            packet.selection.as_ref().unwrap().label.as_deref(),
            Some("staging")
        );
        assert_eq!(
            packet.decision_evidence,
            ["Use staging and run the smoke test."]
        );
        assert_eq!(
            packet.producer.kind,
            agent_doc_prompt_context::lineage::PromptProducerKind::Operator
        );
        let serialized = submitted_prompt_with_context_at(&entries, executable[0]).unwrap();
        assert_eq!(
            serialized
                .matches(agent_doc_prompt_context::lineage::PROMPT_CONTEXT_OPEN)
                .count(),
            1
        );
        assert!(!serialized.contains("production"), "{serialized}");
    }

    #[test]
    fn recommendation_row_is_context_and_its_mark_stays_out_of_the_selection() {
        let body = concat!(
            "- ~~do [#answered]~~ — auto-struck: response: [#r-0123456789ab]\n",
            "  - **Response [#r-0123456789ab]:** Deployment is blocked. Which target?\n",
            "    - **Timestamp:** 2026-11-05T19:58:00-05:00\n",
            "    - **Summary:** Deployment is blocked. Which target?\n",
            "    - **Recommendation:** **staging** — Production is frozen: **no**: exceptions.\n",
            "      - Why not production?\n",
            "    - **Choices:**\n",
            "      - **staging**: Deploy to staging. — **Recommended**\n",
            "        - Use staging and run the smoke test.\n",
            "      - **production**: Deploy to production.\n",
        );
        let entries = parse(body).unwrap();
        let executable = executable_prompt_indexes(&entries);
        assert_eq!(executable.len(), 2, "{entries:#?}");

        let reply = prompt_context_packet_at(&entries, executable[0]).unwrap();
        assert_eq!(reply.decision_evidence, ["Why not production?"]);
        assert!(
            reply.selection.is_none(),
            "a row under the reason picked nothing: {reply:#?}"
        );

        let pick = prompt_context_packet_at(&entries, executable[1]).unwrap();
        let selection = pick.selection.unwrap();
        assert_eq!(selection.label.as_deref(), Some("staging"));
        assert_eq!(selection.text, "Deploy to staging.");
    }

    #[test]
    fn context_row_is_context_and_never_reads_as_a_choice() {
        let body = concat!(
            "- ~~do [#answered]~~ — auto-struck: response: [#r-0123456789ab]\n",
            "  - **Response [#r-0123456789ab]:** Which pull request?\n",
            "    - **Timestamp:** 2026-11-05T19:58:00-05:00\n",
            "    - **Summary:** Which pull request?\n",
            "    - **Context:** #1 converts the sources. Only one lands as **is**: they conflict.\n",
            "      - What does #1 convert?\n",
            "    - **Choices:**\n",
            "      - **Use #4**: Keep the sync.\n",
            "        - Use #4.\n",
        );
        let entries = parse(body).unwrap();
        let executable = executable_prompt_indexes(&entries);
        assert_eq!(executable.len(), 2, "{entries:#?}");

        let reply = prompt_context_packet_at(&entries, executable[0]).unwrap();
        assert_eq!(reply.decision_evidence, ["What does #1 convert?"]);
        assert!(
            reply.selection.is_none(),
            "a row under the context picked nothing: {reply:#?}"
        );

        let pick = prompt_context_packet_at(&entries, executable[1]).unwrap();
        assert_eq!(pick.selection.unwrap().label.as_deref(), Some("Use #4"));
    }

    #[test]
    fn response_summary_without_operator_children_is_not_runnable() {
        let body = concat!(
            "- ~~do [#answered]~~ — auto-struck: response: [#r-0123456789ab]\n",
            "  - **Response [#r-0123456789ab]:** Completed and verified.\n",
            "- next task\n",
        );
        let entries = parse(body).unwrap();
        assert_eq!(
            prompts(&entries)
                .iter()
                .map(|prompt| prompt.text.as_str())
                .collect::<Vec<_>>(),
            vec!["next task"],
            "{entries:#?}"
        );
        assert!(matches!(entries[0], QueueEntry::Completed(_)));
        assert!(render(&entries).contains("**Response [#r-0123456789ab]:**"));

        let projected = set_prompt_runtime_projections(
            &entries,
            &[QueueRowProjection {
                identity: None,
                text: "next task".to_string(),
                marker: agent_doc_document::queue_projection::QueueLifecycleMarker::Running,
                owner: None,
                blockers: Vec::new(),
            }],
        )
        .expect("the next task receives its running marker");
        assert!(
            matches!(projected[0], QueueEntry::Completed(_)),
            "generated response metadata must not reopen its completed parent: {projected:#?}"
        );
    }

    #[test]
    fn generated_next_action_is_inert_but_its_operator_child_executes_with_context() {
        let body = concat!(
            "- ~~do [#answered]~~ — auto-struck: response: [#r-0123456789ab]\n",
            "  - **Response [#r-0123456789ab]:** One verification remains.\n",
            "    - **Next actions:**\n",
            "      - **Action:** Open the preview.\n",
            "        - I opened it; verify the screenshot now.\n",
        );
        let entries = parse(body).unwrap();
        let executable = executable_prompt_indexes(&entries);
        assert_eq!(executable.len(), 1, "{entries:#?}");
        let submitted = submitted_prompt_at(&entries, executable[0]).unwrap();
        assert!(submitted.starts_with("#answered: I opened it; verify the screenshot now."));
        assert!(
            !submitted.contains("One verification remains"),
            "{submitted}"
        );
        assert!(!submitted.contains("**Action:**"), "{submitted}");
        let packet = prompt_context_packet_at(&entries, executable[0]).unwrap();
        assert_eq!(
            packet.selection.unwrap().kind,
            agent_doc_prompt_context::lineage::PromptSelectionKind::Action
        );
    }

    /// `#blockerfront`: the blocker leads the row, and the response tree does
    /// not turn that row into a group label. A real prompt under the same
    /// metadata still does.
    #[test]
    fn blocker_response_keeps_the_row_a_live_head() {
        let body = concat!(
            "- ⛔ [#subagent:sdk#1] finish sdk\n",
            "  - **Response [#r-0123456789ab]**\n",
            "    - **Blocker:** Attempt stopped on the session limit of claude.\n",
            "    - **Timestamp:** 2026-11-10T20:53:49.000Z\n",
            "    - **Summary:** Recorded as blocked by quota, not lost.\n",
            "    - **State:** Blocked by quota.\n",
            "    - **Guidance:** Resume the same worker.\n",
            "    - **Next actions:**\n",
            "      - **Action:** Resume with queue start.\n",
            "- finish dev\n",
        );
        let entries = parse(body).unwrap();
        assert!(
            !entry_is_group_parent(&entries, 0),
            "response metadata must not make the blocked row a group: {entries:#?}"
        );
        assert_eq!(
            prompts(&entries)
                .iter()
                .map(|prompt| prompt.text.as_str())
                .collect::<Vec<_>>(),
            vec!["⛔ [#subagent:sdk#1] finish sdk", "finish dev",]
        );

        let resumed = concat!(
            "- 🚧 [#subagent:sdk#1] finish sdk\n",
            "  - **Response [#r-0123456789ab]**\n",
            "    - **Blocker:** Attempt stopped on the session limit.\n",
            "    - **Next actions:**\n",
            "      - **Action:** Resume with queue start.\n",
            "- finish dev\n",
        );
        let resumed_entries = parse(resumed).unwrap();
        assert!(
            !entry_is_group_parent(&resumed_entries, 0),
            "the blocker response keeps the row claimable after ⛔ clears"
        );
        assert_eq!(
            prompts(&resumed_entries)
                .iter()
                .map(|prompt| prompt.text.as_str())
                .collect::<Vec<_>>(),
            vec!["🚧 [#subagent:sdk#1] finish sdk", "finish dev"]
        );

        let with_child = concat!(
            "- finish sdk\n",
            "  - **Response [#r-0123456789ab]**\n",
            "    - **Blocker:** Attempt stopped on the session limit.\n",
            "    - **Next actions:**\n",
            "      - **Action:** Resume.\n",
            "  - operator follow-up\n",
        );
        let nested = parse(with_child).unwrap();
        assert!(
            entry_is_group_parent(&nested, 0),
            "a real prompt under the blocker response is still nested work"
        );
        assert_eq!(
            prompts(&nested)
                .iter()
                .map(|prompt| prompt.text.as_str())
                .collect::<Vec<_>>(),
            vec!["operator follow-up"]
        );

        let choices = concat!(
            "- 🚧 [#subagent:publisher#1] publish release\n",
            "  - **Response [#r-0123456789ab]:** Which target?\n",
            "    - **Choices:**\n",
            "      - **staging**: Publish to staging.\n",
        );
        let gated = parse(choices).unwrap();
        assert!(
            entry_is_group_parent(&gated, 0),
            "choice metadata still nests a row that is not blocked"
        );
        assert!(
            prompts(&gated).is_empty(),
            "an operator choice origin stays inert: {gated:#?}"
        );
    }

    #[test]
    fn projected_subagent_attempt_carries_owner_and_generation_without_inventing_worker() {
        let entries = parse("- ☑️ [#subagent:sdk#4] fix sdk demo\n").unwrap();
        let packet = prompt_context_packet_at(&entries, 0).unwrap();
        assert_eq!(packet.origin.item_id, None);
        assert_eq!(packet.origin.item_text, "fix sdk demo");
        assert_eq!(packet.producer.identity.as_deref(), Some("subagent:sdk"));
        assert_eq!(packet.claim.as_ref().unwrap().generation, Some(4));
        assert_eq!(packet.claim.as_ref().unwrap().worker, None);
    }

    #[test]
    fn operator_child_uses_same_bounded_packet_for_sequential_and_subagent_dispatch() {
        let body = concat!(
            "- original queue item\n",
            "  - **Response [#r-0123456789ab]:** Generation 7 from worker:alpha needs a decision.\n",
            "    - **Choices:**\n",
            "      - **staging**: Deploy to staging.\n",
            "        - Use staging and run the smoke test.\n",
            "      - **production**: Deploy to production.\n",
            "        - Unrelated production instruction.\n",
        );
        let entries = parse(body).unwrap();
        let leaf = executable_prompt_indexes(&entries)[0];
        let sequential = submitted_prompt_at(&entries, leaf).unwrap();
        let document = format!("<!-- agent:run id=main subagents -->\n{body}<!-- /agent:run -->\n");
        let subagent = crate::queue_response::submitted_prompts_for_heads(
            &document,
            &["Use staging and run the smoke test.".to_string()],
        )
        .pop()
        .unwrap();

        assert_eq!(sequential, subagent);
        assert!(subagent.contains("original queue item"), "{subagent}");
        assert!(
            !subagent.contains("Generation 7 from worker:alpha"),
            "{subagent}"
        );
        assert!(!subagent.contains("**staging**"), "{subagent}");
        assert!(!subagent.contains("**production**"), "{subagent}");
        assert!(!subagent.contains("Unrelated production"), "{subagent}");
    }

    #[test]
    fn comment_parent_is_context_for_its_executable_child() {
        for (body, lineage, tree_comment) in [
            (
                "- %%release context%%\n  - deploy staging\n",
                "%%release context%%: deploy staging",
                "- %%release context%%\n>   - deploy staging",
            ),
            (
                "- %%\n  release context\n  %%\n  - deploy staging\n",
                "%% release context %%: deploy staging",
                "- %%\n  release context\n  %%\n>   - deploy staging",
            ),
        ] {
            let entries = parse(body).unwrap();
            let executable = executable_prompt_indexes(&entries);

            assert_eq!(executable.len(), 1, "only the child is executable");
            let submitted = submitted_prompt_at(&entries, executable[0]).unwrap();
            assert!(
                submitted.contains(lineage),
                "the inert parent must remain inherited task context: {submitted}"
            );
            assert!(
                submitted.contains(tree_comment),
                "the submitted prompt tree must retain the comment and selected child: {submitted}"
            );
            assert_eq!(render(&entries), body);
        }
    }

    #[test]
    fn comment_between_prompt_parent_and_child_preserves_both_context_layers() {
        let body = concat!(
            "- release work\n",
            "  - %%deployment context%%\n",
            "    - deploy staging\n",
        );
        let entries = parse(body).unwrap();
        let executable = executable_prompt_indexes(&entries);

        assert_eq!(executable.len(), 1, "only the deepest child executes");
        let submitted = submitted_prompt_at(&entries, executable[0]).unwrap();
        assert!(
            submitted.starts_with("release work: %%deployment context%%: deploy staging"),
            "{submitted}"
        );
        assert!(submitted.contains("- release work"), "{submitted}");
        assert!(
            submitted.contains("  - %%deployment context%%"),
            "{submitted}"
        );
        assert!(submitted.contains(">     - deploy staging"), "{submitted}");
        assert_eq!(render(&entries), body);
    }

    /// `#commentleaf`: `  - %% %%` under a pull request is a comment leaf.
    /// `#blanksubitem`: so is a blank subitem (`  - `, and `  -` once an
    /// editor strips the trailing space). The parent keeps that leaf, is not
    /// claimable, and a seen/pending projection must not squash it to
    /// `- 👀 <url>`.
    #[test]
    fn parent_with_only_empty_obsidian_comment_leaf_is_not_claimed() {
        use agent_doc_document::queue_projection::QueueLifecycleMarker;
        for leaf in [
            "  - %% %%\n",
            "  - %%%%\n",
            "  - %%   %%\n",
            "  - \n",
            "  -\n",
            "    - \n",
        ] {
            let body = format!("- https://github.com/haiven-dev/haiven-sdk/pull/424\n{leaf}");
            let entries = parse(&body).unwrap();
            assert!(
                prompts(&entries).is_empty(),
                "a comment leaf must not leave a claimable parent: {body}"
            );
            assert!(executable_prompt_indexes(&entries).is_empty());
            assert!(entry_has_only_comment_children(&entries, 0), "{body}");
            assert!(entry_is_comment_only_pull_request(&entries, 0), "{body}");
            assert!(
                !entry_is_group_parent(&entries, 0),
                "a comment leaf is not a context group to settle: {body}"
            );
            assert_eq!(render(&entries), body);
            assert!(
                super::render(&entries).contains(leaf),
                "document render dropped the comment leaf:\n{}",
                super::render(&entries)
            );
            assert_eq!(
                strip_unspanned_empty_list_placeholders(&body).unwrap(),
                body
            );

            let targets = entries
                .iter()
                .filter_map(|entry| match entry {
                    QueueEntry::Prompt(prompt) => Some(QueueRowProjection {
                        identity: None,
                        text: prompt.text.clone(),
                        marker: QueueLifecycleMarker::Seen,
                        owner: None,
                        blockers: Vec::new(),
                    }),
                    _ => None,
                })
                .collect::<Vec<_>>();
            match project_prompt_runtime_projections(&body, &targets).unwrap() {
                None => {}
                Some((projected, _)) => {
                    assert!(
                        projected.contains(leaf),
                        "seen projection squashed the comment leaf:\n{projected}"
                    );
                    assert!(!projected.contains('👀'), "{projected}");
                    assert!(!projected.contains("[#subagent:"), "{projected}");
                }
            }

            let seen = format!("- 👀 https://github.com/haiven-dev/haiven-sdk/pull/424\n{leaf}");
            let seen_entries = parse(&seen).unwrap();
            assert!(prompts(&seen_entries).is_empty(), "{seen}");
            let seen_targets = seen_entries
                .iter()
                .filter_map(|entry| match entry {
                    QueueEntry::Prompt(prompt) => Some(QueueRowProjection {
                        identity: None,
                        text: prompt.text.clone(),
                        marker: QueueLifecycleMarker::Seen,
                        owner: None,
                        blockers: Vec::new(),
                    }),
                    _ => None,
                })
                .collect::<Vec<_>>();
            let (projected, _) = project_prompt_runtime_projections(&seen, &seen_targets)
                .unwrap()
                .expect("a stale seen glyph on a comment-only parent clears");
            assert!(
                projected.contains(leaf),
                "clearing 👀 dropped the comment leaf:\n{projected}"
            );
            assert!(
                !projected.contains('👀'),
                "comment-only parent stayed claimed:\n{projected}"
            );
        }

        for leaf in ["  - %% %%\n", "  - \n", "  -\n"] {
            let plain = format!("- parent task\n{leaf}");
            let entries = parse(&plain).unwrap();
            assert!(prompts(&entries).is_empty(), "{plain}");
            assert!(entry_has_only_comment_children(&entries, 0), "{plain}");
            assert_eq!(render(&entries), plain);

            let with_work =
                format!("- https://github.com/haiven-dev/haiven-sdk/pull/424\n{leaf}  - #review\n");
            let entries = parse(&with_work).unwrap();
            assert_eq!(
                prompts(&entries)
                    .iter()
                    .map(|prompt| prompt.text.as_str())
                    .collect::<Vec<_>>(),
                vec!["#review"],
                "a real prompt child stays executable and the comment leaf stays: {with_work}"
            );
            assert_eq!(render(&entries), with_work);
        }
    }

    /// `#blanksubitem`: a blank subitem under any nested queue row is kept
    /// where the operator put it, beside real children and response trees,
    /// and painting a sibling's claim neither moves nor drops it.
    #[test]
    fn blank_subitem_under_nested_row_keeps_its_place() {
        use agent_doc_document::queue_projection::{QueueLifecycleMarker, QueueOwnerProjection};

        let body = concat!(
            "- https://github.com/haiven-dev/haiven-frontend/pull/1043\n",
            "  - %% feat(studio): show SDK handcoding guides %% <!-- agent-doc:pr-title -->\n",
            "  - %% review required %%\n",
            "  - \n",
            "- ### parent task\n",
            "  - real child\n",
            "    - \n",
            "  - second child\n",
        );
        let entries = parse(body).unwrap();
        // The `### ` heading is runtime projection, not parsed prompt text.
        assert_eq!(
            render(&entries),
            body.replace("- ### parent task\n", "- parent task\n")
        );
        assert_eq!(strip_unspanned_empty_list_placeholders(body).unwrap(), body);
        assert_eq!(
            project_prompt_runtime_projections(body, &[]).unwrap(),
            None,
            "an unchanged queue with blank subitems needs no projection"
        );
        let targets = [QueueRowProjection {
            identity: None,
            text: "second child".to_string(),
            marker: QueueLifecycleMarker::Running,
            owner: Some(QueueOwnerProjection {
                owner: "subagent:blank".to_string(),
                generation: 1,
            }),
            blockers: Vec::new(),
        }];
        let (painted, _) = project_prompt_runtime_projections(body, &targets)
            .unwrap()
            .expect("claim paint");
        assert_eq!(
            painted,
            body.replace(
                "  - second child\n",
                "  - 🚧 [#subagent:blank#1] second child\n"
            ),
            "painting a sibling must keep every blank subitem in place"
        );

        // A top-level empty marker is still an editor placeholder.
        let trailing = "- one\n- \n";
        assert_eq!(render(&parse(trailing).unwrap()), "- one\n");
        assert_eq!(
            strip_unspanned_empty_list_placeholders(trailing).unwrap(),
            "- one\n"
        );
    }

    #[test]
    fn parent_with_only_comment_children_is_not_claimable() {
        for body in [
            "- parent task\n  - %%one note%%\n",
            concat!(
                "- parent task\n",
                "  - %%one note%%\n",
                "  - [//]: # (another note)\n"
            ),
        ] {
            let entries = parse(body).unwrap();
            assert!(
                prompts(&entries).is_empty(),
                "comment-only children must not leave a claimable parent: {body}"
            );
            assert!(entry_has_only_comment_children(&entries, 0));
            assert!(
                !entry_is_group_parent(&entries, 0),
                "comment-only notes are not a context group to settle"
            );
            assert_eq!(render(&entries), body);
            assert!(
                entry_has_nested_list_comment(&entries, 0),
                "the row still exposes its unresolved annotation to heuristic consumers"
            );
        }
    }

    /// A pull-request title comment stays a comment after claim projection,
    /// a strike, a delete glyph, a trailing id, or a mark placed inside
    /// `%% %%`. None of those copies is a prompt. A real sibling prompt still is.
    #[test]
    fn pull_request_title_comment_is_not_claimable() {
        let mark = "<!-- agent-doc:pr-title -->";
        let title = "feat: add widgets";
        let copies = format!(
            "  - %% {title} %% {mark}\n  - 📥 %% {title} %% {mark}\n  - 📥 %% {title} %% {mark} [#q-0123456789ab]\n  - ~~%% {title} %% {mark}~~\n  - ~~🗑️ %% {title} %% {mark}~~\n  - %% {title} {mark} %%\n"
        );
        let body = format!("- https://github.com/acme/widgets/pull/12\n{copies}  - #review\n");
        let entries = parse(&body).unwrap();
        assert_eq!(
            prompts(&entries)
                .iter()
                .map(|prompt| prompt.text.as_str())
                .collect::<Vec<_>>(),
            vec!["#review"]
        );
        assert_eq!(render(&entries), body);

        let only = format!("- https://github.com/acme/widgets/pull/12\n{copies}");
        let entries = parse(&only).unwrap();
        assert!(
            prompts(&entries).is_empty(),
            "title comments must not be claimable: {only}"
        );
        assert!(entry_has_only_comment_children(&entries, 0), "{only}");
        assert_eq!(render(&entries), only);
    }

    /// A projected `%% %%` note, a title whose id sits before the mark, a
    /// nested heading, and a parent URL pasted in front of the title are
    /// comments. None is a head, and a lifecycle glyph on one owes no Stop
    /// closeout (`#prtitleinert`).
    #[test]
    fn projected_title_note_is_not_a_queue_head() {
        let mark = "<!-- agent-doc:pr-title -->";
        let title = "Draft: Add the widget";
        let notes = [
            format!("📥 %% {title} %%"),
            format!("~~🗑️ %% {title} %%~~"),
            format!("%% {title} %% [#q-0123456789ab] {mark}"),
            format!("### %% {title} %% {mark}"),
            format!(
                "https://gitlab.example/group/project/-/merge_requests/7 [#q-aaaaaaaaaaaa]: %% {title} %% {mark}"
            ),
            format!("📥 %% {title} %% {mark} [#q-bbbbbbbbbbbb]"),
        ];
        let mut body = String::new();
        for note in &notes {
            body.push_str("- ");
            body.push_str(note);
            body.push('\n');
        }
        body.push_str("- real work\n");
        let entries = parse(&body).unwrap();
        assert_eq!(
            prompts(&entries)
                .iter()
                .map(|prompt| prompt.text.as_str())
                .collect::<Vec<_>>(),
            vec!["real work"],
            "{body}"
        );
        assert!(executable_prompt_indexes(&entries).len() == 1);

        let doc = format!("<!-- agent:run id=\"main\" subagents -->\n{body}<!-- /agent:run -->\n");
        let debts = crate::transient_closeout::live_transient_debts(&doc).unwrap();
        assert!(
            debts
                .iter()
                .all(|debt| !debt.row.contains(mark) && !debt.row.contains(title)),
            "{debts:?}"
        );

        let parent = "https://gitlab.example/group/project/-/merge_requests/7";
        let claim_row = format!("📥 %% {title} %% {mark}");
        let claim = nested_claim(parent, &claim_row);
        let queue = format!("- {parent}\n  - %% feature/widget %%\n");
        assert_eq!(
            restore_missing_nested_claim_row(&queue, &claim).unwrap(),
            None,
            "a deleted title claim must not come back"
        );
    }

    /// An older binary claimed a title comment, wrote a
    /// response tree under it, and synthesized `Complete the remaining work for
    /// the parent item.` for the "open" parent. That follow-up names no work:
    /// it is never executable and owes no closeout transition. The same
    /// sentence under a real prompt is still work.
    #[test]
    fn binary_follow_up_under_a_title_comment_is_not_work() {
        let mark = "<!-- agent-doc:pr-title -->";
        let title = "fix(queue): keep a struck pull-request title comment inert";
        let body = format!(
            "- ### https://github.com/acme/widgets/pull/12\n  - %% {title} %% {mark} [#q-e9f63241280f]\n    - **Response [#r-efb879f11139]**\n      - **Summary:** No edit was made.\n      - **State:** Complete.\n    - 📥 Complete the remaining work for the parent item.\n  - ☑️ [#subagent:t#2] %% {title} %% {mark} [#q-fb664ef05c28]\n    - 👀 Reconcile the reported work, then complete the parent item. [#q-111122223333]\n  - %% fix/x %%\n  - %% open %%\n  - #review\n- parent task\n  - 📥 Complete the remaining work for the parent item.\n"
        );
        let entries = parse(&body).unwrap();
        assert_eq!(
            prompts(&entries)
                .iter()
                .map(|prompt| prompt.text.as_str())
                .collect::<Vec<_>>(),
            vec![
                "#review",
                "📥 Complete the remaining work for the parent item."
            ],
            "{body}"
        );
        let debris = entries
            .iter()
            .enumerate()
            .filter(|(idx, _)| is_title_comment_debris(&entries, *idx))
            .count();
        assert_eq!(debris, 2, "{body}");

        let doc = format!("<!-- agent:run id=\"main\" subagents -->\n{body}<!-- /agent:run -->\n");
        let debts = crate::transient_closeout::live_transient_debts(&doc).unwrap();
        assert!(
            debts
                .iter()
                .all(|debt| !debt.row.contains("Reconcile the reported work")
                    && !debt.row.contains("pr-title")),
            "{:?}",
            debts
                .iter()
                .map(|debt| debt.row.clone())
                .collect::<Vec<_>>()
        );
        assert!(
            debts
                .iter()
                .any(|debt| debt.row.contains("Complete the remaining work")),
            "the follow-up under a real prompt still owes its transition: {:?}",
            debts
                .iter()
                .map(|debt| debt.row.clone())
                .collect::<Vec<_>>()
        );
    }

    /// `#commentonlyoutbox`: the live sdk-dev row
    /// `- 📥 https://github.com/haiven-dev/haiven-sdk-unity/pull/8` has only a
    /// comment child. It must not be claimable, and a pending projection must
    /// not keep or add the outbox marker. A childless row and a real prompt
    /// child stay in the outbox.
    #[test]
    fn comment_only_children_drop_the_pending_outbox() {
        use agent_doc_document::queue_projection::QueueLifecycleMarker;
        let body = concat!(
            "- 📥 https://github.com/haiven-dev/haiven-sdk-unity/pull/8\n",
            "  - %% docs: add a release-quality README %%\n",
            "- 📥 parent task\n",
            "  - %%one note%%\n",
            "- still work\n",
            "- 📥 https://github.com/haiven-dev/haiven-sdk-unity/pull/9\n",
            "  - %% fix: remove private repository paths %%\n",
            "  - #review\n",
        );
        let entries = parse(body).unwrap();
        assert!(entry_has_only_comment_children(&entries, 0));
        assert!(entry_is_comment_only_pull_request(&entries, 0));
        assert!(entry_has_only_comment_children(&entries, 2));
        let claimable = prompts(&entries)
            .iter()
            .map(|prompt| {
                agent_doc_document::queue_projection::strip_in_progress_marker(prompt.text.trim())
            })
            .collect::<Vec<_>>();
        assert_eq!(
            claimable,
            vec!["still work".to_string(), "#review".to_string(),],
            "comment-only rows are not claimable: {claimable:?}"
        );

        let targets = entries
            .iter()
            .filter_map(|entry| match entry {
                QueueEntry::Prompt(prompt) => Some(QueueRowProjection {
                    identity: None,
                    text: prompt.text.clone(),
                    marker: QueueLifecycleMarker::Pending,
                    owner: None,
                    blockers: Vec::new(),
                }),
                _ => None,
            })
            .collect::<Vec<_>>();
        let projected = project_prompt_runtime_projections(body, &targets)
            .unwrap()
            .expect("the claimable rows gain an outbox and the comment-only rows lose one")
            .0;
        assert!(
            !projected.contains("📥 https://github.com/haiven-dev/haiven-sdk-unity/pull/8"),
            "pull/8 has only a comment child, so it has no outbox:\n{projected}"
        );
        assert!(
            !projected.contains("📥 parent task"),
            "a non-url row with only comment children has no outbox:\n{projected}"
        );
        assert!(
            projected.contains("- https://github.com/haiven-dev/haiven-sdk-unity/pull/8\n"),
            "{projected}"
        );
        assert!(projected.contains("- parent task\n"), "{projected}");
        assert!(
            projected.contains("- 📥 still work\n"),
            "a childless row stays in the outbox:\n{projected}"
        );
        assert!(
            projected.contains("  - 📥 #review\n"),
            "a real prompt child stays in the outbox:\n{projected}"
        );
        assert!(
            !projected.contains("📥 https://github.com/haiven-dev/haiven-sdk-unity/pull/9"),
            "the pull/9 parent is a group label, not an outbox row:\n{projected}"
        );
    }

    /// A `%% parked %%` child holds the parent out of the claimable heads, but
    /// claim projection still replaces a stale running glyph with `📥`.
    #[test]
    fn parked_parent_keeps_the_pending_marker() {
        use agent_doc_document::queue_projection::QueueLifecycleMarker;
        let body = "- 🚧 https://github.com/haiven-dev/haiven-cli/pull/7\n  - %% parked %%\n";
        let entries = parse(body).unwrap();
        assert!(prompts(&entries).is_empty());
        assert!(entry_has_nested_parked_comment(&entries, 0));
        assert!(entry_has_only_comment_children(&entries, 0));
        let targets = entries
            .iter()
            .filter_map(|entry| match entry {
                QueueEntry::Prompt(prompt) => Some(QueueRowProjection {
                    identity: None,
                    text: prompt.text.clone(),
                    marker: QueueLifecycleMarker::Pending,
                    owner: None,
                    blockers: Vec::new(),
                }),
                _ => None,
            })
            .collect::<Vec<_>>();
        let projected = project_prompt_runtime_projections(body, &targets)
            .unwrap()
            .expect("the stale running glyph clears to the pending marker")
            .0;
        assert!(
            projected.contains(
                "- 📥 https://github.com/haiven-dev/haiven-cli/pull/7\n  - %% parked %%\n"
            ),
            "{projected}"
        );
        assert!(!projected.contains('🚧'), "{projected}");
    }

    #[test]
    fn parked_comment_child_holds_parent_until_removed() {
        for body in [
            "- https://github.com/haiven-dev/haiven-docs/pull/39\n  - %% parked %%\n",
            "- https://github.com/haiven-dev/haiven-docs/pull/39\n  - 📥 %% parked %%\n",
            "- https://github.com/haiven-dev/haiven-docs/pull/39\n  - ~~%% parked %%~~\n",
            concat!(
                "- https://github.com/haiven-dev/haiven-docs/pull/39\n",
                "  - %%context only%%\n",
                "  - %%parked%%\n"
            ),
        ] {
            let entries = parse(body).unwrap();
            assert!(prompts(&entries).is_empty(), "parked parent ran: {body}");
            assert!(entry_has_nested_parked_comment(&entries, 0));
            assert_eq!(render(&entries), body);
        }

        let unparked = "- https://github.com/haiven-dev/haiven-docs/pull/39\n  - %% resumed %%\n";
        let entries = parse(unparked).unwrap();
        assert!(
            prompts(&entries).is_empty(),
            "another comment is still a note, not a prompt to process the pull request"
        );
        assert!(!entry_has_nested_parked_comment(&entries, 0));
        let released = "- https://github.com/haiven-dev/haiven-docs/pull/39\n";
        let entries = parse(released).unwrap();
        assert_eq!(
            prompts(&entries)
                .iter()
                .map(|prompt| prompt.text.as_str())
                .collect::<Vec<_>>(),
            vec!["https://github.com/haiven-dev/haiven-docs/pull/39"]
        );
    }

    /// `#prurlcommentnote`: notes under a pull-request URL are not work and
    /// not completion. The heading stays bare. A real prompt child is unchanged.
    #[test]
    fn comment_only_pull_request_url_stays_a_bare_heading() {
        let body = concat!(
            "- https://github.com/haiven-dev/haiven-api/pull/840\n",
            "  - %% fix(media): skip recording a scan attempt when the caller cancelled %%\n",
            "  - %% author: tmstorm %%\n",
            "  - %% feat(auth): let the mobile app finish SSO sign-in %%\n",
            "  - %% author: LovesWorking %%\n",
        );
        let entries = parse(body).unwrap();
        assert!(
            prompts(&entries).is_empty(),
            "comment notes must not make the pull request executable"
        );
        assert!(entry_is_comment_only_pull_request(&entries, 0));
        // The test-module `render` strips the navigation heading. The document
        // surface keeps `- ### <url>` and must not strike it or attach a queue id.
        let rendered = super::render(&entries);
        assert_eq!(
            rendered,
            concat!(
                "- ### https://github.com/haiven-dev/haiven-api/pull/840\n",
                "  - %% fix(media): skip recording a scan attempt when the caller cancelled %%\n",
                "  - %% author: tmstorm %%\n",
                "  - %% feat(auth): let the mobile app finish SSO sign-in %%\n",
                "  - %% author: LovesWorking %%\n",
            )
        );
        assert!(!rendered.contains("~~"), "{rendered}");
        assert!(!rendered.contains("[#q-"), "{rendered}");

        let gitlab = concat!(
            "- https://gitlab.example/group/project/-/merge_requests/7\n",
            "  - %% Draft: Add the widget %% <!-- agent-doc:pr-title -->\n",
            "  - %% feature/widget %%\n",
            "  - %% open %%\n",
        );
        let entries = parse(gitlab).unwrap();
        assert!(prompts(&entries).is_empty(), "{gitlab}");
        assert!(entry_is_comment_only_pull_request(&entries, 0), "{gitlab}");
        assert_eq!(render(&entries), gitlab);
        let childless = "- https://gitlab.example/group/project/-/merge_requests/8\n";
        let entries = parse(childless).unwrap();
        assert_eq!(
            prompts(&entries)
                .iter()
                .map(|prompt| prompt.text.as_str())
                .collect::<Vec<_>>(),
            vec!["https://gitlab.example/group/project/-/merge_requests/8"]
        );
        assert!(!entry_is_comment_only_pull_request(&entries, 0));

        let headed = concat!(
            "- ### https://github.com/haiven-dev/haiven-api/pull/840\n",
            "  - %% author: tmstorm %%\n",
            "  - [//]: # (markdown note)\n",
        );
        let headed_entries = parse(headed).unwrap();
        assert!(prompts(&headed_entries).is_empty());
        assert_eq!(super::render(&headed_entries), headed);

        let with_child = concat!(
            "- https://github.com/haiven-dev/haiven-api/pull/840\n",
            "  - %% author: tmstorm %%\n",
            "  - #review\n",
        );
        let with_child_entries = parse(with_child).unwrap();
        assert_eq!(
            prompts(&with_child_entries)
                .iter()
                .map(|prompt| prompt.text.as_str())
                .collect::<Vec<_>>(),
            vec!["#review"],
            "a real prompt child stays executable"
        );
        let with_child_rendered = super::render(&with_child_entries);
        assert!(
            with_child_rendered
                .starts_with("- ### https://github.com/haiven-dev/haiven-api/pull/840\n"),
            "{with_child_rendered}"
        );
        assert!(!with_child_rendered.contains("~~"), "{with_child_rendered}");
        assert!(
            with_child_rendered.contains("  - #review\n"),
            "{with_child_rendered}"
        );

        let bare = "- https://github.com/haiven-dev/haiven-api/pull/840\n";
        let bare_entries = parse(bare).unwrap();
        assert_eq!(
            prompts(&bare_entries)
                .iter()
                .map(|prompt| prompt.text.as_str())
                .collect::<Vec<_>>(),
            vec!["https://github.com/haiven-dev/haiven-api/pull/840"],
            "a pull-request url with no children remains work"
        );
    }

    /// The plan's hard constraint: render must be byte-preserving. `#queueatcreate`
    /// is the precedent — a round-trip once silently dropped an operator's list
    /// marker.
    #[test]
    fn nested_list_round_trips_byte_for_byte() {
        for body in [
            "- parent\n  - child\n",
            "- parent\n  - child\n    - grandchild\n- sibling\n",
            "- flat one\n- flat two\n",
            "- parent\n  - ~~struck child~~\n",
            "- a\n    - deeply indented child\n- b\n",
        ] {
            let rendered = render(&parse(body).unwrap());
            assert_eq!(
                rendered, body,
                "round-trip must preserve bytes for {body:?}"
            );
        }
    }

    #[test]
    fn ordered_nested_list_parses_and_round_trips_exact_markers() {
        let body = "- epic\n  01. do [#a]\n  2. do [#b]\n";
        let entries = parse(body).unwrap();
        let markers: Vec<Option<&str>> = entries
            .iter()
            .filter_map(|entry| match entry {
                QueueEntry::Prompt(prompt) => Some(prompt.ordered_marker.as_deref()),
                _ => None,
            })
            .collect();

        assert_eq!(markers, vec![None, Some("01."), Some("2.")]);
        assert_eq!(render(&entries), body);
    }

    #[test]
    fn ordered_leaf_siblings_compile_after_edges() {
        let entries = parse("- epic\n  1. do [#a]\n  2. do [#b]\n").unwrap();
        let deps = ordered_list_after_deps(&entries);

        assert!(!deps.contains_key("a"));
        assert_eq!(deps.get("b"), Some(&ids(&["a"])));
    }

    #[test]
    fn ordered_group_subtrees_bridge_leaf_frontiers_without_group_ids() {
        let entries = parse(
            "- epic\n\
             \x20 1. [#group-a] group a\n\
             \x20   - do [#a1]\n\
             \x20   - do [#a2]\n\
             \x20 2. [#group-b] group b\n\
             \x20   - do [#b1]\n\
             \x20   - do [#b2]\n",
        )
        .unwrap();
        let deps = ordered_list_after_deps(&entries);

        assert_eq!(deps.get("b1"), Some(&ids(&["a1", "a2"])));
        assert_eq!(deps.get("b2"), Some(&ids(&["a1", "a2"])));
        assert!(!deps.contains_key("group-a"));
        assert!(!deps.contains_key("group-b"));
        assert!(
            deps.values()
                .flatten()
                .all(|id| id != "group-a" && id != "group-b"),
            "group labels must never become executable dependency identities"
        );
    }

    fn held_texts(body: &str) -> Vec<(String, String)> {
        let entries = parse(body).unwrap();
        let waits = ordered_step_waits(&entries);
        entries
            .iter()
            .zip(waits)
            .filter_map(|(entry, wait)| match (entry, wait) {
                (QueueEntry::Prompt(prompt), Some(wait)) => {
                    Some((prompt.text.clone(), wait.reason()))
                }
                _ => None,
            })
            .collect()
    }

    const PR_STEPS: &str = "- ### https://github.com/o/r/pull/389\n\
         \x20 - %% feat: thing %%\n\
         \x20 - steps\n\
         \x20   1. 📥 #rebase\n\
         \x20   2. 📥 #address\n\
         \x20   3. 📥 #adversarial-pr\n\
         - ### https://github.com/o/r/pull/390\n\
         \x20 - #adversarial-pr\n";

    /// `#orderedsteps`: only the first unfinished step of a numbered list
    /// runs; the rest wait on it, without ids.
    #[test]
    fn ordered_steps_hold_every_step_after_the_first_open_one() {
        assert_eq!(
            held_texts(PR_STEPS),
            vec![
                ("📥 #address".to_string(), "waits on step 1".to_string()),
                (
                    "📥 #adversarial-pr".to_string(),
                    "waits on step 1".to_string()
                ),
            ]
        );
    }

    /// A claimed or running step is not finished; striking it releases the next.
    #[test]
    fn ordered_steps_advance_only_when_the_earlier_step_is_struck() {
        let running = PR_STEPS.replace("1. 📥 #rebase", "1. 🚧 [#subagent:rebase#1] #rebase");
        assert_eq!(held_texts(&running).len(), 2);

        let struck = PR_STEPS.replace("1. 📥 #rebase", "1. ~~#rebase~~");
        assert_eq!(
            held_texts(&struck),
            vec![(
                "📥 #adversarial-pr".to_string(),
                "waits on step 2".to_string()
            )]
        );
        let both = struck.replace("2. 📥 #address", "2. ~~#address~~");
        assert!(held_texts(&both).is_empty());
    }

    /// A later step's subtree waits with it, and a group step is finished once
    /// nothing live remains under it.
    #[test]
    fn ordered_steps_hold_subtrees_and_finish_group_steps() {
        let body = "- epic\n\
                    \x20 1. build\n\
                    \x20   - a\n\
                    \x20   - b\n\
                    \x20 2. ship\n\
                    \x20   - c\n";
        assert_eq!(
            held_texts(body),
            vec![
                ("ship".to_string(), "waits on step 1".to_string()),
                ("c".to_string(), "waits on step 1".to_string()),
            ]
        );
        let done = body
            .replace("  - a\n", "  - ~~a~~\n")
            .replace("  - b\n", "  - ~~b~~\n");
        assert!(held_texts(&done).is_empty());
    }

    /// A step's follow-ups nest under it. A reported step with a live agent
    /// follow-up, or a struck step whose follow-up is still open, keeps the
    /// next step waiting; an operator-owned follow-up does not.
    #[test]
    fn ordered_steps_wait_for_agent_followups_nested_under_a_step() {
        let reported = "- epic\n  1. ☑️ [#subagent:d#1] draft [#q-0f202f4a3354]\n     - [#q-0f202f4a3354] follow-up: agent: spell-check\n  2. review\n";
        assert_eq!(
            held_texts(reported),
            vec![("review".to_string(), "waits on step 1".to_string())]
        );
        let struck = "- epic\n  1. ~~draft~~\n     - follow-up: agent: spell-check\n  2. review\n";
        assert_eq!(held_texts(struck).len(), 1);
        let operator = "- epic\n  1. ~~draft~~\n     - follow-up: human: approve the PR [operator-verify]\n  2. review\n";
        assert!(
            held_texts(operator).is_empty(),
            "{:?}",
            held_texts(operator)
        );
        let done =
            "- epic\n  1. ~~draft~~\n     - ~~follow-up: agent: spell-check~~\n  2. review\n";
        assert!(held_texts(done).is_empty());
    }

    /// Two tracked steps are ordered by their compiled `after=` edge, which
    /// knows the backlog; a free-text step after a tracked one is held here.
    #[test]
    fn tracked_step_pairs_defer_to_the_after_edge() {
        assert!(held_texts("- epic\n  1. do [#a]\n  2. do [#b]\n").is_empty());
        assert_eq!(
            held_texts("- epic\n  1. do [#a]\n  2. ship it\n"),
            vec![("ship it".to_string(), "waits on step 1".to_string())]
        );
    }

    /// `N)` is the same numbered list as `N.`: parsed, held and rendered
    /// byte for byte.
    #[test]
    fn parenthesis_numbered_steps_are_ordered_steps() {
        let body = "- epic\n  1) a\n  2) b\n  10) c\n";
        let entries = parse(body).unwrap();
        let markers: Vec<Option<&str>> = entries
            .iter()
            .filter_map(|entry| prompt_of(entry).map(|p| p.ordered_marker.as_deref()))
            .collect();
        assert_eq!(markers, vec![None, Some("1)"), Some("2)"), Some("10)")]);
        assert_eq!(render(&entries), body);
        assert_eq!(
            held_texts(body),
            vec![
                ("b".to_string(), "waits on step 1".to_string()),
                ("c".to_string(), "waits on step 1".to_string()),
            ]
        );
        // Not a marker without the space, or without digits.
        assert!(agent_doc_element_queue::ordered_list_marker_len("1)x").is_none());
        assert!(agent_doc_element_queue::ordered_list_marker_len(") x").is_none());
    }

    /// Unordered siblings and top-level numbered rows are not sequences.
    #[test]
    fn ordered_steps_ignore_bullets_and_top_level_numbers() {
        assert!(held_texts("- epic\n  - a\n  - b\n").is_empty());
        assert!(held_texts("1. a\n2. b\n").is_empty());
        assert_eq!(
            held_texts("- epic\n  - note\n  1. a\n  2. b\n"),
            vec![("b".to_string(), "waits on step 1".to_string())]
        );
    }

    /// The glyph, claim tag and strike live after the number; parse/render
    /// keeps every numbered step byte for byte (`#orderedsteps`).
    #[test]
    fn ordered_steps_round_trip_with_lifecycle_projection() {
        // The `### ` navigation heading is presentation the projection
        // re-derives, so the byte round-trip is over the heading-free body.
        let plain = PR_STEPS.replace("- ### ", "- ");
        for body in [
            plain.clone(),
            plain.replace("1. 📥 #rebase", "1. 🟡 [#subagent:rebase389#1] #rebase"),
            plain.replace("1. 📥 #rebase", "1. ~~#rebase~~"),
            plain.replace("2. 📥 #address", "2. ⛔ ⟦blocked by step-1⟧ #address"),
        ] {
            let entries = parse(&body).unwrap();
            assert_eq!(render(&entries), body);
            let markers: Vec<Option<&str>> = entries
                .iter()
                .filter_map(|entry| prompt_of(entry).map(|p| p.ordered_marker.as_deref()))
                .collect();
            assert!(markers.contains(&Some("1.")), "{body}");
            assert!(markers.contains(&Some("3.")), "{body}");
        }
    }

    #[test]
    fn reordering_ordered_list_rederives_edges() {
        let original =
            ordered_list_after_deps(&parse("- epic\n  1. do [#a]\n  2. do [#b]\n").unwrap());
        let reordered =
            ordered_list_after_deps(&parse("- epic\n  1. do [#b]\n  2. do [#a]\n").unwrap());

        assert_eq!(original.get("b"), Some(&ids(&["a"])));
        assert!(!original.contains_key("a"));
        assert_eq!(reordered.get("a"), Some(&ids(&["b"])));
        assert!(!reordered.contains_key("b"));
    }

    /// Leaf-only execution: a parent of TRACKED children is the group label
    /// and never yields a runnable head; its children do.
    #[test]
    fn group_parents_are_not_executable() {
        let body = "- parent epic\n  - do [#one]\n  - do [#two]\n";
        let entries = parse(body).unwrap();

        let runnable: Vec<&str> = prompts(&entries).iter().map(|p| p.text.as_str()).collect();
        assert_eq!(
            runnable,
            vec!["do [#one]", "do [#two]"],
            "the parent label must not be executable"
        );
        assert_eq!(
            first_prompt(&entries).map(|p| p.text.as_str()),
            Some("do [#one]"),
            "the drain head must skip the group label"
        );
    }

    /// An item is a parent only by POSITION — the same text is a leaf until
    /// something is indented under it.
    #[test]
    fn parenthood_is_positional_not_textual() {
        let flat = parse("- do the thing\n- next\n").unwrap();
        assert!(!entry_is_group_parent(&flat, 0));
        assert_eq!(prompts(&flat).len(), 2, "a flat queue has no parents");

        let nested = parse("- do the thing\n  - do [#substep]\n").unwrap();
        assert!(entry_is_group_parent(&nested, 0));

        // A LATER sibling at the same depth does not make an earlier item a parent.
        let siblings = parse("- first\n- second\n  - do [#onlysecond]\n").unwrap();
        assert!(!entry_is_group_parent(&siblings, 0));
        assert!(entry_is_group_parent(&siblings, 1));
    }

    /// Regression guard: a flat queue — every existing document — must behave
    /// exactly as it did before nesting existed.
    #[test]
    fn flat_queue_behaviour_is_unchanged_by_nesting_support() {
        let body = "- do [#alpha]\n- ~~do [#beta]~~\n- do [#gamma]\n";
        let entries = parse(body).unwrap();

        assert_eq!(render(&entries), body);
        assert_eq!(
            prompts(&entries)
                .iter()
                .map(|p| p.text.as_str())
                .collect::<Vec<_>>(),
            vec!["do [#alpha]", "do [#gamma]"]
        );
        assert!(
            (0..entries.len()).all(|i| !entry_is_group_parent(&entries, i)),
            "no entry in a flat queue is a group parent"
        );
    }

    // ---- Unified SM-driven convergence (`#cgfx` / `#queuestatemachine2`) ----

    fn p(text: &str) -> QueueEntry {
        QueueEntry::Prompt(QueuePrompt {
            note: None,
            text: text.to_string(),
            multiline: false,
            indent: 0,
            ordered_marker: None,
        })
    }
    fn c(text: &str) -> QueueEntry {
        QueueEntry::Completed(QueuePrompt {
            note: None,
            text: text.to_string(),
            multiline: false,
            indent: 0,
            ordered_marker: None,
        })
    }
    fn nested(entry: QueueEntry) -> QueueEntry {
        match entry {
            QueueEntry::Prompt(mut prompt) => {
                prompt.indent = 2;
                QueueEntry::Prompt(prompt)
            }
            QueueEntry::Completed(mut prompt) => {
                prompt.indent = 2;
                QueueEntry::Completed(prompt)
            }
            other => other,
        }
    }

    /// Apply convergence, returning the converged entries (or the input unchanged
    /// when the queue is already at its lawful fixpoint).
    fn converge(entries: &[QueueEntry], snapshot: &[QueueEntry]) -> Vec<QueueEntry> {
        converge_queue_via_lifecycle(entries, snapshot, &Default::default())
            .unwrap_or_else(|| entries.to_vec())
    }

    /// `#queueeffectidentity`: two operator-authored copies are two effects,
    /// not one claim/receipt identity rendered twice.
    #[test]
    fn converge_annotates_duplicate_free_text_effects_stably() {
        let snapshot = vec![p("release + publish"), p("release + publish")];
        let once = converge(&snapshot, &snapshot);
        assert_eq!(
            once,
            vec![
                p("release + publish ⟦effect:1⟧"),
                p("release + publish ⟦effect:2⟧"),
            ]
        );
        assert!(
            converge_queue_via_lifecycle(&once, &snapshot, &Default::default()).is_none(),
            "effect projection reaches a fixpoint"
        );

        let survivor = vec![p("release + publish ⟦effect:2⟧")];
        assert_eq!(
            converge(&survivor, &once),
            survivor,
            "removing effect 1 never renumbers effect 2"
        );
    }

    #[test]
    fn effect_annotation_preserves_an_admitted_prompt_id() {
        let entries = vec![p("release + publish [#q-first]"), p("release + publish")];

        assert_eq!(
            annotate_duplicate_queue_effects(&entries).unwrap(),
            vec![
                p("release + publish ⟦effect:1⟧ [#q-first]"),
                p("release + publish ⟦effect:2⟧"),
            ]
        );
        let multiline = "investigate this [#q-multiline]\n```\nevidence\n```";
        assert_eq!(
            render_queue_effect_report_state_annotation(multiline, None),
            multiline,
            "q-id canonicalization keeps a multiline prompt id on its first work line"
        );
    }

    #[test]
    fn convergence_collapses_nested_generated_id_aliases_from_one_response_tree() {
        let body = concat!(
            "- Fastest path for the tester today\n",
            "  - do [#approved-handoff] [#operator-request-access]\n",
            "    - **Response [#r-shared]:** completed batch\n",
            "      - **State:** Complete.\n",
            "    - **Response [#r-shared]:** completed batch\n",
            "      - **State:** Complete.\n",
            "    - Is there anything left in this tree? [#q-111111111111]\n",
            "    - Is there anything left in this tree? [#q-222222222222]\n",
        );
        let entries = parse(body).unwrap();
        let collapsed = converge(&entries, &entries);
        let rendered = render(&collapsed);

        assert_eq!(
            rendered
                .matches("Is there anything left in this tree?")
                .count(),
            1,
            "one canonical leaf remains actionable:\n{rendered}"
        );
        assert!(rendered.contains("[#q-111111111111]"));
        assert!(!rendered.contains("[#q-222222222222]"));
        assert_eq!(
            rendered.matches("**Response [#r-shared]:**").count(),
            2,
            "alias repair does not rewrite existing response evidence"
        );
    }

    #[test]
    fn convergence_preserves_explicit_repeated_effects_and_distinct_parent_lineage() {
        let repeated_effects = parse(concat!(
            "- parent\n",
            "  - repeat work ⟦effect:1⟧ [#q-111111111111]\n",
            "  - repeat work ⟦effect:2⟧ [#q-222222222222]\n",
        ))
        .unwrap();
        assert_eq!(
            converge(&repeated_effects, &repeated_effects),
            repeated_effects,
            "explicit effect identities are authored multiplicity"
        );

        let distinct_parents = parse(concat!(
            "- do [#first-parent]\n",
            "  - same leaf [#q-333333333333]\n",
            "- do [#second-parent]\n",
            "  - same leaf [#q-444444444444]\n",
        ))
        .unwrap();
        let distinct = converge(&distinct_parents, &distinct_parents);
        let rendered = render(&distinct);
        assert_eq!(rendered.matches("same leaf").count(), 2, "{rendered}");
        assert!(rendered.contains("[#q-333333333333]"), "{rendered}");
        assert!(rendered.contains("[#q-444444444444]"), "{rendered}");
    }

    /// A completed occurrence is historical evidence, not permission to answer
    /// a newly authored identical prompt with the old result. Reserve its effect
    /// slot so the new live row receives a distinct claim/receipt identity.
    #[test]
    fn converge_disambiguates_a_repeated_prompt_after_completion() {
        let entries = vec![
            p("https://example.test/pull/795"),
            nested(c("#review")),
            nested(p("#review")),
        ];
        assert_eq!(
            converge(&entries, &entries),
            vec![
                p("https://example.test/pull/795"),
                nested(c("#review")),
                nested(p("#review ⟦effect:2⟧")),
            ]
        );

        let converged = vec![
            p("https://example.test/pull/795"),
            nested(c("#review")),
            nested(p("#review ⟦effect:2⟧")),
        ];
        assert!(
            converge_queue_via_lifecycle(&converged, &entries, &Default::default()).is_none(),
            "the surrogate effect id is stable on later maintenance passes"
        );
    }

    /// A nested `  - #review` is the pull request's review, not the document-wide
    /// id `review`. A struck `#review` under another request must not delete it,
    /// renumber it, or leave the URL itself as the executable head.
    #[test]
    fn converge_keeps_nested_review_under_a_different_pull_request() {
        let snapshot_body = concat!(
            "- ### https://github.com/haiven-dev/haiven-api/pull/853\n",
            "  - %% author: someone %%\n",
            "- ### https://github.com/haiven-dev/haiven-contracts/pull/197\n",
            "  - ~~#review~~\n",
            "- ### https://github.com/haiven-dev/haiven-api/pull/840\n",
        );
        let current_body = concat!(
            "- ### https://github.com/haiven-dev/haiven-api/pull/853\n",
            "  - %% author: someone %%\n",
            "  - #review\n",
            "- ### https://github.com/haiven-dev/haiven-contracts/pull/197\n",
            "  - ~~#review~~\n",
            "- ### https://github.com/haiven-dev/haiven-api/pull/840\n",
            "  - #review\n",
        );
        let snapshot = parse(snapshot_body).unwrap();
        let current = parse(current_body).unwrap();
        assert!(
            converge_queue_via_lifecycle(&current, &snapshot, &Default::default()).is_none(),
            "each pull request's #review is its own effect:\n{}",
            render(&converge(&current, &snapshot))
        );

        let live_reviews: Vec<_> = current
            .iter()
            .filter_map(|entry| match entry {
                QueueEntry::Prompt(prompt) if prompt.text == "#review" => {
                    Some(prompt.text.as_str())
                }
                _ => None,
            })
            .collect();
        assert_eq!(live_reviews, vec!["#review", "#review"]);
        assert!(
            current.iter().any(|entry| {
                matches!(entry, QueueEntry::Completed(prompt) if prompt.text == "#review")
            }),
            "the struck review under the other pull request stays"
        );
        assert_eq!(
            first_prompt(&current).map(|prompt| prompt.text.as_str()),
            Some("#review")
        );
        let executable = executable_prompt_indexes(&current);
        let executable_texts: Vec<_> = executable
            .iter()
            .map(|&index| match &current[index] {
                QueueEntry::Prompt(prompt) => prompt.text.as_str(),
                _ => panic!("executable index {index} is not a prompt"),
            })
            .collect();
        assert_eq!(executable_texts, vec!["#review", "#review"]);
        assert_eq!(
            lineage_claim_text(&current, executable[0]).as_deref(),
            Some("https://github.com/haiven-dev/haiven-api/pull/853: #review")
        );
        assert_eq!(
            lineage_claim_text(&current, executable[1]).as_deref(),
            Some("https://github.com/haiven-dev/haiven-api/pull/840: #review")
        );
    }

    /// A struck pull-request heading is still the parent of an operator-typed
    /// `  - #review`. Another request's struck `#review` must not delete it.
    /// When this request already holds a struck `#review`, the parentless
    /// inserted run is ambiguous and the live queue is what names the parent.
    #[test]
    fn converge_keeps_operator_review_under_a_struck_pull_request() {
        let parent = concat!(
            "- ### ~~https://github.com/haiven-dev/haiven-api/pull/845 [#q-62ea184e8c7d]~~\n",
            "  - %% feat(auth): let the mobile app finish SSO sign-in %%\n",
        );
        let other = concat!(
            "- ### ~~https://github.com/haiven-dev/haiven-contracts/pull/197~~\n",
            "  - ~~#review~~\n",
        );
        let live_reviews = |entries: &[QueueEntry]| -> Vec<String> {
            entries
                .iter()
                .enumerate()
                .filter_map(|(index, entry)| match entry {
                    QueueEntry::Prompt(prompt) if prompt.text.starts_with("#review") => {
                        lineage_claim_text(entries, index)
                    }
                    _ => None,
                })
                .collect()
        };

        let snapshot = parse(&format!("{parent}{other}")).unwrap();
        let current = parse(&format!("{parent}  - #review\n{other}")).unwrap();
        let kept = converge(&current, &snapshot);
        let lineages = live_reviews(&kept);
        assert_eq!(
            lineages,
            vec![
                "https://github.com/haiven-dev/haiven-api/pull/845 [#q-62ea184e8c7d]: #review"
                    .to_string()
            ],
            "a first review under a struck heading stays executable:\n{}",
            render(&kept)
        );
        assert!(
            kept.iter().any(|entry| {
                matches!(entry, QueueEntry::Completed(prompt) if prompt.text == "#review")
            }),
            "the other request's struck review stays"
        );
        assert_eq!(
            first_prompt(&kept).map(|prompt| prompt.text.as_str()),
            Some("#review")
        );

        let snapshot_repeat = parse(&format!("{parent}  - ~~#review~~\n{other}")).unwrap();
        let added_sibling =
            parse(&format!("{parent}  - ~~#review~~\n  - #review\n{other}")).unwrap();
        let replaced = parse(&format!("{parent}  - #review\n{other}")).unwrap();
        let inserted = vec!["\n  - #review\n".to_string()];
        assert!(
            operator_retyped_queue_identities(&snapshot_repeat, &inserted).is_empty(),
            "a parentless #review names no parent when several are struck"
        );
        assert!(
            operator_retyped_queue_identities_with_live(
                &snapshot_repeat,
                &added_sibling,
                &["\n- #review\n".to_string()],
            )
            .is_empty(),
            "a top-level #review insert must not re-arm a nested row"
        );
        for (label, live) in [
            ("added sibling", &added_sibling),
            ("replaced strike", &replaced),
        ] {
            let without = converge(live, &snapshot_repeat);
            assert!(
                live_reviews(&without).is_empty(),
                "{label}: without re-arm evidence the new review is dropped or re-struck:\n{}",
                render(&without)
            );
            let retyped =
                operator_retyped_queue_identities_with_live(&snapshot_repeat, live, &inserted);
            assert_eq!(retyped.len(), 1, "{label}: {retyped:?}");
            let kept = converge_queue_via_lifecycle_with_operator_rearmed(
                live,
                &snapshot_repeat,
                &Default::default(),
                &retyped,
            )
            .unwrap_or_else(|| live.clone());
            let lineages = live_reviews(&kept);
            assert_eq!(lineages.len(), 1, "{label}:\n{}", render(&kept));
            assert!(
                lineages[0].starts_with(
                    "https://github.com/haiven-dev/haiven-api/pull/845 [#q-62ea184e8c7d]: #review"
                ),
                "{label}: {lineages:?}\n{}",
                render(&kept)
            );
            assert!(
                !lineages[0].contains("pull/197"),
                "{label}: review moved onto the other request: {lineages:?}"
            );
            assert!(
                kept.iter().any(|entry| {
                    matches!(entry, QueueEntry::Completed(prompt) if prompt.text == "#review")
                }),
                "{label}: the other request's struck review stays:\n{}",
                render(&kept)
            );
        }

        let both = parse(&format!(
            "{parent}  - ~~#review~~\n  - #review\n- ### ~~https://github.com/haiven-dev/haiven-contracts/pull/197~~\n  - ~~#review~~\n  - #review\n"
        ))
        .unwrap();
        assert!(
            operator_retyped_queue_identities_with_live(&snapshot_repeat, &both, &inserted)
                .is_empty(),
            "one inserted line cannot re-arm every struck review"
        );

        // The new review sits beside the struck copy. A stale unstrike under
        // the other request is not that insert.
        let beside_one_strike = parse(&format!(
            "{parent}  - ~~#review~~\n  - #review\n- ### ~~https://github.com/haiven-dev/haiven-contracts/pull/197~~\n  - #review\n"
        ))
        .unwrap();
        let retyped = operator_retyped_queue_identities_with_live(
            &snapshot_repeat,
            &beside_one_strike,
            &inserted,
        );
        assert_eq!(retyped.len(), 1, "{retyped:?}");
        let kept = converge_queue_via_lifecycle_with_operator_rearmed(
            &beside_one_strike,
            &snapshot_repeat,
            &Default::default(),
            &retyped,
        )
        .unwrap_or_else(|| beside_one_strike.clone());
        let lineages = live_reviews(&kept);
        assert_eq!(lineages.len(), 1, "{}", render(&kept));
        assert!(
            lineages[0].starts_with(
                "https://github.com/haiven-dev/haiven-api/pull/845 [#q-62ea184e8c7d]: #review"
            ),
            "{lineages:?}\n{}",
            render(&kept)
        );
    }

    /// `#repeatpromptauthorship`: api.md can request `#address` again while the
    /// previous attempt is still reported. The durable inserted row raises the
    /// snapshot multiplicity ceiling by exactly one; convergence then assigns
    /// separate effect identities instead of deleting the repeat or projecting
    /// the old attempt onto it.
    #[test]
    fn operator_typed_repeat_survives_a_reported_nested_prompt() {
        let owner = "[#subagent:api_address#1]";
        let parent = p("https://example.test/api/pull/797");
        let reported = nested(p(&format!("☑️ {owner} #address")));
        let snapshot = vec![parent.clone(), reported.clone()];
        let current = vec![parent, reported, nested(p("#address"))];

        assert_eq!(
            converge(&current, &snapshot),
            snapshot,
            "without operator-op evidence the excess copy stays replay residue"
        );

        let allowances = operator_repeated_queue_identity_allowances(
            &snapshot,
            &["\n  - #address\n".to_string()],
        );
        assert_eq!(allowances.values().copied().sum::<usize>(), 1);
        assert_eq!(
            live_snapshot_multiplicity_excess_identities(&current, &snapshot),
            allowances.keys().cloned().collect()
        );

        let converged = converge_queue_via_lifecycle_with_operator_evidence(
            &current,
            &snapshot,
            &Default::default(),
            &Default::default(),
            &allowances,
        )
        .expect("the proven repeated occurrence receives effect identities");
        assert_eq!(
            converged,
            vec![
                p("https://example.test/api/pull/797"),
                nested(p(&format!("☑️ {owner} #address ⟦effect:1⟧"))),
                nested(p("#address ⟦effect:2⟧")),
            ]
        );
        assert!(
            converge_queue_via_lifecycle_with_operator_evidence(
                &converged,
                &snapshot,
                &Default::default(),
                &Default::default(),
                &allowances,
            )
            .is_none(),
            "the repeat projection reaches a fixpoint"
        );
    }

    #[test]
    fn repeat_allowance_counts_only_whole_live_snapshot_rows() {
        let snapshot = vec![nested(p("#address")), p("do [#alpha]")];
        let allowances = operator_repeated_queue_identity_allowances(
            &snapshot,
            &[
                "address".to_string(),
                "- ~~#address~~".to_string(),
                "\n  - #address\n  - #address\n  - #review\n- do [#alpha]\n".to_string(),
            ],
        );
        assert_eq!(allowances.len(), 1);
        assert_eq!(allowances.values().copied().sum::<usize>(), 2);
        assert!(!allowances.contains_key(
            &agent_doc_element_queue::QueueItemIdentity::from_prompt("do [#alpha]")
        ));
    }

    #[test]
    fn forged_repeat_allowance_cannot_duplicate_a_top_level_id_row() {
        let snapshot = vec![p("do [#alpha]")];
        let current = vec![p("do [#alpha]"), p("do [#alpha]")];
        let identity = agent_doc_element_queue::QueueItemIdentity::from_prompt("do [#alpha]");
        let allowances = std::collections::HashMap::from([(identity, 1)]);

        assert_eq!(
            converge_queue_via_lifecycle_with_operator_evidence(
                &current,
                &snapshot,
                &Default::default(),
                &Default::default(),
                &allowances,
            ),
            Some(snapshot),
            "top-level id-backed multiplicity requires committed snapshot evidence"
        );
    }

    #[test]
    fn effect_annotation_repairs_missing_and_repeated_ids_in_queue_order() {
        let entries = vec![
            p("📥 release + publish ⟦effect:2⟧"),
            p("release + publish"),
            p("release + publish ⟦effect:2⟧"),
        ];
        assert_eq!(
            annotate_duplicate_queue_effects(&entries).unwrap(),
            vec![
                p("📥 release + publish ⟦effect:2⟧"),
                p("release + publish ⟦effect:1⟧"),
                p("release + publish ⟦effect:3⟧"),
            ]
        );
    }

    /// A report-state annotation is binary-owned metadata, not authored work.
    /// Duplicate-effect projection must keep it after `⟦effect:N⟧`; otherwise
    /// runtime projection appends a second state token and the middle token
    /// changes the claim identity, making preflight repaint `☑️` as `🚧`.
    #[test]
    fn effect_annotation_keeps_report_state_trailing_and_repairs_legacy_duplicates() {
        assert_eq!(
            render_queue_effect_report_state_annotation("I'm seeing ", None),
            "I'm seeing ",
            "rows without binary metadata keep authored trailing whitespace"
        );
        let owner = "[#subagent:api-pr797-review#2]";
        let entries = vec![
            nested(c("#review")),
            nested(p(&format!("☑️ {owner} #review ⟦published⟧"))),
        ];
        let canonical = annotate_duplicate_queue_effects(&entries).unwrap();
        assert_eq!(
            canonical,
            vec![
                nested(c("#review")),
                nested(p(&format!("☑️ {owner} #review ⟦effect:2⟧ ⟦published⟧"))),
            ]
        );

        let legacy = vec![
            nested(c("#review")),
            nested(p(&format!(
                "☑️ {owner} #review ⟦published⟧ ⟦effect:2⟧ ⟦published⟧"
            ))),
        ];
        assert_eq!(
            annotate_duplicate_queue_effects(&legacy).unwrap(),
            canonical,
            "preflight repairs the live duplicated annotation instead of preserving a new identity"
        );
        assert!(
            annotate_duplicate_queue_effects(&canonical).is_none(),
            "canonical projection is a fixpoint"
        );
    }

    #[test]
    fn effect_ids_do_not_expand_snapshot_authored_multiplicity() {
        let snapshot = vec![p("release + publish"), p("release + publish")];
        let replay = vec![
            p("release + publish ⟦effect:1⟧"),
            p("release + publish ⟦effect:2⟧"),
            p("release + publish ⟦effect:3⟧"),
        ];
        assert_eq!(
            converge(&replay, &snapshot),
            vec![
                p("release + publish ⟦effect:1⟧"),
                p("release + publish ⟦effect:2⟧"),
            ],
            "a replay cannot mint an extra effect identity"
        );
    }

    /// `#presetargdedup` (live loss, agent-doc-bugs.md 2026-09-30): three
    /// `#gh-fix <url>` preset invocations shared the identity `gh-fix`, so once
    /// the first was struck the two live siblings were dropped as stale
    /// re-emits of a finished item. Sibling invocations are distinct items.
    #[test]
    fn converge_keeps_sibling_preset_invocations_after_the_first_is_struck() {
        let snapshot = vec![
            p("#gh-fix https://x/issues/68"),
            p("#gh-fix https://x/issues/69"),
            p("#gh-fix https://x/issues/70"),
            p("release + publish"),
        ];
        let entries = vec![
            c("#gh-fix https://x/issues/68"),
            p("#gh-fix https://x/issues/69"),
            p("#gh-fix https://x/issues/70"),
            p("release + publish"),
        ];
        assert_eq!(converge(&entries, &snapshot), entries);
        let fresh = vec![
            p("#gh-fix https://x/issues/68"),
            p("#gh-fix https://x/issues/69"),
            p("#gh-fix https://x/issues/70"),
        ];
        assert_eq!(
            converge(&fresh, &[]),
            fresh,
            "unstruck siblings survive too"
        );
    }

    /// `#qdedupsync` / `#pushpinaccum`: a pinned `do [#id]` accumulated alongside
    /// its bare twin collapses to one strongest-pin survivor at the earliest slot.
    #[test]
    fn converge_collapses_pin_variant_do_head() {
        let entries = vec![p(":pushpin: do [#6b5hwire]"), p("do [#6b5hwire]")];
        let out = converge(&entries, &[]);
        assert_eq!(out.len(), 1, "{out:?}");
        assert_eq!(out, vec![p(":pushpin: do [#6b5hwire]")]);
    }

    #[test]
    fn converge_pin_variant_survivor_keeps_nested_tree_slot() {
        let mut nested_bare = QueuePrompt::new("do [#ship]");
        nested_bare.indent = 2;
        nested_bare.ordered_marker = Some("2.".to_string());
        let entries = vec![
            p("release train"),
            QueueEntry::Prompt(nested_bare),
            p(":pushpin: do [#ship]"),
        ];
        let out = converge(&entries, &[]);

        assert_eq!(render(&out), "- release train\n  2. :pushpin: do [#ship]\n");
    }

    /// `#qdedup-directive-twin`: textually-identical `do [#id]` directive twins
    /// that the operator did NOT author in the snapshot are a CRDT re-emit
    /// artifact — the byte-identical twin that used to slip through the unbounded
    /// directive allowance ("you restored the queue items I deleted"). They must
    /// collapse to one, exactly as free-text/bare-reference re-emits do.
    #[test]
    fn converge_collapses_unauthored_identical_directive_twins() {
        let entries = vec![p("do [#deploy]"), p("do [#deploy]")];
        let out = converge(&entries, &[]);
        assert_eq!(
            out,
            vec![p("do [#deploy]")],
            "an unauthored identical directive twin is a re-emit artifact and collapses: {out:?}"
        );
    }

    /// `#qdelauth`: an operator-deleted directive id (recorded in the
    /// `operator_delete_tombstones` ledger) is authoritative — convergence drops
    /// a re-pushed `do [#id]` for it, overriding the `min 1` floor that would
    /// otherwise keep one resurrected copy. A genuinely-new id not in the ledger
    /// still survives. Regression for the haiven-dev.md queue revert where a stale
    /// editor buffer re-pushed a deleted `do [#fpedurabilityharness]`.
    #[test]
    fn converge_suppresses_tombstoned_directive_resurrection() {
        let entries = vec![p("do [#deleted]"), p("do [#brandnew]")];
        let deleted: std::collections::HashSet<String> =
            ["deleted".to_string()].into_iter().collect();
        let out = converge_queue_via_lifecycle(&entries, &[], &deleted)
            .unwrap_or_else(|| entries.to_vec());
        assert!(
            !out.contains(&p("do [#deleted]")),
            "a tombstoned (operator-deleted) directive must not survive convergence: {out:?}"
        );
        assert!(
            out.contains(&p("do [#brandnew]")),
            "a genuinely-new id not in the ledger must survive: {out:?}"
        );
    }

    /// `#queue-dedup-destroys-intentional-duplicates`: a genuinely twice-authored
    /// `do [#id]` directive (the snapshot committed both copies) is intentional
    /// "run it twice" and keeps its count — same rule as double-authored free text.
    #[test]
    fn converge_preserves_double_authored_directive_twins() {
        let snapshot = vec![p("do [#deploy]"), p("do [#deploy]")];
        let entries = vec![p("do [#deploy]"), p("do [#deploy]")];
        assert!(
            converge_queue_via_lifecycle(&entries, &snapshot, &Default::default()).is_none(),
            "operator-authored (snapshot count 2) directive twins must be left untouched"
        );
    }

    /// `#qdup-bare-id` + `#brtc` cross-shape subsumption: bare `[#id]` references
    /// re-emitted by the mirror/CRDT replay collapse to zero when a live `do [#id]`
    /// **directive** of the same id is present — the actionable directive subsumes
    /// the pure reference, so an identity converges to exactly one visible head.
    #[test]
    fn converge_bare_reference_subsumed_by_directive() {
        let entries = vec![
            p("[#sqedit-race]"),
            p("[#sqedit-race]"),
            p("do [#sqedit-race]"),
        ];
        let out = converge(&entries, &[]);
        assert_eq!(out, vec![p("do [#sqedit-race]")], "{out:?}");
    }

    /// Without a directive, bare `[#id]` reference dups still collapse to one
    /// (the original `#qdup-bare-id` behavior).
    #[test]
    fn converge_collapses_bare_reference_dups_without_directive() {
        let entries = vec![p("[#sqedit-race]"), p("[#sqedit-race]")];
        let out = converge(&entries, &[]);
        assert_eq!(out, vec![p("[#sqedit-race]")], "{out:?}");
    }

    /// `#qauthorder`: a free-text operator line re-emitted beyond its snapshot
    /// multiplicity collapses to the authored count; position is preserved.
    #[test]
    fn converge_collapses_free_text_to_snapshot_multiplicity() {
        let snapshot = vec![p("queue items are not bubbled to the top")];
        let entries = vec![
            p("queue items are not bubbled to the top"),
            p("queue items are not bubbled to the top"),
        ];
        let out = converge(&entries, &snapshot);
        assert_eq!(
            out,
            vec![p("queue items are not bubbled to the top")],
            "{out:?}"
        );
    }

    /// A genuinely twice-authored free-text line keeps both copies.
    #[test]
    fn converge_preserves_double_authored_free_text() {
        let snapshot = vec![p("run the smoke test"), p("run the smoke test")];
        let entries = snapshot.clone();
        assert_eq!(
            converge(&entries, &snapshot),
            vec![
                p("run the smoke test ⟦effect:1⟧"),
                p("run the smoke test ⟦effect:2⟧"),
            ],
            "double-authored free text survives with distinct effect identities"
        );
    }

    /// `#qstruckdup`: a duplicated STRUCK head collapses even when the snapshot
    /// authorizes both copies. Struck heads are terminal residue, so there is no
    /// intentional double-strike to preserve — and because the snapshot IS the
    /// committed baseline, a duplicate that reaches it would otherwise authorize
    /// itself forever. Live-shape reproduction of the operator report: the struck
    /// free-text line "JB Run Agent Doc is slow..." stayed doubled at the queue
    /// tail across every subsequent preflight.
    #[test]
    fn converge_collapses_duplicate_struck_free_text_even_when_snapshot_authored_both() {
        let line = "JB Run Agent Doc is slow. Please optimize.";
        let snapshot = vec![c(line), c(line)];
        let entries = snapshot.clone();

        let out = converge(&entries, &snapshot);

        assert_eq!(
            out,
            vec![c(line)],
            "a duplicated struck head must self-heal even from a baseline that carries both: {out:?}"
        );
        assert!(
            converge_queue_via_lifecycle(&out, &snapshot, &Default::default()).is_none(),
            "struck collapse must be idempotent"
        );
    }

    /// The same cap applies to a duplicated struck `do [#id]` head — an
    /// "intentional run it twice" allowance is only meaningful while the head is
    /// still live.
    #[test]
    fn converge_collapses_duplicate_struck_directive_twins() {
        let snapshot = vec![c("do [#deploy]"), c("do [#deploy]")];
        let out = converge(&snapshot.clone(), &snapshot);
        assert_eq!(out, vec![c("do [#deploy]")], "{out:?}");
    }

    /// Live vs struck of the same identity are distinct lawful states — a genuine
    /// "in progress" + "done" pair survives.
    #[test]
    fn converge_keeps_live_and_struck_pair() {
        let entries = vec![p("ship the release"), c("ship the release")];
        assert!(
            converge_queue_via_lifecycle(&entries, &[], &Default::default()).is_none(),
            "a live + struck pair of the same text is not a duplicate"
        );
    }

    /// `#queuefreetextdup`: a scheduling FIFO may hold an identical free-text line
    /// twice on purpose. Once the first copy is answered and struck, neither the
    /// struck-twin bridge (`#qstruckbaredup`) nor snapshot-terminal evidence
    /// (`#qeditdupguard`) may strike or drop the operator's later live repeat.
    #[test]
    fn converge_keeps_an_authored_live_repeat_below_its_struck_first_copy() {
        let line = "release + publish";
        let authored = vec![p(line), p("do [#between]"), p(line)];
        let answered = vec![c(line), p("do [#between]"), p(line)];

        assert_eq!(converge(&answered, &authored), answered, "fresh strike");
        assert_eq!(
            converge(&answered, &answered),
            answered,
            "strike already in snapshot"
        );

        // Without an authored repeat, a live replay of the struck line is still a
        // stale re-emit (`#qeditdupguard`) and disappears.
        let struck_only = vec![c(line), p("do [#between]")];
        let replayed = vec![c(line), p("do [#between]"), p(line)];
        assert_eq!(converge(&replayed, &struck_only), struck_only);

        // A stale flush that un-strikes the first copy is re-struck, and the
        // authored repeat survives.
        let unstruck_flush = vec![p(line), p("do [#between]"), p(line)];
        assert_eq!(converge(&unstruck_flush, &answered), answered);
    }

    /// `#qstruckbaredup`: the tolerant parser preserves a bare line as
    /// `Freeform`. When a concurrent projection also creates and strikes the
    /// actionable list form, the terminal item must subsume that bare twin or
    /// the answered question is immediately queued again.
    #[test]
    fn converge_struck_free_text_subsumes_matching_bare_freeform_twin() {
        let line = "Should we add an ADR for deterministic simulation testing?";
        let entries = vec![c(line), QueueEntry::Freeform(line.to_string())];

        let out = converge(&entries, &entries);

        assert_eq!(out, vec![c(line)], "{out:?}");
        assert!(
            converge_queue_via_lifecycle(&out, &entries, &Default::default()).is_none(),
            "the repaired queue must be a fixpoint"
        );
    }

    /// `#qeditdupguard`: snapshot-terminal queue lifecycle evidence is
    /// monotonic. A stale editor/live-buffer flush that replays an unstruck copy
    /// of a head the snapshot already struck must converge back to struck instead
    /// of resurrecting runnable work.
    #[test]
    fn converge_snapshot_struck_dominates_stale_live_reemit() {
        let snapshot = vec![c(":pushpin: do [#qeditdup] [#qftloss#qftloss]")];
        let entries = vec![p(":pushpin: do [#qeditdup] [#qftloss#qftloss]")];

        let out = converge(&entries, &snapshot);

        assert_eq!(
            out,
            vec![c(":pushpin: do [#qeditdup] [#qftloss#qftloss]")],
            "a stale live re-emit must render as the snapshot's struck representative"
        );
    }

    /// When the current queue already carries the struck representative, an
    /// adjacent stale live copy is just replay residue and should disappear.
    #[test]
    fn converge_current_struck_drops_stale_live_reemit() {
        let snapshot = vec![c("do [#qeditdup] [#qftloss#qftloss]")];
        let entries = vec![
            p("do [#qeditdup] [#qftloss#qftloss]"),
            c("do [#qeditdup] [#qftloss#qftloss]"),
        ];

        let out = converge(&entries, &snapshot);

        assert_eq!(
            out,
            vec![c("do [#qeditdup] [#qftloss#qftloss]")],
            "current struck evidence should absorb the stale live duplicate"
        );
    }

    /// `#unstrikelost`: an identity the operator's own captured ops un-struck is
    /// a re-arm, not a stale re-emit. Snapshot-struck dominance must leave it
    /// live while still retiring an unrelated stale live re-emit.
    #[test]
    fn converge_keeps_operator_rearmed_free_text_head_live() {
        let snapshot = vec![
            p("do [#jbpluginvanish]"),
            c("release + publish"),
            c("do [#qeditdup]"),
        ];
        // The operator replay (base = snapshot, ops = operator keystrokes) only
        // un-struck `release + publish`.
        let operator = vec![
            p("do [#jbpluginvanish]"),
            p("release + publish"),
            c("do [#qeditdup]"),
        ];
        // The observed current queue also carries a stale unstrike of `#qeditdup`
        // that no operator op produced.
        let entries = vec![
            p("do [#jbpluginvanish]"),
            p("release + publish"),
            p("do [#qeditdup]"),
        ];

        let rearmed = operator_rearmed_queue_identities(&snapshot, &operator);
        assert_eq!(rearmed.len(), 1, "only the operator unstrike re-arms");

        let out = converge_queue_via_lifecycle_with_operator_rearmed(
            &entries,
            &snapshot,
            &Default::default(),
            &rearmed,
        )
        .expect("the stale #qeditdup re-emit still converges");
        assert_eq!(
            out,
            vec![
                p("do [#jbpluginvanish]"),
                p("release + publish"),
                c("do [#qeditdup]"),
            ],
            "operator re-arm stays live; the stale re-emit is re-struck"
        );
        assert!(
            converge_queue_via_lifecycle_with_operator_rearmed(
                &out,
                &snapshot,
                &Default::default(),
                &rearmed,
            )
            .is_none(),
            "operator re-arm convergence is idempotent"
        );
    }

    /// `#retypestruck` (live, agent-doc-bugs.md 2026-10-11): the operator
    /// deleted the answered `~~release + publish~~` row and typed a fresh
    /// `release + publish` head to run after the in-flight items. The editor-op
    /// epoch was captured against a base other than the snapshot, so there was
    /// no replay evidence, and `#qeditdupguard` rewrote the new head to the
    /// snapshot's struck representative. The typed line itself is the evidence.
    #[test]
    fn converge_keeps_operator_retyped_head_of_a_snapshot_struck_identity_live() {
        let line = "release + publish";
        let snapshot = vec![p("🚧 do [#refreshmemlockstall]"), c(line)];
        // Both live shapes: the struck row deleted, or kept above the new one.
        let deleted_then_retyped = vec![p("🚧 do [#refreshmemlockstall]"), p(line)];
        let retyped_below = vec![p("🚧 do [#refreshmemlockstall]"), c(line), p(line)];

        // Pre-fix behavior, kept as the no-evidence baseline: both shapes are
        // re-struck or dropped.
        assert_eq!(
            converge(&deleted_then_retyped, &snapshot),
            vec![p("🚧 do [#refreshmemlockstall]"), c(line)]
        );
        assert_eq!(
            converge(&retyped_below, &snapshot),
            vec![p("🚧 do [#refreshmemlockstall]"), c(line)]
        );

        let typed = vec!["\n- release + publish".to_string()];
        let retyped = operator_retyped_queue_identities(&snapshot, &typed);
        assert_eq!(retyped.len(), 1);
        for live in [&deleted_then_retyped, &retyped_below] {
            assert!(
                converge_queue_via_lifecycle_with_operator_rearmed(
                    live,
                    &snapshot,
                    &Default::default(),
                    &retyped,
                )
                .is_none(),
                "an operator re-typed head must stay live: {live:?}"
            );
        }

        // Not evidence: typed strikethrough, an unrelated line, or a fragment
        // that is not the whole head.
        for not_evidence in ["- ~~release + publish~~", "- deploy staging", "publish"] {
            assert!(
                operator_retyped_queue_identities(&snapshot, &[not_evidence.to_string()])
                    .is_empty(),
                "{not_evidence:?}"
            );
        }
    }

    /// `#unstrikelost` (unreadable evidence): the contested set is exactly the live heads
    /// whose convergence outcome depends on operator re-arm evidence. Outside
    /// it, converging with every snapshot-struck identity re-armed and with
    /// none re-armed must agree, so a maintenance pass may skip reading the
    /// evidence; inside it they disagree, so unreadable evidence must refuse.
    #[test]
    fn live_snapshot_struck_identities_are_exactly_the_evidence_dependent_heads() {
        let snapshot = vec![c("release + publish"), p("do [#open]"), c("do [#done]")];
        let all_struck: std::collections::HashSet<_> = snapshot
            .iter()
            .filter(|entry| matches!(entry, QueueEntry::Completed(_)))
            .filter_map(queue_item_identity)
            .collect();
        let converge_with = |entries: &[QueueEntry], rearmed| {
            converge_queue_via_lifecycle_with_operator_rearmed(
                entries,
                &snapshot,
                &Default::default(),
                rearmed,
            )
            .unwrap_or_else(|| entries.to_vec())
        };

        let settled = vec![c("release + publish"), p("do [#open]"), c("do [#done]")];
        let none_rearmed = std::collections::HashSet::new();
        assert!(live_snapshot_struck_identities(&settled, &snapshot).is_empty());
        assert_eq!(
            converge_with(&settled, &all_struck),
            converge_with(&settled, &none_rearmed),
            "no contested head: evidence cannot change the outcome"
        );

        let unstruck = vec![p("release + publish"), p("do [#open]"), c("do [#done]")];
        let contested = live_snapshot_struck_identities(&unstruck, &snapshot);
        assert_eq!(contested.len(), 1);
        assert!(
            contested.contains(&agent_doc_element_queue::QueueItemIdentity::from_prompt(
                "release + publish"
            ))
        );
        assert_ne!(
            converge_with(&unstruck, &all_struck),
            converge_with(&unstruck, &none_rearmed),
            "a contested head: evidence decides between live and re-struck"
        );
    }

    /// Without operator op evidence the same live copy is indistinguishable from
    /// a stale re-emit, so `#qeditdupguard` keeps re-striking it.
    #[test]
    fn operator_rearmed_identities_ignore_heads_the_operator_left_struck() {
        let snapshot = vec![c("release + publish"), p("do [#open]")];
        let operator = vec![c("release + publish"), p("do [#open]")];
        assert!(operator_rearmed_queue_identities(&snapshot, &operator).is_empty());
    }

    /// `#queue-operator-pin-position-lock` / `#qauthorder`: convergence never
    /// reorders. An operator free-text line authored between two id heads holds
    /// its slot across a re-emit storm of the surrounding heads.
    #[test]
    fn converge_preserves_operator_authored_position() {
        let snapshot = vec![p("do [#first]"), p("keep me here"), p("do [#second]")];
        // A re-emit storm duplicates the id heads around the operator line.
        let entries = vec![
            p("do [#first]"),
            p("[#first]"),
            p("keep me here"),
            p("keep me here"),
            p("do [#second]"),
            p("[#second]"),
        ];
        let out = converge(&entries, &snapshot);
        // Bare references collapse, free-text collapses to authored 1, directive
        // heads survive — and the operator line stays between the two id heads.
        let texts: Vec<&str> = out
            .iter()
            .filter_map(|e| match e {
                QueueEntry::Prompt(pr) => Some(pr.text.as_str()),
                _ => None,
            })
            .collect();
        let first = texts.iter().position(|t| *t == "do [#first]").unwrap();
        let keep = texts.iter().position(|t| *t == "keep me here").unwrap();
        let second = texts.iter().position(|t| *t == "do [#second]").unwrap();
        assert!(
            first < keep && keep < second,
            "operator line must keep its authored slot: {texts:?}"
        );
        assert_eq!(
            texts.iter().filter(|t| **t == "keep me here").count(),
            1,
            "free-text re-emit must collapse: {texts:?}"
        );
    }

    /// Haiven regression: a whole-document replay may repeat the surviving
    /// queue block several times after the operator has deleted older heads.
    /// Convergence restores the snapshot-authored multiplicity of the heads
    /// that remain visible, but it must never use the snapshot to add an entry
    /// that is absent from the live editor cut.
    #[test]
    fn converge_collapses_replayed_block_without_resurrecting_editor_deletions() {
        let snapshot = vec![
            p("do [#haivenresume]"),
            p("do [#haivenapply]"),
            p("do [#haivenprofiles]"),
            p("Implement grpc with opportunistic batching and benchmark."),
            p("review the take-home v2 design"),
        ];
        let entries = vec![
            p("Implement grpc with opportunistic batching and benchmark."),
            p("review the take-home v2 design"),
            p("Implement grpc with opportunistic batching and benchmark."),
            p("review the take-home v2 design"),
            p("Implement grpc with opportunistic batching and benchmark."),
            p("review the take-home v2 design"),
        ];

        let out = converge(&entries, &snapshot);
        let texts: Vec<&str> = out
            .iter()
            .filter_map(|entry| match entry {
                QueueEntry::Prompt(prompt) => Some(prompt.text.as_str()),
                _ => None,
            })
            .collect();

        assert_eq!(
            texts,
            vec![
                "Implement grpc with opportunistic batching and benchmark.",
                "review the take-home v2 design",
            ],
            "replay duplicates collapse while editor-deleted queue identities remain deleted"
        );
        assert!(
            converge_queue_via_lifecycle(&out, &snapshot, &Default::default()).is_none(),
            "the repaired queue must be a fixpoint"
        );
    }

    /// Idempotence: converging the output again is a no-op (`None`). This is the
    /// fixpoint guarantee — a re-emit storm settles to a stable queue.
    #[test]
    fn converge_is_idempotent_over_known_duplication_shapes() {
        let cases: Vec<(Vec<QueueEntry>, Vec<QueueEntry>)> = vec![
            // #qdedupsync / #pushpinaccum — pin-variant accumulation
            (vec![p(":pushpin: do [#a]"), p("do [#a]")], vec![]),
            // #qdup-bare-id — bare reference mirror dups
            (vec![p("[#b]"), p("[#b]"), p("[#b]")], vec![]),
            // #qauthorder — free-text re-emit beyond snapshot
            (
                vec![p("operator note"), p("operator note")],
                vec![p("operator note")],
            ),
            // #rt83qflood — multiline phantom-pin flood (keyed via from_prompt)
            (
                vec![
                    QueueEntry::Prompt(QueuePrompt {
                        note: None,
                        text: ":round_pushpin: switch actor\nroute error body".into(),
                        multiline: true,
                        indent: 0,
                        ordered_marker: None,
                    }),
                    QueueEntry::Prompt(QueuePrompt {
                        note: None,
                        text: ":round_pushpin: switch actor\nroute error body".into(),
                        multiline: true,
                        indent: 0,
                        ordered_marker: None,
                    }),
                ],
                vec![],
            ),
            // mixed shapes + intentional directive twin survives
            (
                vec![p("do [#c]"), p("do [#c]"), p("[#c]"), p("[#c]"), p("free")],
                vec![],
            ),
        ];
        for (entries, snapshot) in cases {
            let once = converge(&entries, &snapshot);
            assert!(
                converge_queue_via_lifecycle(&once, &snapshot, &Default::default()).is_none(),
                "convergence must be a fixpoint:\n{entries:?}\n--- once ---\n{once:?}"
            );
        }
    }

    proptest::proptest! {
        /// **The `#cgfx` idempotence / no-op-re-emit property.** For an arbitrary
        /// queue assembled from the duplication shapes that `#rt83qflood`,
        /// `#qdedupsync`, `#qauthorder`, `#qdup-bare-id`, and `#pushpinaccum` each
        /// patched — id-backed directive heads (pinned + bare variants), bare
        /// `[#id]` reference heads, and free-text operator lines, each re-emitted
        /// an arbitrary number of extra times across the queue — convergence is a
        /// **fixpoint**: re-running it on its own output is a guaranteed no-op.
        /// Re-injecting an identity that already has a lawful representative is a
        /// no-op transition, so a re-emit storm settles to a stable queue with no
        /// new duplicates ever introduced.
        #[test]
        fn converge_via_lifecycle_is_idempotent_under_reemit_storms(
            // Each shape token re-emits one of the historical duplication shapes;
            // 0..=5 ids, each with a random multiset of variants.
            id_kinds in proptest::collection::vec(0u8..6, 0..12),
            free_text_reemits in 0usize..6,
        ) {
            use proptest::prelude::*;
            // Deterministically build a queue from the shape tokens. The same id
            // surfaces under several shapes (pinned directive / bare directive /
            // bare reference) so pin-variant + bare-reference collapse both fire.
            let mut entries: Vec<QueueEntry> = Vec::new();
            for (i, kind) in id_kinds.iter().enumerate() {
                let id = format!("id{}", i % 4); // reuse ids → cross-shape collisions
                match kind {
                    0 => entries.push(p(&format!("do [#{id}]"))),
                    1 => entries.push(p(&format!(":pushpin: do [#{id}]"))),
                    2 => entries.push(p(&format!("_prioritized_ do [#{id}]"))),
                    3 => entries.push(p(&format!("[#{id}]"))),
                    4 => entries.push(p(&format!("#{id}"))),
                    _ => entries.push(c(&format!("do [#{id}]"))),
                }
            }
            for _ in 0..free_text_reemits {
                entries.push(p("operator authored prose line"));
            }

            // No snapshot → every free-text/bare identity collapses to one; only
            // intentional identical directive twins survive.
            let once = converge_queue_via_lifecycle(&entries, &[], &Default::default());
            let converged = once.clone().unwrap_or_else(|| entries.clone());

            // FIXPOINT: a second convergence over the output is a no-op.
            prop_assert!(
                converge_queue_via_lifecycle(&converged, &[], &Default::default()).is_none(),
                "convergence is not a fixpoint:\n{entries:?}\n--- converged ---\n{converged:?}"
            );

            // NO-OP RE-EMIT: re-appending an already-present **artifact-shaped**
            // identity (bare `[#id]` reference or free-text line) to the converged
            // queue does not increase its converged head count — re-injection is
            // structurally absorbed. Identical `do [#id]` *directive* twins are
            // intentional "run it twice" (#queue-dedup-destroys-intentional-
            // duplicates), so a directive re-emit is excluded from this assertion;
            // its multiplication is the lawful authored behavior, not a dup bug.
            let storm_target = converged.iter().find_map(|e| match e {
                QueueEntry::Prompt(q) if head_shape(q) != HeadShape::Directive => Some(q.clone()),
                _ => None,
            });
            if let Some(first) = storm_target {
                let mut stormed = converged.clone();
                for _ in 0..3 {
                    stormed.push(QueueEntry::Prompt(first.clone()));
                }
                let restormed = converge_queue_via_lifecycle(&stormed, &converged, &Default::default())
                    .unwrap_or(stormed);
                let count_in = |v: &[QueueEntry], t: &str| {
                    v.iter()
                        .filter(|e| matches!(e, QueueEntry::Prompt(q) if q.text == t))
                        .count()
                };
                prop_assert!(
                    count_in(&restormed, &first.text) <= count_in(&converged, &first.text).max(1),
                    "re-emit storm of artifact-shaped {:?} must not multiply the identity\n--- converged ---\n{converged:?}\n--- restormed ---\n{restormed:?}",
                    first.text
                );
            }
        }
    }

    // ── #queuecruft: multi-line queue item boundaries ─────────────────────

    /// A column-zero paragraph after a list item starts a second queue head.
    /// Its immediately following blockquote stays with that bare head.
    #[test]
    fn column_zero_paragraph_after_list_item_is_a_distinct_head() {
        let body = concat!(
            "- Does the queue split free text after a list item?\n",
            "The terminal windows closed because a scope was left behind.\n",
            "> diagnostic detail\n",
        );
        let spans = parse_spans(body).unwrap();
        assert_eq!(spans.len(), 2, "{spans:?}");
        assert_eq!(
            spans[0].0,
            QueueEntry::Prompt(QueuePrompt::new(
                "Does the queue split free text after a list item?"
            ))
        );
        let QueueEntry::Prompt(prompt) = &spans[1].0 else {
            panic!("expected the bare paragraph as one prompt: {spans:?}");
        };
        assert_eq!(
            prompt.text,
            "The terminal windows closed because a scope was left behind.\n\
             > diagnostic detail"
        );
        assert!(prompt.multiline);
        assert_eq!(
            &body[spans[1].1.clone()],
            "The terminal windows closed because a scope was left behind.\n\
             > diagnostic detail\n"
        );
    }

    /// `#dupwrite2`: a one-line bare head (a row typed before its `- `, or a
    /// stale copy of one) renders as a list row (navigation headings are a
    /// later normalization). Rendered as a `---` prompt
    /// fence it read as a thematic break plus a setext H2 heading: measured on
    /// a session document 2026-11-24, where preflight's q-id admission
    /// rewrote two stale bare copies that way. Multi-line bare paragraphs, and
    /// a prompt the operator fenced in `---` themselves, keep their fence.
    #[test]
    fn dupwrite2_a_one_line_bare_head_renders_as_a_list_row_not_a_setext_fence() {
        let body = concat!(
            "- first row\n",
            "bare row typed before its list marker\n",
            "- last row\n",
        );
        let entries = parse(body).unwrap();
        assert_eq!(
            render(&entries),
            concat!(
                "- first row\n",
                "- bare row typed before its list marker\n",
                "- last row\n",
            )
        );
        let paragraph = concat!(
            "- first row\n",
            "The terminal windows closed because a scope was left behind.\n",
            "> diagnostic detail\n",
        );
        assert!(render(&parse(paragraph).unwrap()).contains(concat!(
            "---\n",
            "The terminal windows closed because a scope was left behind.\n",
            "> diagnostic detail\n",
            "---\n",
        )));
        let fenced = "- first row\n---\noperator fenced prompt\n---\n";
        assert_eq!(render(&parse(fenced).unwrap()), fenced);
    }

    /// `#dupwrite2`, the incident's path: duplicate-effect annotation
    /// re-rendered the queue body that held a stale one-line bare copy
    /// (agent-loop superproject commits df1dcf44c9 -> 313a3fa5c5). The copy
    /// stays a list row; no `---` pair is written around it.
    #[test]
    fn dupwrite2_effect_annotation_never_fences_a_one_line_bare_copy() {
        let body = concat!(
            "- 📥 I do like the pipe operator for commands as well.\n",
            "📥 [Declare lang](https://example.invalid/) looks interesting.\n",
            "- 📥 I do like the pipe operator for commands as well.\n",
        );
        let entries = parse(body).unwrap();
        let converged =
            converge_queue_via_lifecycle(&entries, &entries, &std::collections::HashSet::new())
                .expect("identical rows get effect ordinals");
        let rendered = render(&converged);
        assert!(!rendered.contains("---"), "{rendered}");
        assert!(
            rendered.contains("- 📥 [Declare lang](https://example.invalid/) looks interesting.\n"),
            "{rendered}"
        );
    }

    /// A terminal row with one retained-projection byte welded before its list
    /// marker must not be promoted by `#queuefreetextsplit`.  The canonical
    /// Response child proves that the line is generated terminal structure,
    /// and render heals the damaged prefix.
    #[test]
    fn welded_prefix_terminal_response_row_is_not_a_live_head() {
        let body = concat!(
            "- investigate neighboring corruption\n",
            "n- ### ~~follow up on the completed integration ⟦published⟧~~\n",
            "  - **Response [#r-099fd26894a1]**\n",
            "    - **Timestamp:** 2026-11-18T01:42:36.000Z\n",
            "    - **Summary:** The integration is complete.\n",
            "    - **Action items:** none\n",
            "    - **State:** Complete.\n",
            "- next live item\n",
        );

        let entries = parse(body).unwrap();
        let live = prompts(&entries)
            .iter()
            .map(|prompt| prompt.text.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            live,
            vec!["investigate neighboring corruption", "next live item"],
            "the welded terminal row must not dispatch: {entries:#?}"
        );
        assert!(entries.iter().any(|entry| {
            matches!(
                entry,
                QueueEntry::Completed(prompt)
                    if prompt.text == "follow up on the completed integration ⟦published⟧"
            )
        }));

        let healed = render(&entries);
        assert!(
            healed.contains("- ~~follow up on the completed integration ⟦published⟧~~\n"),
            "{healed}"
        );
        assert!(!healed.contains("n- ### ~~"), "{healed}");
        assert!(
            healed.contains("  - **Response [#r-099fd26894a1]**\n"),
            "{healed}"
        );
    }

    /// The positive Response-child witness keeps ordinary operator prose from
    /// being silently converted into a completed row.
    #[test]
    fn terminal_syntax_inside_bare_prose_stays_operator_work_without_response_child() {
        let body = concat!(
            "- first item\n",
            "n- ### ~~this is authored prose, not generated terminal structure~~\n",
        );
        let entries = parse(body).unwrap();
        assert!(matches!(entries[1], QueueEntry::Prompt(_)), "{entries:#?}");
    }

    /// Indented continuation (one or more lines, up to the next list marker or
    /// blank line) is also part of the item.
    #[test]
    fn indented_continuation_lines_belong_to_their_item_until_blank_or_marker() {
        let body = concat!(
            "- Investigate the flaky route test\n",
            "  it fails only under nextest\n",
            "    and only on the second run\n",
            "\n",
            "separate work after a blank line\n",
            "- next item\n",
        );
        let entries = parse(body).unwrap();
        assert_eq!(entries.len(), 3, "{entries:?}");
        assert_eq!(
            entries[0],
            QueueEntry::Prompt(QueuePrompt::new(
                "Investigate the flaky route test\n  it fails only under nextest\n    and only on the second run"
            ))
        );
        assert_eq!(
            entries[1],
            QueueEntry::Prompt(QueuePrompt {
                note: None,
                text: "separate work after a blank line".to_string(),
                // `#dupwrite2`: one line renders as a list row, not a fence.
                multiline: false,
                indent: 0,
                ordered_marker: None,
            })
        );
        assert_eq!(
            entries[2],
            QueueEntry::Prompt(QueuePrompt::new("next item"))
        );
    }

    #[test]
    fn terminal_tree_hard_wrap_is_not_a_separate_queue_head() {
        let body = concat!(
            "- In tsift.md session: • Blocked by hook\n",
            "  └ Session persistence continuation found fresh unresolved exchange work\n",
            "for /workspace/tasks/software/tsift.md after the previous cycle was committed.\n",
            "Continue THIS turn in-pane and persist it with agent-doc finalize.\n",
            "- next item\n",
        );
        let entries = parse(body).unwrap();
        assert_eq!(entries.len(), 2, "{entries:?}");
        assert_eq!(
            entries[0],
            QueueEntry::Prompt(QueuePrompt::new(concat!(
                "In tsift.md session: • Blocked by hook\n",
                "  └ Session persistence continuation found fresh unresolved exchange work\n",
                "for /workspace/tasks/software/tsift.md after the previous cycle was committed.\n",
                "Continue THIS turn in-pane and persist it with agent-doc finalize."
            )))
        );
        assert_eq!(
            entries[1],
            QueueEntry::Prompt(QueuePrompt::new("next item"))
        );
    }

    /// Id-backed directives never absorb continuation (the `#qfoldedhead` fold
    /// heal relies on that), and a line struck on its own keeps the residue below
    /// it separate so a completed item is never revived as live text. A strike
    /// that wraps the whole multi-line item reads back as one completed item.
    #[test]
    fn continuation_is_free_text_only_and_strike_wraps_the_whole_item() {
        let directive = parse("- do [#aaa]\n  explain the tradeoffs\n").unwrap();
        assert_eq!(directive.len(), 2);
        assert!(matches!(directive[1], QueueEntry::Freeform(_)));

        let struck_first_line = parse("- ~~done item~~\nresidue\n").unwrap();
        assert_eq!(
            struck_first_line,
            vec![
                QueueEntry::Completed(QueuePrompt::new("done item")),
                QueueEntry::Freeform("residue".to_string()),
            ]
        );

        let body = "- ~~wrapped item\n  second line~~\n";
        let wrapped = parse(body).unwrap();
        assert_eq!(
            wrapped,
            vec![QueueEntry::Completed(QueuePrompt::new(
                "wrapped item\n  second line"
            ))]
        );
        assert_eq!(render(&wrapped), body);
    }

    /// Reordering after promotion: the backlog mirror (`sync`/`prepend`) moves
    /// whole entries, so a multi-line item can never be separated from its
    /// continuation line by a later insertion.
    #[test]
    fn backlog_mirror_reorder_never_separates_an_item_from_its_continuation() {
        let body = concat!(
            "- do [#bbb]\n",
            "- Wrapped free-text item\n",
            "  second line of the same item\n",
            "- do [#ccc]\n",
        );
        let entries = parse(body).unwrap();
        for mode in [
            BacklogQueueSyncMode::Prepend,
            BacklogQueueSyncMode::Append,
            BacklogQueueSyncMode::Sync,
        ] {
            let synced = sync_backlog_into_queue(
                &entries,
                &["aaa".to_string(), "bbb".to_string(), "ccc".to_string()],
                mode,
            )
            .unwrap_or_else(|| entries.clone());
            let rendered = render(&synced);
            assert!(
                rendered.contains("- Wrapped free-text item\n  second line of the same item\n"),
                "{mode:?} separated the continuation: {rendered}"
            );
            assert_eq!(
                rendered.matches("second line of the same item").count(),
                1,
                "{mode:?}: {rendered}"
            );
        }
    }

    /// The overlay node enumerator and `parse_spans` must agree on the
    /// boundaries of a multi-line item (single segmentation truth).
    #[test]
    fn continuation_item_spans_match_markdown_ast_item_nodes() {
        let body = concat!(
            "- first free text\n",
            "bare second head\n",
            "- second item\n",
            "  indented continuation\n",
            "- do [#aaa]\n",
        );
        let doc = format!("<!-- agent:queue -->\n{body}<!-- /agent:queue -->\n");
        let body_start = doc.find('\n').unwrap() + 1;
        let nodes = agent_doc_markdown_ast::mutations::item_nodes(&doc, "queue").unwrap();
        let spans = parse_spans(body).unwrap();
        assert_eq!(nodes.len(), spans.len());
        for (node, (_, range)) in nodes.iter().zip(spans.iter()) {
            assert_eq!(node.item.start_byte - body_start, range.start);
            assert_eq!(node.item.end_byte - body_start, range.end);
        }
    }

    #[test]
    fn thematic_separator_does_not_hide_the_following_bare_head() {
        for separator in ["***", "___", "---"] {
            let body =
                format!("- first item\n{separator}\nsecond paragraph\n> detail\n- third item\n");
            let prompts = prompt_texts(&body);
            assert_eq!(
                prompts,
                vec![
                    "first item".to_string(),
                    "second paragraph\n> detail".to_string(),
                    "third item".to_string(),
                ],
                "separator {separator}: {body}"
            );
        }
    }

    use super::multiline_pasted_fixture::{ALPHA_HEAD, BETA_HEAD, QUEUE_BODY};

    fn prompt_texts(body: &str) -> Vec<String> {
        prompts(&parse(body).unwrap())
            .into_iter()
            .map(|prompt| prompt.text.clone())
            .collect()
    }

    /// `#multilinequeuehead` (live, agent-doc-bugs.md 2026-10-12): two pasted
    /// reports, each a title line plus a fenced log behind a `---` separator.
    /// The `---` pair wrapped the first report; the second report, with no
    /// closing `---`, was inert `Freeform`, so it never became a head and
    /// `queue claim` / `queue brief` rejected it.
    #[test]
    fn multilinequeuehead_each_pasted_block_is_its_own_head() {
        assert_eq!(
            prompt_texts(QUEUE_BODY),
            vec![
                "🚧 do [#open1]".to_string(),
                ALPHA_HEAD.to_string(),
                BETA_HEAD.to_string(),
                "do [#open2]".to_string(),
            ]
        );
        // Render normalizes both heads to the canonical `---` wrapper, and the
        // rendered queue segments into the same heads (no fold on re-parse).
        let rendered = render(&parse(QUEUE_BODY).unwrap());
        assert_eq!(prompt_texts(&rendered), prompt_texts(QUEUE_BODY));
    }

    /// `#multilinequeuehead`: the Markdown-AST overlay is the node model that
    /// strike / claim / consume address; it must enumerate the same heads.
    #[test]
    fn multilinequeuehead_overlay_enumerates_the_same_heads() {
        let doc = format!("<!-- agent:queue -->\n{QUEUE_BODY}<!-- /agent:queue -->\n");
        let nodes = agent_doc_markdown_ast::mutations::item_nodes(&doc, "queue").unwrap();
        let live: Vec<String> = nodes
            .iter()
            .filter(|node| !node.item.struck)
            .map(|node| node.item.text.trim().to_string())
            .collect();
        assert_eq!(live, prompt_texts(QUEUE_BODY));
        let beta = nodes
            .iter()
            .find(|node| node.item.text.starts_with("beta.md issue"))
            .unwrap();
        assert_eq!(
            &doc[beta.item.start_byte..beta.item.end_byte],
            format!("{BETA_HEAD}\n")
        );
        // The pasted log quotes `do [#nextitem]`; only a head's first line can
        // name its id, so the report stays a free-text node.
        let alpha = nodes
            .iter()
            .find(|node| node.item.text.contains("alpha.md issue"))
            .unwrap();
        assert!(!alpha.item.explicit_id, "{alpha:?}");
        assert_ne!(alpha.item.id, "nextitem");
    }

    /// A report pasted directly beneath another multi-line item, with no
    /// separator at all, is still its own head, both after a live head behind
    /// an unpaired leading `---` and after a completed `~~~done` fence.
    #[test]
    fn multilinequeuehead_block_pasted_directly_beneath_is_not_folded() {
        let unpaired = concat!(
            "- do [#x]\n",
            "---\n",
            "alpha.md issue\n",
            "```\n",
            "log a\n",
            "```\n",
            "beta.md issue\n",
            "```\n",
            "log b\n",
            "```\n",
        );
        assert_eq!(
            prompt_texts(unpaired),
            vec![
                "do [#x]",
                "alpha.md issue\n```\nlog a\n```",
                "beta.md issue\n```\nlog b\n```",
            ]
        );
        let entries = parse(unpaired).unwrap();
        assert!(
            !entries
                .iter()
                .any(|entry| matches!(entry, QueueEntry::Freeform(_))),
            "the leading `---` belongs to the head it introduces: {entries:?}"
        );

        let after_done = concat!(
            "~~~done\n",
            "alpha.md issue\n",
            "```\n",
            "log a\n",
            "```\n",
            "~~~\n",
            "beta.md issue\n",
            "```\n",
            "log b\n",
            "```\n",
            "- do [#x]\n",
        );
        let entries = parse(after_done).unwrap();
        assert!(matches!(&entries[0], QueueEntry::Completed(p) if p.multiline));
        assert_eq!(
            prompt_texts(after_done),
            vec!["beta.md issue\n```\nlog b\n```", "do [#x]"]
        );
    }

    /// A `---` line inside a pasted log never closes a bare `---` fence.
    #[test]
    fn multilinequeuehead_separator_inside_pasted_log_does_not_close_fence() {
        let body = concat!(
            "---\n",
            "alpha.md issue\n",
            "```\n",
            "log a\n",
            "---\n",
            "log b\n",
            "```\n",
            "---\n",
            "- do [#x]\n",
        );
        assert_eq!(
            prompt_texts(body),
            vec!["alpha.md issue\n```\nlog a\n---\nlog b\n```", "do [#x]"]
        );
    }

    /// The head boundary needs an introduction and a clean end: trailing prose
    /// after the fence keeps the legacy shapes (`#qfreetext-sep`) in charge.
    #[test]
    fn multilinequeuehead_trailing_prose_keeps_the_qfreetext_sep_shape() {
        let body = concat!(
            "~~~done\n",
            "old report\n",
            "~~~\n",
            "alpha.md issue\n",
            "```\n",
            "log a\n",
            "```\n",
            "please look at this\n",
            "---\n",
        );
        assert_eq!(
            prompt_texts(body),
            vec!["alpha.md issue\n```\nlog a\n```\nplease look at this"]
        );
    }

    #[test]
    fn operator_action_projection_links_queue_and_open_todo_without_hiding_worker_state() {
        let body = "- 🚧 sdk-demo.md queue annotation fix\n- another task\n";
        let id = "subagent-operator-request-sdk-demo".to_string();
        let actions = vec![("sdk-demo.md queue annotation fix".to_string(), id.clone())];
        let open = std::collections::HashSet::from([id.clone()]);
        let (projected, _) = project_prompt_operator_actions(body, &actions, &open)
            .unwrap()
            .expect("annotation added");
        assert_eq!(
            projected,
            "- ### 🙋🚧 sdk-demo.md queue annotation fix [#subagent-operator-request-sdk-demo]\n- another task\n"
        );
        let (cleared, _) =
            project_prompt_operator_actions(&projected, &[], &std::collections::HashSet::new())
                .unwrap()
                .expect("completed todo clears annotation");
        assert_eq!(
            cleared,
            "- ### 🚧 sdk-demo.md queue annotation fix [#subagent-operator-request-sdk-demo]\n- another task\n"
        );
    }

    /// An operator-action projection appends a secondary request id. The
    /// fail-closed projection guard must continue to recognize the first id as
    /// the tracked work node rather than deleting both ids during comparison.
    #[test]
    fn operator_action_projection_preserves_the_primary_tracked_id() {
        let body = "- do [#apipendingorphans]\n";
        let request = "subagent-operator-request-pending-rows".to_string();
        let actions = vec![("do [#apipendingorphans]".to_string(), request.clone())];
        let open = std::collections::HashSet::from([request]);

        let (projected, reparsed) = project_prompt_operator_actions(body, &actions, &open)
            .unwrap()
            .expect("tracked row receives operator-action projection");

        assert_eq!(
            projected,
            "- ### 🙋 do [#apipendingorphans] [#subagent-operator-request-pending-rows]\n"
        );
        assert_eq!(
            tracked_prompt_ids_by_entry(&reparsed),
            vec![Some("apipendingorphans".to_string())]
        );
    }

    /// agent-doc-bugs.md 2026-11-05 (`#dupetags`): a row carrying TWO open
    /// request ids gained one more copy of a request annotation on every
    /// closeout replay (19 copies of each on `do [#activesummaryurl]`),
    /// because the "already present" check read only the LAST trailing
    /// annotation. Preflight (no closeout actions) also read only that last
    /// id, so once it closed the row lost `🙋` while the other request was
    /// still open. Projection must be idempotent, keep `🙋` while any of the
    /// row's request ids is open, and collapse an existing duplicate run.
    #[test]
    fn operator_action_projection_with_two_requests_is_idempotent_and_collapses_duplicates() {
        let file = "subagent-operator-request-activeurl-file-ijpl".to_string();
        let wrap = "subagent-operator-request-activeurl-wrap-decision".to_string();
        let body = "- do [#activesummaryurl]\n- another task\n";
        let actions = vec![
            ("do [#activesummaryurl]".to_string(), file.clone()),
            ("do [#activesummaryurl]".to_string(), wrap.clone()),
        ];
        let open = std::collections::HashSet::from([file.clone(), wrap.clone()]);
        let expected =
            format!("- ### 🙋 do [#activesummaryurl] [#{file}] [#{wrap}]\n- another task\n");

        let (projected, _) = project_prompt_operator_actions(body, &actions, &open)
            .unwrap()
            .expect("both requests are projected");
        assert_eq!(projected, expected);
        // Closeout replays carry the same actions again; nothing changes.
        assert!(
            project_prompt_operator_actions(&projected, &actions, &open)
                .unwrap()
                .is_none(),
            "a closeout replay must not append the request ids again"
        );
        // Preflight maintenance (no closeout actions) keeps both ids and `🙋`.
        assert!(
            project_prompt_operator_actions(&projected, &[], &open)
                .unwrap()
                .is_none(),
            "preflight must keep a row whose request ids are all open"
        );

        // One request answered: the other still holds `🙋`.
        let only_file = std::collections::HashSet::from([file.clone()]);
        let still_waiting = project_prompt_operator_actions(&projected, &[], &only_file)
            .unwrap()
            .map(|(text, _)| text)
            .unwrap_or_else(|| projected.clone());
        assert!(
            still_waiting.starts_with("- ### 🙋 do [#activesummaryurl]"),
            "an open request must keep `🙋`: {still_waiting}"
        );

        // An existing duplicate run collapses to one copy of each id through
        // the ordinary preflight projection.
        let mut duplicated = "- ### 🙋 do [#activesummaryurl]".to_string();
        for _ in 0..19 {
            duplicated.push_str(&format!(" [#{file}] [#{wrap}]"));
        }
        duplicated.push_str("\n- another task\n");
        let (collapsed, _) = project_prompt_operator_actions(&duplicated, &[], &open)
            .unwrap()
            .expect("duplicate request annotations collapse");
        assert_eq!(collapsed, expected);
        // Without `🙋` (after it was wrongly dropped) the duplicates still collapse
        // and the open request restores `🙋`.
        let unmarked = duplicated.replacen("🙋 ", "", 1);
        let (restored, _) = project_prompt_operator_actions(&unmarked, &[], &open)
            .unwrap()
            .expect("an unmarked duplicate run is repaired");
        assert_eq!(restored, expected);
    }

    #[test]
    fn operator_action_projection_preserves_multiline_transcript_and_following_rows() {
        let body = concat!(
            "- ### ☑️ [#subagent:release#9] release + publish [#q-release] ⟦published⟧\n",
            "- agent-doc issues in sdk-release.md\n",
            "  - 🚧 [#subagent:intro#1] >-\n",
            "    > /agent-doc with no file uses the claimed document. I'll admit that session and follow its 4:59 PM\n",
            "     cycle.\n",
            "\n",
            "     ◈ Explored 4 files, 3 searches, called 3 tools, ran 4 commands\n",
            "\n",
            "     /agent-doc did not start a session cycle. Connected admission failed three times, so no document was 5:01 PM\n",
            "     read or updated.\n",
            "\n",
            "     agent_doc_admit returned ok: false each time: the document actor did not answer within 5\n",
            "     seconds.\n",
            "\n",
            "     Rerun /agent-doc after that handoff finishes.\n",
            "- agent-doc issues in sdk-dev.md\n",
            "  - 🚧 [#subagent:timeout#1] timed out waiting for project controller response\n",
        );
        let entries = parse(body).unwrap();
        let QueueEntry::Prompt(transcript) = &entries[2] else {
            panic!("expected the transcript to remain one multiline queue row: {entries:?}");
        };
        let queue_item =
            agent_doc_document::queue_projection::operator_request_origin_item(&transcript.text);
        let id = "subagent-operator-request-sdk-intro-commit".to_string();
        let failure_id = "subagent-operator-request-connected-admission-persist".to_string();
        let actions = vec![
            (queue_item, id.clone()),
            (
                "/agent-doc did not start a session cycle. Connected admission failed three times, so no document was 5:01 PM".to_string(),
                failure_id.clone(),
            ),
        ];
        let open = std::collections::HashSet::from([id.clone(), failure_id.clone()]);

        let (projected, reparsed) = project_prompt_operator_actions(body, &actions, &open)
            .unwrap()
            .expect("the transcript row receives the operator-action link");

        assert_eq!(reparsed.len(), entries.len());
        assert!(
            projected.contains(&format!("cycle. [#{id}]")),
            "{projected}"
        );
        assert!(
            projected.contains(&format!(
                "     /agent-doc did not start a session cycle. Connected admission failed three times, so no document was 5:01 PM [#{failure_id}]\n"
            )),
            "the inferred prompt must keep its source indentation and avoid a synthetic bullet or lifecycle marker: {projected}"
        );
        assert!(projected.contains("- agent-doc issues in sdk-dev.md\n"));
        assert!(projected.contains(
            "  - 🚧 [#subagent:timeout#1] timed out waiting for project controller response\n"
        ));
        assert!(
            project_prompt_operator_actions(&projected, &actions, &open)
                .unwrap()
                .is_none(),
            "the source-preserving inferred-row projection must be idempotent"
        );
    }

    #[test]
    fn marker_projection_still_rejects_real_tracked_id_movement() {
        let before = parse("- do [#alpha]\n").unwrap();
        let after = parse("- do [#beta]\n").unwrap();
        let error = validate_in_progress_marker_projection(&before, &after).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("moved or buried a tracked [#id] row"),
            "{error:#}"
        );
    }

    #[test]
    fn operator_action_projection_reserves_automatic_annotations_for_request_ids() {
        let body = "- Decide the ordinary tracked item\n";
        let entries = parse(body).unwrap();
        let ordinary_id = "ordinary-work-id".to_string();
        let actions = vec![(
            "Decide the ordinary tracked item".to_string(),
            ordinary_id.clone(),
        )];
        let open = std::collections::HashSet::from([ordinary_id]);

        assert!(
            set_prompt_operator_actions(&entries, &actions, &open).is_none(),
            "ordinary tracked ids must not become decision annotations"
        );
    }

    /// agent-doc-bugs.md 2026-11-03: every tracked-work closeout failed with
    /// "queue in-progress marker projection moved or buried a tracked [#id]
    /// row" because the open-Todo gate projected `🙋` onto this waiting-item
    /// row and the validator's identity read `🙋 [#id] work` as the legacy
    /// request-id prefix, i.e. as free text.
    #[test]
    fn operator_action_glyph_on_a_waiting_item_keeps_its_tracked_id() {
        let work = "[#vscodecodersmoke] Run scripts/vscode-remote-smoke.py on a real Coder workspace (procedure in runbooks/coder-workspace.md): install, register, remote extension host, tmux attach, remoteName, layout sync; then update the VS Code on Coder status cell in editors/SPEC.md section 13. <!-- agent-doc:waiting-item -->";
        let group = "- ### Waiting on you \u{2014} answer by adding a child line under an item <!-- agent-doc:waiting-on-you -->\n";
        let before = format!("{group}  - {work}\n");
        let after = format!("{group}  - \u{1f64b} {work}\n");
        validate_in_progress_marker_projection(&parse(&before).unwrap(), &parse(&after).unwrap())
            .expect("the operator-action glyph is projection, not a new identity");

        let open = std::collections::HashSet::from(["vscodecodersmoke".to_string()]);
        let (projected, _) = project_prompt_operator_actions(&before, &[], &open)
            .expect("an open Todo gate projects without burying its row")
            .expect("the open Todo gate is projected");
        assert_eq!(projected, after);

        // Its operator-request sibling under the same group projects through
        // the same gate without being buried either.
        let request = "[#subagent-operator-request-vscode-coder-workspace] Provide a real Coder workspace/project/session-document context for #vscodecodersmoke <!-- agent-doc:waiting-item -->";
        let before = format!("{group}  - {request}\n");
        let open = std::collections::HashSet::from([
            "subagent-operator-request-vscode-coder-workspace".to_string(),
        ]);
        let (projected, _) = project_prompt_operator_actions(&before, &[], &open)
            .expect("an open operator-request gate projects without burying its row")
            .expect("the open operator-request gate is projected");
        assert_eq!(projected, format!("{group}  - \u{1f64b} {request}\n"));
    }

    /// sdk-dev.md 2026-11-03: the captured-finalize tracked-work replay and
    /// queue maintenance rewrote this answered waiting item forever. With the
    /// closeout's operator action, the projection ADDED `🙋` to the bare row
    /// and REMOVED it from the glyph row: a waiting item's identity was read
    /// from its operator-action ids, which only parse behind `🙋`, so the two
    /// renderings took different branches. Every pass must reach one fixed
    /// point whichever rendering it starts from.
    #[test]
    fn answered_waiting_item_operator_action_projection_is_idempotent() {
        let group = "- ### Waiting on you <!-- agent-doc:waiting-on-you -->\n";
        let subtree = concat!(
            "  - Before 2026-12-02T14:24:21Z, log in to desktop Unity Hub so the cachyos-unity-2022 runner Unity Personal license can be renewed, or provide a self-renewing license (Pro/Plus serial or floating license server) <!-- agent-doc:waiting-item --> [#tdunityrunner20261202] ⟦effect:2⟧ [#subagent-operator-request-unity-runner-license]\n",
            "    - **Response [#r-6b754fc3918c]**\n",
            "      - **Timestamp:** 2026-11-04T01:03:30.000Z\n",
            "      - **Summary:** **Deferred:** the operator logs in to desktop Unity Hub before 2026-12-02T14:24:21Z, or provides a self-renewing license (Pro/Plus serial or floating license server). Log in to desktop Unity Hub before 2026-12-02T14:24:21Z so the cachyos-unity-2022 runner Unity Personal license renews, or provide a self-renewing license (Pro/Plus serial or floating license server).\n",
            "      - **State:** Waiting on operator input.\n",
            "      - **Guidance:** More work remains. Keep this tree and answer the operator request below.\n",
            "      - **Choices:**\n",
            "        - **Request**: [#subagent-operator-request-unity-runner-license]\n",
            "        - **Log in to desktop Unity Hub**: sign in before 2026-12-02T14:24:21Z so the cachyos-unity-2022 Unity Personal license can be renewed.\n",
            "        - **Provide a self-renewing license**: supply a Pro/Plus serial or a floating license server so the runner can renew without a desktop Unity Hub login.\n",
            "    - **Response:** Before 2026-12-02T14:24:21Z, log in to desktop Unity Hub so the cachyos-unity-2022 runner Unity Personal license can be renewed, or provide a self-renewing license (Pro/Plus serial or floating license server) <!-- agent-doc:waiting-metadata -->\n",
            "      - **Question:** What decision or completion result should be recorded? <!-- agent-doc:waiting-metadata -->\n",
            "      - **Next actions:** <!-- agent-doc:waiting-metadata -->\n",
            "        - **Action:** Before 2026-12-02T14:24:21Z, log in to desktop Unity Hub so the cachyos-unity-2022 runner Unity Personal license can be renewed, or provide a self-renewing license (Pro/Plus serial or floating license server) <!-- agent-doc:waiting-metadata -->\n",
            "    - 📥 Complete the remaining work for the parent item.\n",
        );
        let bare = format!("{group}{subtree}");
        let glyph = bare.replacen("  - Before", "  - \u{1f64b} Before", 1);
        assert_ne!(bare, glyph);
        let queue_item = "Before 2026-12-02T14:24:21Z, log in to desktop Unity Hub so the cachyos-unity-2022 runner Unity Personal license can be renewed, or provide a self-renewing license (Pro/Plus serial or floating license server) <!-- agent-doc:waiting-item --> [#tdunityrunner20261202] \u{27e6}effect:2\u{27e7}";
        let request = "subagent-operator-request-unity-runner-license";
        let open = std::collections::HashSet::from([
            "tdunityrunner20261202".to_string(),
            request.to_string(),
        ]);
        let with_action = vec![(queue_item.to_string(), request.to_string())];
        let project = |body: &str, actions: &[(String, String)]| {
            project_prompt_operator_actions(body, actions, &open)
                .unwrap()
                .map_or_else(|| body.to_string(), |(projected, _)| projected)
        };
        let mut fixed_points = Vec::new();
        for actions in [with_action.as_slice(), &[]] {
            for start in [&bare, &glyph] {
                let once = project(start, actions);
                assert_eq!(
                    project(&once, actions),
                    once,
                    "a second pass must not rewrite the row (actions={})",
                    actions.len()
                );
                fixed_points.push(once);
            }
        }
        assert!(
            fixed_points.windows(2).all(|pair| pair[0] == pair[1]),
            "replay and maintenance must agree on one rendering: {:#?}",
            fixed_points
                .iter()
                .map(|body| body
                    .lines()
                    .nth(1)
                    .unwrap_or_default()
                    .chars()
                    .take(16)
                    .collect::<String>())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn waiting_todo_mirror_is_gated_by_its_open_todo_and_never_becomes_run_work() {
        let id = "yeja".to_string();
        let entries = parse(concat!(
            "- [#yeja] Choose the project-root policy. <!-- agent-doc:waiting-item -->\n",
            "  - ~~**Response:** Choose the project-root policy. <!-- agent-doc:waiting-metadata -->~~\n",
        ))
        .unwrap();
        let open = std::collections::HashSet::from([id.clone()]);
        let annotated = set_prompt_operator_actions(&entries, &[], &open)
            .expect("the binary waiting mirror must carry the open Todo gate");
        let rendered = render(&annotated);
        assert!(
            rendered.starts_with("- 🙋 [#yeja] Choose the project-root policy."),
            "{rendered}"
        );
        let live = prompts(&annotated);
        assert!(
            live.is_empty(),
            "the open Todo gate is not agent work: {live:?}"
        );
        let QueueEntry::Prompt(parent) = &annotated[0] else {
            panic!("waiting Todo parent must remain live");
        };
        assert_eq!(
            agent_doc_document::queue_projection::operator_action_ids(&parent.text),
            vec![id]
        );
        assert!(
            !rendered.contains("Complete the remaining work for the parent item."),
            "an open Todo cannot be converted into runnable agent work: {rendered}"
        );
    }

    #[test]
    fn legacy_waiting_metadata_never_projects_as_queue_work() {
        let body = concat!(
            "- 📥 [#tdunityrunner20261202] Renew the Unity license. <!-- agent-doc:waiting-item -->\n",
            "  - 📥 **Response:** Before 2026-12-02T14:24:21Z, log in to desktop Unity Hub so the cachyos-unity-2022 runner Unity Personal license can be renewed, or provide a self-renewing license (Pro/Plus serial or floating license server) <!-- agent-doc:waiting-metadata -->\n",
            "    - 📥 **Next actions:** <!-- agent-doc:waiting-metadata -->\n",
            "      - 📥 **Action:** Renew the license. <!-- agent-doc:waiting-metadata -->\n",
            "        - I renewed the license; verify the runner.\n",
        );
        let entries = parse(body).unwrap();
        assert_eq!(
            entries
                .iter()
                .filter(|entry| matches!(entry, QueueEntry::Freeform(_)))
                .count(),
            3,
            "all binary-owned metadata rows stay inert: {entries:#?}"
        );

        let rows = crate::queue_projection::queue_prompt_projection_rows(body, &entries);
        assert_eq!(
            rows.len(),
            2,
            "only the waiting item and operator reply project: {rows:#?}"
        );
        assert!(
            rows.iter()
                .all(|row| !row.text.contains("Before 2026-12-02T14:24:21Z")
                    && !row.text.contains("**Next actions:**")
                    && !row.text.contains("**Action:** Renew the license.")),
            "generated response structure must never project as work: {rows:#?}"
        );
        assert!(
            rows.iter().any(|row| row
                .text
                .contains("I renewed the license; verify the runner.")),
            "the operator-authored child remains actionable: {rows:#?}"
        );
    }

    /// `#barereplymarker`: inside a waiting packet the bare trailing `▫️` is
    /// the generated rows' only ownership mark and keeps them inert; the same
    /// glyph on an operator-typed row (outside a packet, or unlabeled under
    /// the item) never makes that row binary-owned.
    #[test]
    fn bare_reply_glyph_is_inert_only_on_generated_packet_rows() {
        let body = concat!(
            "- Waiting on you <!-- agent-doc:waiting-on-you -->\n",
            "  - [#pick] Pick a port. <!-- agent-doc:waiting-item -->\n",
            "    - **Next:** you — answer: Which port? (evidence: Question) ▫️\n",
            "    - **Response:** Pick a port. ▫️\n",
            "      - **Question:** Which port? ▫️\n",
            "    - use 8080 ▫️\n",
            "- fix the flaky test ▫️\n",
            "- **Response:** an operator note ▫️\n",
        );
        let entries = parse(body).unwrap();
        for (index, needle) in [
            "**Next:** you",
            "**Response:** Pick a port.",
            "**Question:** Which port?",
        ]
        .into_iter()
        .map(|needle| {
            (
                entries
                    .iter()
                    .position(|entry| render(std::slice::from_ref(entry)).contains(needle))
                    .unwrap(),
                needle,
            )
        }) {
            assert!(
                matches!(entries[index], QueueEntry::Freeform(_)),
                "generated row stays inert: {needle}"
            );
            assert!(crate::waiting_packet::is_agent_doc_reply_entry(
                &entries, index
            ));
        }
        let texts = entries
            .iter()
            .filter_map(prompt_of)
            .map(|prompt| prompt.text.as_str())
            .collect::<Vec<_>>();
        assert!(texts.contains(&"use 8080 ▫️"), "{texts:#?}");
        assert!(texts.contains(&"fix the flaky test ▫️"), "{texts:#?}");
        assert!(
            texts.contains(&"**Response:** an operator note ▫️"),
            "{texts:#?}"
        );
        let runnable = executable_prompt_indexes(&entries)
            .into_iter()
            .filter_map(|index| prompt_of(&entries[index]))
            .map(|prompt| prompt.text.as_str())
            .collect::<Vec<_>>();
        assert!(runnable.contains(&"fix the flaky test ▫️"), "{runnable:#?}");
        assert!(
            runnable.contains(&"**Response:** an operator note ▫️"),
            "{runnable:#?}"
        );
        let item = entries
            .iter()
            .position(|entry| render(std::slice::from_ref(entry)).contains("[#pick]"))
            .unwrap();
        assert!(
            crate::waiting_packet::has_operator_reply(&entries, item),
            "an operator answer ending in the glyph is still the operator's answer"
        );
        assert_eq!(render(&entries), body, "every byte survives parse/render");
    }

    /// `#responserowclaim`: a generated Next, Question, Response, or Action
    /// row under the Waiting-on-you root is not a queue head. Text after the
    /// glyph, including a minted `[#q-…]`, does not make it claimable, and
    /// admission does not append anything further.
    #[test]
    fn generated_reply_rows_under_the_waiting_root_are_not_queue_heads() {
        let body = concat!(
            "- ### Waiting on you <!-- agent-doc:waiting-on-you -->\n",
            "    - 📥 **Next:** you — answer: Which port? (evidence: subagent:tcoreproof-moot#1) ▫️ [#q-bfc40eeaae02]\n",
            "    - 📥 **Question:** Which port? ▫️ [#q-095ecb037967]\n",
            "    - **Response:** Pick a port. ▫️ [#q-aaaaaaaaaaaa]\n",
            "      - **Next actions:** ▫️\n",
            "        - 📥 **Action:** Pick a port. ▫️\n",
            "          - use 8080\n",
            "- fix the flaky test ▫️\n",
            "- **Response:** an operator note ▫️\n",
        );
        let entries = parse(body).unwrap();
        for needle in [
            "**Next:**",
            "**Question:**",
            "**Response:** Pick",
            "**Action:**",
        ] {
            let index = entries
                .iter()
                .position(|entry| render(std::slice::from_ref(entry)).contains(needle))
                .unwrap_or_else(|| panic!("missing {needle}"));
            assert!(
                matches!(entries[index], QueueEntry::Freeform(_)),
                "{needle} stays inert: {:?}",
                entries[index]
            );
            assert!(crate::waiting_packet::is_agent_doc_reply_entry(
                &entries, index
            ));
        }
        let runnable = executable_prompt_indexes(&entries)
            .into_iter()
            .filter_map(|index| prompt_of(&entries[index]))
            .map(|prompt| prompt.text.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            runnable,
            vec![
                "use 8080",
                "fix the flaky test ▫️",
                "**Response:** an operator note ▫️"
            ],
            "{runnable:#?}"
        );

        let doc = format!("<!-- agent:queue id=\"main\" -->\n{body}<!-- /agent:queue -->\n");
        let heads = crate::queue_continuation::live_queue_head_texts(&doc).expect("queue");
        assert!(
            heads.iter().all(|head| !head.contains("**Next:**")
                && !head.contains("**Question:**")
                && !head.contains("**Action:**")
                && !head.contains("Pick a port")),
            "queue claim must not offer generated rows: {heads:#?}"
        );
        let all_heads = crate::queue_continuation::all_queue_head_texts(&doc).expect("queues");
        assert_eq!(all_heads, heads);

        let projected = crate::prompt_identity::project(&doc, "fixture");
        let admitted = projected
            .assignments
            .iter()
            .map(|assignment| assignment.source_text.as_str())
            .collect::<Vec<_>>();
        assert!(
            admitted.iter().all(|text| !text.contains("**Next:**")
                && !text.contains("**Question:**")
                && !text.contains("**Action:**")
                && !text.contains("Pick a port")),
            "admission must not mint a generated row: {admitted:#?}"
        );
        for needle in [
            "**Next:** you — answer: Which port? (evidence: subagent:tcoreproof-moot#1) ▫️ [#q-bfc40eeaae02]",
            "**Question:** Which port? ▫️ [#q-095ecb037967]",
            "**Response:** Pick a port. ▫️ [#q-aaaaaaaaaaaa]",
            "**Action:** Pick a port. ▫️",
        ] {
            assert!(
                projected.content.contains(needle),
                "project must not append after the glyph: {needle}\n{}",
                projected.content
            );
        }

        let cleaned = agent_doc_markdown_ast::overlay::normalize_agent_doc_reply_rows(
            &agent_doc_markdown_ast::overlay::normalize_generated_response_lifecycle_markers(
                &projected.content,
            ),
        );
        for label in [
            "**Next:**",
            "**Question:**",
            "**Response:** Pick",
            "**Action:**",
        ] {
            let row = cleaned
                .lines()
                .find(|line| line.contains(label))
                .unwrap_or_else(|| panic!("missing {label}"));
            assert!(row.trim_end().ends_with("▫️"), "{row}");
            assert!(!row.contains('📥'), "{row}");
            assert!(!row.contains("[#q-"), "{row}");
        }
        assert!(cleaned.contains("- use 8080\n") || cleaned.contains("use 8080 [#q-"));
        assert!(cleaned.contains("fix the flaky test ▫️"));
        let operator = cleaned
            .lines()
            .find(|line| line.contains("an operator note"))
            .unwrap();
        assert!(
            operator.contains("**Response:** an operator note ▫️"),
            "a top-level operator row is not rewritten as a packet row: {operator}"
        );
    }

    #[test]
    fn canonical_reply_marker_is_inert_but_operator_glyph_row_remains_runnable() {
        let body = concat!(
            "- **Response:** Choose a target. ▫️ <!-- agent-doc:reply -->\n",
            "- **Timestamp:** 2026-11-03T10:00-05:00 ▫️ <!-- agent-doc:reply -->\n",
            "- ▫️ operator-authored choice\n",
        );
        let entries = parse(body).unwrap();
        let executable = executable_prompt_indexes(&entries);
        assert_eq!(executable.len(), 1, "{entries:#?}");
        let prompt = prompt_of(&entries[executable[0]]).expect("operator row stays a prompt");
        assert_eq!(prompt.text, "▫️ operator-authored choice");

        let rendered = render(&entries);
        assert!(
            rendered.contains("- ▫️ operator-authored choice\n"),
            "operator-authored glyph content stays byte-stable: {rendered}"
        );
    }

    #[test]
    fn waiting_answer_edges_select_only_the_durable_todo_node() {
        let id = "yeja".to_string();
        let body = concat!(
            "- ### Waiting on you <!-- agent-doc:waiting-on-you -->\n",
            "  - 🙋 [#yeja] Choose the project-root policy. <!-- agent-doc:waiting-item -->\n",
            "    - ~~**Response:** Choose the project-root policy. <!-- agent-doc:waiting-metadata -->~~\n",
            "      - ~~**Summary:** Choose policy. <!-- agent-doc:waiting-metadata -->~~\n",
            "      - ~~**Next actions:** <!-- agent-doc:waiting-metadata -->~~\n",
            "        - ~~**Action:** Choose policy. <!-- agent-doc:waiting-metadata -->~~\n",
            "          - pick: a + b\n",
            "      - ~~**Next actions:** <!-- agent-doc:waiting-metadata -->~~\n",
            "        - ~~**Action:** Clean the live buffer. <!-- agent-doc:waiting-metadata -->~~\n",
            "          - ~/.agent-doc/live-buffer: delete\n",
        );
        let entries = parse(body).unwrap();
        assert!(
            waiting_item_has_operator_reply(&entries, 1),
            "live children must parse as response evidence: {entries:#?}"
        );
        let QueueEntry::Prompt(initial_parent) = &entries[1] else {
            panic!("waiting parent");
        };
        assert!(
            !agent_doc_document::queue_projection::has_lifecycle_marker(&initial_parent.text),
            "operator gate is not a started worker attempt: {}",
            initial_parent.text
        );
        let open = std::collections::HashSet::from([id.clone()]);
        let selected = set_prompt_operator_actions(&entries, &[], &open)
            .expect("the operator answer removes the pre-answer gate");

        let executable = executable_prompt_indexes(&selected);
        assert_eq!(
            executable,
            vec![1],
            "answer edges are never work nodes: {selected:#?}\n{}",
            render(&selected)
        );
        let head = lineage_claim_text(&selected, executable[0]).unwrap();
        assert!(
            head.starts_with("[#yeja] Choose the project-root policy."),
            "{head}"
        );
        assert!(!head.contains("pick: a + b"), "{head}");
        assert!(!head.contains("live-buffer"), "{head}");
        assert_eq!(
            crate::queue_claim::claim_identity(&head),
            agent_doc_element_queue::QueueItemIdentity::Id(id.clone())
        );

        let packet = prompt_context_packet_at(&selected, executable[0]).unwrap();
        assert_eq!(packet.origin.item_id.as_deref(), Some(id.as_str()));
        assert_eq!(
            packet.decision_evidence,
            ["pick: a + b", "~/.agent-doc/live-buffer: delete"]
        );
        assert_eq!(
            packet.producer.kind,
            agent_doc_prompt_context::lineage::PromptProducerKind::Operator
        );

        // Starting the selected attempt must not retire the selector while its
        // durable Todo remains open. It returns to an explicit waiting state.
        let mut started = selected.clone();
        let QueueEntry::Prompt(parent) = &mut started[1] else {
            panic!("waiting item stays live");
        };
        parent.text = agent_doc_document::queue_projection::apply_lifecycle_marker(
            &parent.text,
            agent_doc_document::queue_projection::QueueLifecycleMarker::Reported,
        );
        let waiting = set_prompt_operator_actions(&started, &[], &open)
            .expect("open Todo restores the explicit operator gate");
        let QueueEntry::Prompt(parent) = &waiting[1] else {
            panic!("open Todo must not strike its run selector");
        };
        assert!(
            agent_doc_document::queue_projection::operator_action_ids(&parent.text).contains(&id)
        );
        assert!(executable_prompt_indexes(&waiting).is_empty());
    }

    #[test]
    fn unanswered_waiting_item_is_not_executable_queue_work() {
        let entries = parse(concat!(
            "- ### Waiting on you <!-- agent-doc:waiting-on-you -->\n",
            "  - [#yeja] Choose the project-root policy. <!-- agent-doc:waiting-item -->\n",
            "    - ~~**Response:** Choose policy. <!-- agent-doc:waiting-metadata -->~~\n",
            "      - ~~**Next actions:** <!-- agent-doc:waiting-metadata -->~~\n",
            "        - ~~**Action:** Choose policy. <!-- agent-doc:waiting-metadata -->~~\n",
        ))
        .unwrap();

        assert!(
            executable_prompt_indexes(&entries).is_empty(),
            "an unanswered generated waiting selector is not executable: {entries:#?}"
        );
    }

    #[test]
    fn inert_plain_group_closes_with_its_completed_leaves() {
        let entries = parse(
            "- Recent-run affordances\n  - ~~Add timestamp and ranked highlight affordances.~~\n",
        )
        .unwrap();
        let settled = settle_inert_group_parents(&entries, &std::collections::HashSet::new())
            .expect("the context parent closes");

        assert_eq!(
            render(&settled),
            "- ~~Recent-run affordances~~\n  - ~~Add timestamp and ranked highlight affordances.~~\n"
        );
        assert!(prompts(&settled).is_empty());
        assert!(settle_inert_group_parents(&settled, &std::collections::HashSet::new()).is_none());
    }

    #[test]
    fn session_invocation_beside_other_work_is_not_a_completed_row_or_follow_up() {
        let entries = parse(concat!(
            "- ### 📥 agent-doc tasks/doc-a.md [#q-example]\n",
            "  - Complete the remaining work for the parent item.\n",
            "- fix the parser\n",
            "- Bug: the queue listed `agent-doc tasks/doc-a.md` as completed work\n",
        ))
        .unwrap();
        let settled = settle_inert_group_parents(&entries, &std::collections::HashSet::new())
            .expect("the invocation retires");
        let rendered = render(&settled);
        assert!(
            !rendered.contains("agent-doc tasks/doc-a.md [#q-example]"),
            "{rendered}"
        );
        assert!(
            !rendered.contains("Complete the remaining work for the parent item."),
            "{rendered}"
        );
        assert!(rendered.contains("fix the parser"), "{rendered}");
        assert!(
            rendered.contains("Bug: the queue listed `agent-doc tasks/doc-a.md`"),
            "{rendered}"
        );
        assert!(
            settle_inert_group_parents(&settled, &std::collections::HashSet::new()).is_none(),
            "retiring the invocation is idempotent"
        );
    }

    #[test]
    fn completed_session_invocation_and_its_follow_up_are_removed() {
        let entries = parse(concat!(
            "- ### ~~agent-doc tasks/doc-a.md [#q-example]~~\n",
            "  - Complete the remaining work for the parent item.\n",
        ))
        .unwrap();
        let settled = settle_inert_group_parents(&entries, &std::collections::HashSet::new())
            .expect("a completed invocation is not history to keep");
        let rendered = render(&settled);
        assert!(!rendered.contains("agent-doc"), "{rendered}");
        assert!(
            !rendered.contains("Complete the remaining work for the parent item."),
            "{rendered}"
        );
    }

    #[test]
    fn lone_session_invocation_stays_a_wake_without_a_follow_up() {
        let lone = parse("- agent-doc tasks/doc-a.md\n").unwrap();
        assert!(
            settle_inert_group_parents(&lone, &std::collections::HashSet::new()).is_none(),
            "an otherwise empty queue keeps the supervisor wake"
        );

        let with_follow_up = parse(concat!(
            "- agent-doc tasks/doc-a.md\n",
            "  - Complete the remaining work for the parent item.\n",
        ))
        .unwrap();
        let settled =
            settle_inert_group_parents(&with_follow_up, &std::collections::HashSet::new())
                .expect("the follow-up is not work");
        let rendered = render(&settled);
        assert!(rendered.contains("agent-doc tasks/doc-a.md"), "{rendered}");
        assert!(
            !rendered.contains("Complete the remaining work for the parent item."),
            "{rendered}"
        );

        let with_body = parse("- agent-doc tasks/doc-a.md #bug\n").unwrap();
        assert!(
            settle_inert_group_parents(&with_body, &std::collections::HashSet::new()).is_none(),
            "a trailing body stays queue work"
        );

        let duplicated = parse(concat!(
            "- ### 📥 agent-doc tasks/doc-a.md [#q-example]\n",
            "- agent-doc tasks/doc-a.md\n",
        ))
        .unwrap();
        let settled = settle_inert_group_parents(&duplicated, &std::collections::HashSet::new())
            .expect("a repeated invocation is one wake");
        let rendered = render(&settled);
        assert_eq!(
            rendered.matches("agent-doc tasks/doc-a.md").count(),
            1,
            "{rendered}"
        );
    }

    #[test]
    fn prompt_tree_is_deletable_only_after_every_row_is_struck() {
        let reported = parse(concat!(
            "- Release train\n",
            "  - ☑️ [#subagent:publish#1] Publish the release.\n",
        ))
        .unwrap();
        assert!(
            settle_inert_group_parents(&reported, &std::collections::HashSet::new()).is_none(),
            "a reported live leaf keeps the prompt tree open"
        );

        let closed = parse(concat!(
            "- Release train\n",
            "  - ~~Publish the release.~~\n",
        ))
        .unwrap();
        let settled = settle_inert_group_parents(&closed, &std::collections::HashSet::new())
            .expect("the context parent closes after its last live leaf");
        assert_eq!(
            render(&settled),
            concat!("- ~~Release train~~\n", "  - ~~Publish the release.~~\n",)
        );
        assert!(prompts(&settled).is_empty());
    }

    #[test]
    fn an_open_deletable_query_does_not_keep_a_struck_prompt_tree() {
        let entries = parse(concat!(
            "- Release train\n",
            "  - ~~Publish the release.~~\n",
            "  - deletable?\n",
        ))
        .unwrap();
        assert!(
            prompts(&entries).is_empty(),
            "the query is not a live leaf: {entries:#?}"
        );
        let settled = settle_inert_group_parents(&entries, &std::collections::HashSet::new())
            .expect("a deletable? child does not keep the prompt tree open");
        assert_eq!(
            render(&settled),
            concat!(
                "- ~~Release train~~\n",
                "  - ~~Publish the release.~~\n",
                "  - deletable?\n",
            )
        );
    }

    #[test]
    fn inert_blocked_group_moves_the_blocker_to_an_actionable_child() {
        let entries = parse(concat!(
            "- ⛔ ⟦blocked by editor-api⟧ Parent still needs editor verification.\n",
            "  - ~~Audit the existing implementation.~~\n",
        ))
        .unwrap();
        let settled = settle_inert_group_parents(&entries, &std::collections::HashSet::new())
            .expect("an actionable child is projected");

        assert_eq!(
            render(&settled),
            concat!(
                "- Parent still needs editor verification.\n",
                "  - ~~Audit the existing implementation.~~\n",
                "  - ⛔ ⟦blocked by editor-api⟧ Resolve the blockers and complete the remaining work for the parent item.\n",
            )
        );
        assert_eq!(prompts(&settled).len(), 1);
        assert_eq!(
            agent_doc_document::queue_projection::lifecycle_marker(&prompts(&settled)[0].text),
            Some(agent_doc_document::queue_projection::QueueLifecycleMarker::Blocked)
        );
        assert!(settle_inert_group_parents(&settled, &std::collections::HashSet::new()).is_none());
    }

    #[test]
    fn inert_operator_gated_group_moves_the_request_to_an_actionable_child() {
        let request_id = "subagent-operator-request-choice".to_string();
        let open = std::collections::HashSet::from([request_id]);
        let entries = parse(concat!(
            "- 🙋 Decide the stable decision annotation [#subagent-operator-request-choice]\n",
            "  - ~~Audit value versus surrogate ids.~~\n",
        ))
        .unwrap();
        let settled = settle_inert_group_parents(&entries, &open)
            .expect("the operator gate becomes an executable child");

        assert_eq!(
            render(&settled),
            concat!(
                "- Decide the stable decision annotation\n",
                "  - ~~Audit value versus surrogate ids.~~\n",
                "  - 🙋 Resolve the open operator action to complete the parent item. [#subagent-operator-request-choice]\n",
            )
        );
        assert_eq!(prompts(&settled).len(), 1);
    }

    #[test]
    fn resolved_operator_gated_group_clears_action_and_strikes_the_whole_tree() {
        let entries = parse(concat!(
            "- 🙋 Decide the stable decision annotation [#subagent-operator-request-choice]\n",
            "  - ~~Compare value and surrogate decision ids.~~\n",
            "  - ~~choice: Reserved request IDs only~~\n",
            "  - ~~Verify every decision-id occurrence is annotated.~~\n",
        ))
        .unwrap();
        let settled = settle_inert_group_parents(&entries, &std::collections::HashSet::new())
            .expect("a resolved request closes its completed prompt tree");

        let rendered = render(&settled);
        assert_eq!(
            rendered,
            concat!(
                "- ~~Decide the stable decision annotation [#subagent-operator-request-choice]~~\n",
                "  - ~~Compare value and surrogate decision ids.~~\n",
                "  - ~~choice: Reserved request IDs only~~\n",
                "  - ~~Verify every decision-id occurrence is annotated.~~\n",
            )
        );
        assert!(prompts(&settled).is_empty());
        assert!(
            rendered.contains("[#subagent-operator-request-choice]"),
            "the resolved decision id remains attached as provenance"
        );
        assert!(
            !rendered.contains('🙋'),
            "a resolved decision cannot retain the operator-action gate"
        );
        assert!(settle_inert_group_parents(&settled, &std::collections::HashSet::new()).is_none());
    }

    /// A request packet may retain the whole prompt tree as origin context.
    /// That string is not an executable leaf's work identity; a visible
    /// request marker on the parent remains context-only.
    #[test]
    fn operator_request_on_a_nested_run_item_stays_on_the_row() {
        let row = concat!(
            "☑️ [#subagent:pr759-fix-ci#2] https://example.com/pull/759\n",
            "  - #fix-ci https://example.com/pull/759\n",
            "  - Why do we need the PR?",
        );
        let queue_item = agent_doc_document::queue_projection::operator_request_origin_item(row);
        assert!(queue_item.contains("#fix-ci"), "{queue_item}");
        assert_ne!(
            crate::queue_claim::claim_identity(row),
            crate::queue_claim::claim_identity(&queue_item),
            "collapsing the nested run item is not its work identity"
        );
        let id = "subagent-operator-request-pr759-fix-ci-push".to_string();
        let body = format!("- {row}\n- another task\n");
        let actions = vec![(queue_item, id.clone())];
        let open = std::collections::HashSet::from([id.clone()]);
        let (projected, _) = project_prompt_operator_actions(&body, &actions, &open)
            .unwrap()
            .expect("the nested run item keeps its operator-request id");
        let expected = concat!(
            "- ### 🙋☑️ [#subagent:pr759-fix-ci#2] https://example.com/pull/759 [#subagent-operator-request-pr759-fix-ci-push]\n",
            "  - #fix-ci https://example.com/pull/759\n",
            "  - Why do we need the PR?\n",
            "- another task\n",
        );
        assert_eq!(projected, expected);
        assert!(
            project_prompt_operator_actions(&projected, &actions, &open)
                .unwrap()
                .is_none(),
            "re-projection leaves the annotated nested row unchanged"
        );
        let (cleared, _) =
            project_prompt_operator_actions(&projected, &[], &std::collections::HashSet::new())
                .unwrap()
                .expect("a closed todo clears the operator-action marker");
        assert_eq!(
            cleared,
            concat!(
                "- ### ☑️ [#subagent:pr759-fix-ci#2] https://example.com/pull/759 [#subagent-operator-request-pr759-fix-ci-push]\n",
                "  - #fix-ci https://example.com/pull/759\n",
                "  - Why do we need the PR?\n",
                "- another task\n",
            )
        );
    }

    #[test]
    fn local_operator_answer_projects_running_worker_status() {
        let id = "subagent-operator-request-publish-ci-pr166";
        let answer = format!("[#{id}]: **Commit and push to PR #166**");
        let body = format!("- {answer}\n");
        let entries = parse(&body).unwrap();
        let open = std::collections::HashSet::from([id.to_string()]);
        let annotated = set_prompt_operator_actions(&entries, &[], &open)
            .expect("the local answer should project its operator-action state");
        let projected = set_prompt_runtime_projections(
            &annotated,
            &[QueueRowProjection {
                identity: None,
                text: answer,
                marker: agent_doc_document::queue_projection::QueueLifecycleMarker::Running,
                owner: Some(agent_doc_document::queue_projection::QueueOwnerProjection {
                    owner: "subagent:publish-ci-pr166".to_string(),
                    generation: 1,
                }),
                blockers: Vec::new(),
            }],
        )
        .expect("a reserved request answer has a nonempty stable projection key");
        assert_eq!(
            render(&projected),
            format!(
                "- 🙋🚧 [#subagent:publish-ci-pr166#1] [#{id}]: **Commit and push to PR #166**\n"
            )
        );
    }

    #[test]
    fn runtime_projection_repairs_torn_duplicate_owner_before_identity_matching() {
        let prompt = "Several queue items have the wrong state";
        let body =
            format!("- 🟡 [#subagent:queue-state-fix#3] [#subagent:queue-state-fix#3📥 {prompt}\n");
        let entries = parse(&body).unwrap();
        let projected = set_prompt_runtime_projections(
            &entries,
            &[QueueRowProjection {
                identity: None,
                text: prompt.to_string(),
                marker: agent_doc_document::queue_projection::QueueLifecycleMarker::Claimed,
                owner: Some(agent_doc_document::queue_projection::QueueOwnerProjection {
                    owner: "subagent:queue-state-fix".to_string(),
                    generation: 3,
                }),
                blockers: Vec::new(),
            }],
        )
        .expect("the repaired row should match its durable claim identity");

        assert_eq!(
            render(&projected),
            format!("- 🟡 [#subagent:queue-state-fix#3] {prompt}\n")
        );
    }

    /// Strike rendering: the queue renderer's single-line strike over the exact
    /// live row (agent-doc-bugs.md, 2026-10-26) reported as malformed. The body
    /// quotes a row in single backticks while that row holds its own backtick
    /// spans; the strike must still render as one GFM strikethrough span over
    /// the whole body, and every struck-row reader must read it back as the
    /// same completed prompt, idempotently.
    #[test]
    fn strikeformat_exact_row_renders_and_reads_back_as_one_strike() {
        use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
        const ROW: &str = "`- ⚠️ [#subagent:jb263_feed#1] Should we have the `-263.xml` in `jetbrains-263.xml`? I saw the selection in the list. I selected it. I still see Agent Doc in the Cannot Upgrade Plugins. ![img_7.png](img_7.png)` should have an actionable todo item. With the todo item id appended to the queue item for followup. [#jb263-feed-verify]";
        // (top-level strike spans, max depth, text inside strike, text outside)
        let split = |markdown: &str| {
            let (mut depth, mut max_depth, mut spans) = (0usize, 0usize, 0usize);
            let (mut inside, mut outside) = (String::new(), String::new());
            for event in Parser::new_ext(markdown, Options::ENABLE_STRIKETHROUGH) {
                let text = match event {
                    Event::Start(Tag::Strikethrough) => {
                        spans += usize::from(depth == 0);
                        depth += 1;
                        max_depth = max_depth.max(depth);
                        continue;
                    }
                    Event::End(TagEnd::Strikethrough) => {
                        depth -= 1;
                        continue;
                    }
                    Event::Start(Tag::CodeBlock(_)) => "<codeblock>".to_string(),
                    Event::Text(t) | Event::Code(t) | Event::InlineHtml(t) => t.to_string(),
                    Event::SoftBreak | Event::HardBreak => " ".to_string(),
                    _ => continue,
                };
                if depth > 0 {
                    inside.push_str(&text);
                } else {
                    outside.push_str(&text);
                }
            }
            (spans, max_depth, inside, outside)
        };
        let (_, _, _, plain) = split(&format!("- {ROW}\n"));

        let rendered = render(&[QueueEntry::Completed(QueuePrompt::new(ROW))]);
        assert_eq!(rendered, format!("- ~~{ROW}~~\n"));
        assert_eq!(split(&rendered), (1, 1, plain.clone(), String::new()));

        let annotated = crate::queue_consume::annotate_struck_free_text_line(&rendered);
        assert_eq!(
            annotated,
            format!("- ~~{ROW}~~ — auto-struck: answered this cycle (#ftstrike)\n")
        );
        assert_eq!(
            crate::queue_consume::annotate_struck_free_text_line(&annotated),
            annotated,
            "the #ftstrike note is never appended twice"
        );
        assert_eq!(
            split(&annotated),
            (
                1,
                1,
                plain,
                " — auto-struck: answered this cycle (#ftstrike)".to_string()
            )
        );

        for struck in [rendered.as_str(), annotated.as_str()] {
            let entries = parse(struck).unwrap();
            assert_eq!(entries.len(), 1, "{struck}");
            match &entries[0] {
                QueueEntry::Completed(prompt) => assert_eq!(prompt.text, ROW),
                other => panic!("struck row must parse as Completed, got {other:?}"),
            }
            // Re-rendering a parsed struck row never double-strikes it, and
            // keeps its outside-the-wrapper note (`#strucknotekeep`).
            assert_eq!(render(&entries), struck);
        }
    }

    /// `#queueoperatoranswer`: whether a row owns the rows nested beneath it is a
    /// property of its work, never of the projection stamped on it.
    #[test]
    fn row_segmentation_ignores_projection_markers() {
        const REQUEST: &str = "subagent-operator-request-undo-agent-writes";
        for prefix in [
            "",
            "🙋 ",
            "🚧 ",
            "📥 ",
            "🟡 [#subagent:x#1] ",
            "🙋☑️ ",
            "~~",
        ] {
            let close = if prefix == "~~" { "~~" } else { "" };
            let answer = format!("- {prefix}[#{REQUEST}]{close}\n  - I want sync.\n");
            let parsed = parse(&answer).unwrap();
            assert_eq!(
                parsed.len(),
                2,
                "an answer parent and leaf stay distinct: {answer:?}"
            );
            assert!(entry_is_group_parent(&parsed, 0));
            let tracked = format!("- {prefix}[#alpha]{close}\n  - child\n");
            assert_eq!(
                parse(&tracked).unwrap().len(),
                2,
                "a tracked id row keeps the group shape: {tracked:?}"
            );
        }
        for prefix in ["", "🚧 ", "📥 "] {
            let tracked = format!("- {prefix}do [#alpha]\n  - child\n");
            assert_eq!(parse(&tracked).unwrap().len(), 1, "{tracked:?}");
        }
    }

    #[test]
    fn tracked_do_owns_and_closes_its_prose_context() {
        let body = "- do [#alpha]\n  - Add a test.\n    - Cover the idle case.\n- next\n";
        let entries = parse(body).unwrap();
        assert_eq!(executable_prompt_indexes(&entries), vec![0, 1]);
        assert_eq!(
            lineage_claim_text(&entries, 0).as_deref(),
            Some("do [#alpha]\n  - Add a test.\n    - Cover the idle case.")
        );
        assert!(
            submitted_prompt_at(&entries, 0)
                .unwrap()
                .contains("Cover the idle case.")
        );
        let doc = format!("<!-- agent:run -->\n{body}<!-- /agent:run -->\n");
        let nodes = agent_doc_markdown_ast::mutations::item_nodes(&doc, "queue").unwrap();
        assert_eq!(nodes.len(), 2);
        let closed =
            agent_doc_markdown_ast::mutations::consume_node(&doc, "queue", &nodes[0].node_key)
                .unwrap();
        assert!(
            closed.contains(
                "~~do [#alpha]~~\n  - ~~Add a test.~~\n    - ~~Cover the idle case.~~\n- next"
            ),
            "{closed}"
        );
        let (completed, _) = crate::queue_consume::mark_entries_completed_by_done_ids(
            &entries,
            &["alpha".to_string()],
        );
        assert!(
            render(&completed)
                .contains("~~do [#alpha]~~\n  - ~~Add a test.~~\n    - ~~Cover the idle case.~~"),
            "{completed:?}"
        );
        assert_eq!(
            executable_prompt_indexes(&parse(&render(&completed)).unwrap()),
            vec![1]
        );
    }

    #[test]
    fn tracked_do_preserves_child_commands_and_existing_attempts() {
        for body in [
            "- do [#alpha]\n  - prose\n  - do [#beta]\n",
            "- do [#alpha]\n  - 🚧 [#subagent:worker#1] existing child\n",
            "- ~~do [#alpha]~~\n  - still live\n",
            "- do [#alpha]\n  1. ordered child\n",
        ] {
            let entries = parse(body).unwrap();
            let doc = format!("<!-- agent:run -->\n{body}<!-- /agent:run -->\n");
            let nodes = agent_doc_markdown_ast::mutations::item_nodes(&doc, "queue").unwrap();
            assert_eq!(nodes.len(), entries.len(), "{body}");
            assert!(
                executable_prompt_indexes(&entries)
                    .iter()
                    .all(|&index| index != 0),
                "{body}"
            );
        }
    }

    /// `#queueoperatoranswer` (live, agent-doc-bugs.md 2026-10-28): the operator answered
    /// a request as its own row. Stamping the pending marker on that row made it
    /// absorb its nested answer, so the projection failed with "changed item
    /// count (before=4, after=3)" and refused every queue command over the
    /// document. The row is one entry before and after the marker.
    #[test]
    fn marker_projection_over_an_answer_row_keeps_the_row_count() {
        use agent_doc_document::queue_projection::{QueueLifecycleMarker, QueueOwnerProjection};
        const REQUEST: &str = "subagent-operator-request-undo-agent-writes";
        let paused = format!("Find why a stale replay is an operator edit. [#{REQUEST}]");
        let body = format!(
            "- 🙋🚧 [#subagent:stalereplay#1] {paused}\n- ☑️ [#subagent:cell#1] third row\n- [#{REQUEST}]\n  - I want sync to use the latest state.\n"
        );
        let entries = parse(&body).unwrap();
        assert_eq!(entries.len(), 4, "{entries:#?}");
        assert!(entry_is_group_parent(&entries, 2));
        let answer_row = match &entries[3] {
            QueueEntry::Prompt(prompt) => prompt.text.clone(),
            other => panic!("the answer leaf is one live entry: {other:?}"),
        };
        assert_eq!(answer_row, "I want sync to use the latest state.");

        let (projected, after) = project_prompt_runtime_projections(
            &body,
            &[
                QueueRowProjection {
                    identity: None,
                    text: paused.clone(),
                    marker: QueueLifecycleMarker::Reported,
                    owner: Some(QueueOwnerProjection {
                        owner: "subagent:stalereplay".to_string(),
                        generation: 1,
                    }),
                    blockers: Vec::new(),
                },
                QueueRowProjection {
                    identity: None,
                    text: answer_row,
                    marker: QueueLifecycleMarker::Pending,
                    owner: None,
                    blockers: Vec::new(),
                },
            ],
        )
        .expect("the projection keeps every row")
        .expect("the markers change");
        assert_eq!(after.len(), 4, "{projected}");
        assert!(
            projected.ends_with(&format!(
                "- ### [#{REQUEST}]\n  - 📥 I want sync to use the latest state.\n"
            )),
            "the marker lands on the executable answer leaf, never its parent:\n{projected}"
        );
        project_prompts_in_progress(&projected, std::slice::from_ref(&paused))
            .expect("a later in-progress projection keeps the row count too");
    }
}

/// Redacted fixture for `#multilinequeuehead`: the queue shape of the live
/// agent-doc-bugs.md report (2026-10-12) with private names and paths removed.
#[cfg(test)]
pub(crate) mod multiline_pasted_fixture {
    pub(crate) const ALPHA_HEAD: &str = concat!(
        "🚧 alpha.md issue\n",
        "```\n",
        "• Blocked by hook\n",
        "  └ Queue continuation, not an error: agent-doc kept the active `agent:queue auto` moving.\n",
        "The next queue prompt is \"do [#nextitem]\". Continue THIS turn in-pane and\n",
        "do not send the final answer yet.\n",
        "```",
    );

    pub(crate) const BETA_HEAD: &str = concat!(
        "beta.md issue\n",
        "```\n",
        "• Blocked by hook\n",
        "  └ agent-doc Stop hook kept `agent:queue auto` paused because the prior\n",
        "binary-owned editor write is still converging.\n",
        "\n",
        "• Failed (exit 1) agent-doc session-check 'beta.md'\n",
        "  └ [session-check] INTERRUPTED: cycle is `committed` (commit_success)\n",
        "    + 2 lines (^t to expand)\n",
        "```",
    );

    pub(crate) const QUEUE_BODY: &str = concat!(
        "- ~~do [#done1]~~\n",
        "- 🚧 do [#open1]\n",
        "---\n",
        "🚧 alpha.md issue\n",
        "```\n",
        "• Blocked by hook\n",
        "  └ Queue continuation, not an error: agent-doc kept the active `agent:queue auto` moving.\n",
        "The next queue prompt is \"do [#nextitem]\". Continue THIS turn in-pane and\n",
        "do not send the final answer yet.\n",
        "```\n",
        "---\n",
        "beta.md issue\n",
        "```\n",
        "• Blocked by hook\n",
        "  └ agent-doc Stop hook kept `agent:queue auto` paused because the prior\n",
        "binary-owned editor write is still converging.\n",
        "\n",
        "• Failed (exit 1) agent-doc session-check 'beta.md'\n",
        "  └ [session-check] INTERRUPTED: cycle is `committed` (commit_success)\n",
        "    + 2 lines (^t to expand)\n",
        "```\n",
        "- ~~do [#done2]~~\n",
        "- do [#open2]\n",
    );
}

#[cfg(test)]
mod orphanreportedrow_tests {
    use super::*;
    /// `#orphanreportedrow`: a `☑️` row kept as the context parent of its
    /// response tree is an origin with the request ids from both the row and
    /// the tree. A live prompt under it (an operator's pick) is work with its
    /// own close path, so the row is not an origin.
    #[test]
    fn orphanreportedrow_reported_response_origin_reads_row_and_tree_requests() {
        let body = "\
- ### ☑️ [#subagent:bossroom-tag#1] bump the tag [#q-5afca7ba8417] [#subagent-operator-request-a]
  - **Response [#r-5d0ca16f4d91]**
    - **State:** Waiting on operator input.
    - **Choices:**
      - **Request**: [#subagent-operator-request-b]
      - **close-obsolete**: no change.
- ### next work
";
        let entries = parse(body).unwrap();
        let origin_index = entries
            .iter()
            .position(
                |entry| matches!(entry, QueueEntry::Prompt(p) if p.text.contains("bump the tag")),
            )
            .unwrap();
        assert!(!executable_prompt_indexes(&entries).contains(&origin_index));
        let origin = reported_response_origin(&entries, origin_index).expect("origin");
        assert_eq!(
            origin.request_ids,
            vec![
                "subagent-operator-request-a".to_string(),
                "subagent-operator-request-b".to_string()
            ]
        );
        let open: std::collections::HashSet<String> = ["subagent-operator-request-b".to_string()]
            .into_iter()
            .collect();
        assert_eq!(
            origin.open_request_ids(&open),
            vec!["subagent-operator-request-b".to_string()]
        );
        let next = entries
            .iter()
            .position(
                |entry| matches!(entry, QueueEntry::Prompt(p) if p.text.contains("next work")),
            )
            .unwrap();
        assert!(reported_response_origin(&entries, next).is_none());

        let picked = "\
- ☑️ [#subagent:bossroom-tag#1] bump the tag [#q-5afca7ba8417]
  - **Response [#r-5d0ca16f4d91]**
    - **Choices:**
      - **close-obsolete**: no change.
        - pick
";
        let entries = parse(picked).unwrap();
        assert!(reported_response_origin(&entries, 0).is_none());
    }
}
