//! # Module: backlog
//!
//! Pure functions for parsing and mutating the `agent:backlog` component body.
//!
//! Each pending item carries:
//! - a GFM task-list checkbox (`- [ ]` / `1. [ ]` or `- [x]` / `1. [x]`)
//! - an id prefix rendered as `[#xxxx]` (generated hash or caller-provided custom id)
//! - free-form text
//!
//! Canonical unordered form: `- [ ] [#a3f2] refactor preflight commit path`
//! Canonical ordered form: `1. [ ] [#a3f2] refactor preflight commit path`
//!
//! This module is I/O-free. Callers (`backlog_cmd.rs`, `preflight.rs`, `write.rs`)
//! handle reading/writing files, locking, and git commits.
//!
//! ## Spec
//! - Parser accepts legacy forms and normalizes via `backfill`.
//! - IDs are stable across edits/reorders; generated once (or supplied on insert), preserved thereafter.
//! - `reap` removes `- [x]` items. `detect_reorder` diffs id order between snapshot/current.
//! - Mutation ops (`op_add/done/edit/clear/reorder`) return a new body string, never mutate in place.

use agent_doc_element::element;
pub use agent_doc_element::priority::{PRIORITY_RANK_UNSET, item_priority_rank};
use agent_doc_frontmatter::frontmatter::{QueueLifecycleMarker, queue_icons};
use anyhow::{Context, Result, anyhow, bail};
use std::collections::{BTreeMap, HashSet};

pub const IN_PROGRESS_MARKER: &str = "🚧";
pub const PROMPT_BLOCKER_OPEN_MARKER: &str = "<!-- agent-doc:prompt-blocker -->";
pub const PROMPT_BLOCKER_CLOSE_MARKER: &str = "<!-- /agent-doc:prompt-blocker -->";

/// Compact the separator after a closing prompt-blocker boundary in a review
/// body. Keep the first blank line's original bytes and leave every marker
/// intact, even when a historical closer has no matching opener.
pub fn compact_prompt_blocker_separators(body: &str) -> Option<String> {
    if !body.contains(PROMPT_BLOCKER_CLOSE_MARKER) {
        return None;
    }
    let comments = element::find_non_agent_html_comment_ranges(body);
    let standalone = |start: usize, end: usize| {
        (start == 0 || body.as_bytes()[start - 1] == b'\n')
            && body[end..].split('\n').next().is_some_and(|tail| {
                tail.bytes()
                    .all(|byte| matches!(byte, b' ' | b'\t' | b'\r'))
            })
    };
    let mut compacted = None;
    let mut copied_through = 0;
    for pair in comments.windows(2) {
        let [(start, end), (next_start, next_end)] = [pair[0], pair[1]];
        let next = &body[next_start..next_end];
        let separator = &body[end..next_start];
        if &body[start..end] != PROMPT_BLOCKER_CLOSE_MARKER
            || !matches!(
                next,
                PROMPT_BLOCKER_OPEN_MARKER | PROMPT_BLOCKER_CLOSE_MARKER
            )
            || !standalone(start, end)
            || !standalone(next_start, next_end)
            || !separator
                .bytes()
                .all(|byte| matches!(byte, b' ' | b'\t' | b'\r' | b'\n'))
        {
            continue;
        }
        if let Some((newline, _)) = separator.match_indices('\n').nth(1)
            && end + newline + 1 < next_start
        {
            let out = compacted.get_or_insert_with(|| String::with_capacity(body.len()));
            out.push_str(&body[copied_through..end + newline + 1]);
            copied_through = next_start;
        }
    }
    compacted.map(|mut out| {
        out.push_str(&body[copied_through..]);
        out
    })
}

/// Lifecycle state for a pending item, encoded by its GFM checkbox.
///
/// - `Open` (`[ ]`) — active or not started; default for new items.
/// - `Gated` (`[/]`) — code-complete, awaiting an external gate (release,
///   telemetry, field validation). Never auto-reaped.
/// - `Done` (`[x]`) — fully complete; reaped on the next preflight cycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingState {
    Open,
    Gated,
    Done,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingListMarker {
    Bullet,
    Ordered(usize),
}

impl PendingListMarker {
    fn render_prefix(self, ordered_index: Option<usize>) -> String {
        match ordered_index {
            Some(index) => format!("{index}."),
            None => match self {
                PendingListMarker::Bullet => "-".to_string(),
                PendingListMarker::Ordered(index) => format!("{index}."),
            },
        }
    }

    fn is_ordered(self) -> bool {
        matches!(self, PendingListMarker::Ordered(_))
    }
}

impl PendingState {
    /// Single character for the GFM checkbox body.
    pub fn box_char(self) -> char {
        match self {
            PendingState::Open => ' ',
            PendingState::Gated => '/',
            PendingState::Done => 'x',
        }
    }

    /// Parse the inside of a `[…]` checkbox. Accepts `[X]` as `Done`.
    /// Currently only used by tests; kept on the public API for parser callers
    /// that may need to inspect a single checkbox char in isolation.
    #[allow(dead_code)]
    pub fn from_box_char(c: char) -> Option<PendingState> {
        match c {
            ' ' => Some(PendingState::Open),
            '/' => Some(PendingState::Gated),
            'x' | 'X' => Some(PendingState::Done),
            _ => None,
        }
    }
}

/// Mutating operation on a pending item — used by the state-transition matrix.
///
/// `MarkDone` is referenced by the matrix tests and reserved for the `op_done`
/// migration path (Phase 3); it is not yet wired through the CLI primitives,
/// which keep the unconditional `op_done` semantics from Phase 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum PendingOp {
    /// `[ ] → [/]` — code-complete, awaiting external gate.
    Gate,
    /// `[/] → [ ]` — return a gated item to active.
    Ungate,
    /// `[ ] | [/] → [x]` — fully complete.
    MarkDone,
}

/// Outcome of `validate_transition`. `NoOp` means "already in target state, do nothing".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransitionResult {
    Transition(PendingState),
    NoOp,
}

/// Apply the state-machine matrix from `specs/pending-system.md` §4.
///
/// | from \ op | Gate     | Ungate   | MarkDone |
/// |-----------|----------|----------|----------|
/// | Open      | → Gated  | error    | → Done   |
/// | Gated     | no-op    | → Open   | → Done   |
/// | Done      | error    | error    | no-op    |
///
/// Rationale (spec §4):
/// - `gate` from Done is an error: a fully-complete item cannot be re-gated; the
///   intended workflow is to add a new pending item describing the follow-up gate.
/// - `ungate` from Open or Done is an error: ungate is the inverse of gate, not
///   a generic "reset" — it requires an explicit `[/]` source.
/// - `Gate` on Gated and `MarkDone` on Done are idempotent no-ops, not errors,
///   so the granular CLI flags can be re-run safely (skill retries, watch loops).
pub fn validate_transition(from: PendingState, op: PendingOp) -> Result<TransitionResult> {
    use PendingOp::*;
    use PendingState as S;
    use TransitionResult::*;
    match (from, op) {
        (S::Open, Gate) => Ok(Transition(S::Gated)),
        (S::Open, Ungate) => bail!("cannot ungate Open item: source must be `[/]`"),
        (S::Open, MarkDone) => Ok(Transition(S::Done)),
        (S::Gated, Gate) => Ok(NoOp),
        (S::Gated, Ungate) => Ok(Transition(S::Open)),
        (S::Gated, MarkDone) => Ok(Transition(S::Done)),
        (S::Done, Gate) => {
            bail!("cannot gate Done item: add a new pending item for the follow-up gate")
        }
        (S::Done, Ungate) => bail!("cannot ungate Done item: source must be `[/]`"),
        (S::Done, MarkDone) => Ok(NoOp),
    }
}

/// A parsed pending list item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingItem {
    /// Parent list marker. `-` is the default; ordered lists store the parsed
    /// source ordinal and are renumbered canonically on render.
    pub marker: PendingListMarker,
    /// Pending item id (no `#` prefix). Generated ids are lowercase base32; custom ids
    /// and nested subtask ids may be hyphenated ASCII alphanumeric strings and are
    /// normalized to lowercase.
    pub id: String,
    /// Lifecycle state encoded by the GFM checkbox.
    pub state: PendingState,
    /// Optional typed gate (e.g., "release" for `[/release]`, "deploy" for `[/deploy]`).
    /// Only meaningful when `state == Gated`. `None` means untyped `[/]`.
    pub gate_type: Option<String>,
    /// Bullet text after the hash prefix.
    pub text: String,
    /// Raw indented continuation lines that belong to this item (for nested
    /// lists, dependency notes, etc.). Stored without the leading item line.
    pub continuation: String,
}

impl PendingItem {
    /// Render to canonical `- [<state>] [#id] text` form.
    /// Typed gates render as `[/release]`, `[/deploy]`, etc.
    pub fn render(&self) -> String {
        self.render_with_ordered_index(None)
    }

    fn render_with_ordered_index(&self, ordered_index: Option<usize>) -> String {
        let checkbox = match (&self.state, &self.gate_type) {
            (PendingState::Gated, Some(gt)) => format!("[/{}]", gt),
            _ => format!("[{}]", self.state.box_char()),
        };
        // `#backlogrowmarker`: a tracked-work row never renders a queue
        // attempt marker (`📥 🟡 🚧 ☑️ ⚠️ 🔄` ...). Attempt state belongs to the
        // queue row that carries the attempt; the type has no field for it.
        let mut out = format!(
            "{} {} [#{}] {}",
            self.marker.render_prefix(ordered_index),
            checkbox,
            self.id,
            self.text
        );
        if !self.continuation.is_empty() {
            out.push('\n');
            out.push_str(&self.continuation);
        }
        out
    }

    /// Convenience: true when state is `Done` (`[x]`).
    pub fn is_done(&self) -> bool {
        matches!(self.state, PendingState::Done)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PendingSegment {
    Text(String),
    Item {
        item: PendingItem,
        has_newline: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct PendingLayout {
    segments: Vec<PendingSegment>,
}

impl PendingLayout {
    fn parse(body: &str) -> Self {
        if body.is_empty() {
            return Self {
                segments: Vec::new(),
            };
        }

        let literal_ranges = agent_doc_element::element::find_markdown_literal_ranges(body);
        let mut segments = Vec::new();
        let lines: Vec<&str> = body.split_inclusive('\n').collect();
        let mut offset = 0usize;
        let line_starts: Vec<usize> = lines
            .iter()
            .map(|raw_line| {
                let start = offset;
                offset += raw_line.len();
                start
            })
            .collect();
        let mut index = 0usize;
        while index < lines.len() {
            let raw_line = lines[index];
            let has_newline = raw_line.ends_with('\n');
            let line = raw_line.strip_suffix('\n').unwrap_or(raw_line);
            if let Some(mut item) =
                parse_item_line_outside_literals(line, line_starts[index], &literal_ranges)
            {
                index += 1;
                let mut continuation = String::new();
                let mut pending_blank_lines = String::new();
                while index < lines.len() {
                    let next_raw = lines[index];
                    let next_line = next_raw.strip_suffix('\n').unwrap_or(next_raw);
                    if parse_item_line_outside_literals(
                        next_line,
                        line_starts[index],
                        &literal_ranges,
                    )
                    .is_some()
                    {
                        break;
                    }
                    if next_line.is_empty() {
                        pending_blank_lines.push_str(next_raw);
                        index += 1;
                        continue;
                    }
                    if is_indented_continuation_line(next_line) {
                        continuation.push_str(&pending_blank_lines);
                        pending_blank_lines.clear();
                        continuation.push_str(next_raw);
                        index += 1;
                        continue;
                    }
                    break;
                }
                item.continuation = continuation;
                segments.push(PendingSegment::Item { item, has_newline });
                if !pending_blank_lines.is_empty() {
                    segments.push(PendingSegment::Text(pending_blank_lines));
                }
            } else {
                segments.push(PendingSegment::Text(raw_line.to_string()));
                index += 1;
            }
        }
        Self { segments }
    }

    fn render(&self) -> String {
        let mut out = String::new();
        let ordered_mode = self
            .segments
            .iter()
            .filter_map(|segment| match segment {
                PendingSegment::Item { item, .. } => Some(item.marker.is_ordered()),
                PendingSegment::Text(_) => None,
            })
            .any(|is_ordered| is_ordered);
        let mut ordered_index = 1usize;
        for segment in &self.segments {
            match segment {
                PendingSegment::Text(raw) => out.push_str(raw),
                PendingSegment::Item { item, has_newline } => {
                    let render = if ordered_mode {
                        let render = item.render_with_ordered_index(Some(ordered_index));
                        ordered_index += 1;
                        render
                    } else {
                        item.render()
                    };
                    out.push_str(&render);
                    if *has_newline && item.continuation.is_empty() {
                        out.push('\n');
                    }
                }
            }
        }
        out
    }

    fn items(&self) -> Vec<PendingItem> {
        self.segments
            .iter()
            .filter_map(|segment| match segment {
                PendingSegment::Item { item, .. } => Some(item.clone()),
                PendingSegment::Text(_) => None,
            })
            .collect()
    }

    /// Rejoin the narrow corruption shape produced when an editor splice puts
    /// the closing bracket of an explicit id at the start of the next row:
    ///
    /// ```text
    /// - [ ] [#preserveoutcome
    /// - [ ] ] Preserve one terminal outcome
    /// ```
    ///
    /// Both lines are otherwise valid list items, so ordinary backfill would
    /// mint an id for each and make the split durable.  Only repair an exact,
    /// adjacent pair: the first row must consist solely of an unterminated
    /// valid explicit id, the second must begin with `]` plus whitespace and
    /// non-empty prose, and their list/state metadata must agree.  Ambiguous
    /// malformed prose remains untouched.
    fn repair_split_explicit_id_rows(&mut self) -> bool {
        let mut repaired = false;
        let mut segments = Vec::with_capacity(self.segments.len());

        for segment in std::mem::take(&mut self.segments) {
            match segment {
                PendingSegment::Item {
                    item: mut next_item,
                    has_newline: next_has_newline,
                } => {
                    if let Some(PendingSegment::Item {
                        item: previous_item,
                        has_newline: previous_has_newline,
                    }) = segments.last_mut()
                        && let Some((explicit_id, description)) =
                            split_explicit_id_row_pair(previous_item, &next_item)
                    {
                        previous_item.id = explicit_id;
                        previous_item.text = description;
                        previous_item.continuation = std::mem::take(&mut next_item.continuation);
                        *previous_has_newline = next_has_newline;
                        repaired = true;
                        continue;
                    }
                    segments.push(PendingSegment::Item {
                        item: next_item,
                        has_newline: next_has_newline,
                    });
                }
                text => segments.push(text),
            }
        }

        self.segments = segments;
        repaired
    }

    fn first_item_index(&self) -> Option<usize> {
        self.segments
            .iter()
            .position(|segment| matches!(segment, PendingSegment::Item { .. }))
    }

    fn ensure_separator_before(&mut self, index: usize) {
        if index == 0 {
            return;
        }
        match &mut self.segments[index - 1] {
            PendingSegment::Text(raw) => {
                if !raw.is_empty() && !raw.ends_with('\n') {
                    raw.push('\n');
                }
            }
            PendingSegment::Item { has_newline, .. } => {
                *has_newline = true;
            }
        }
    }

    fn insert_first_item(&mut self, item: PendingItem) {
        let index = self.first_item_index().unwrap_or(self.segments.len());
        self.insert_item_at(index, item);
    }

    /// Segment index of the item whose id matches `id` (already normalized by
    /// the caller), or `None` when no such item exists.
    fn item_segment_index(&self, id: &str) -> Option<usize> {
        self.segments.iter().position(
            |segment| matches!(segment, PendingSegment::Item { item, .. } if item.id == id),
        )
    }

    /// Segment index just past the last item (before any trailing postlude
    /// text), suitable for appending a new item at the tail of the active list.
    fn last_item_index_plus_one(&self) -> usize {
        self.segments
            .iter()
            .rposition(|segment| matches!(segment, PendingSegment::Item { .. }))
            .map(|idx| idx + 1)
            .unwrap_or_else(|| self.first_item_index().unwrap_or(self.segments.len()))
    }

    /// Insert `item` as a new segment at `index`, fixing the separator before it.
    fn insert_item_at(&mut self, index: usize, item: PendingItem) {
        self.ensure_separator_before(index);
        self.segments.insert(
            index,
            PendingSegment::Item {
                item,
                has_newline: true,
            },
        );
    }

    fn replace_items<F>(&self, mut replacer: F) -> Self
    where
        F: FnMut(&PendingItem) -> Option<PendingItem>,
    {
        let mut segments = Vec::with_capacity(self.segments.len());
        for segment in &self.segments {
            match segment {
                PendingSegment::Text(raw) => segments.push(PendingSegment::Text(raw.clone())),
                PendingSegment::Item { item, has_newline } => {
                    if let Some(next_item) = replacer(item) {
                        segments.push(PendingSegment::Item {
                            item: next_item,
                            has_newline: *has_newline,
                        });
                    }
                }
            }
        }
        Self { segments }
    }

    /// Remove matching items together with any malformed flush-left spill that
    /// belongs to their block. The spill boundary is the same conservative
    /// boundary used by completed-item reaping: tracked items, headings, and
    /// component structure are preserved.
    fn remove_items_with_trailing_spill<F>(&self, mut matches_item: F) -> Self
    where
        F: FnMut(&PendingItem) -> bool,
    {
        let mut segments = Vec::with_capacity(self.segments.len());
        let mut index = 0usize;
        while index < self.segments.len() {
            match &self.segments[index] {
                PendingSegment::Item { item, .. } if matches_item(item) => {
                    index += 1;
                    while let Some(PendingSegment::Text(raw)) = self.segments.get(index) {
                        let Some((_removed_text, keep_text)) =
                            split_reapable_trailing_text_segment(raw)
                        else {
                            segments.push(PendingSegment::Text(raw.clone()));
                            index += 1;
                            break;
                        };
                        index += 1;
                        if !keep_text.is_empty() {
                            segments.push(PendingSegment::Text(keep_text));
                            break;
                        }
                    }
                }
                segment => {
                    segments.push(segment.clone());
                    index += 1;
                }
            }
        }
        Self { segments }
    }

    /// Drop non-item segments that match a known splice signature, returning
    /// them so the caller can log what it deleted (`#adbacklogorphanseg`).
    ///
    /// A `#capturebacklogatomic` splice can inject text into a tracked-work
    /// component that nothing could then remove: it is not an item, so
    /// `--backlog-edit` / `--done` cannot address it; it sits at column 0, so it
    /// is not continuation and `replace_items` preserved it verbatim; and
    /// full-replace is rejected by design.
    ///
    /// **This is deliberately not "drop all non-item text."** I tried that first
    /// and `backfill_preserves_interleaved_headers_and_blank_lines` caught it:
    /// `### Active` / `### Later` section headers inside a backlog body are a
    /// supported, tested feature, and a blanket rule would have deleted operator
    /// content. (`parse_pending_edit_payload` refuses non-item text in an *edit
    /// payload*, which is narrower than the stored-content contract — I had
    /// over-read it.) So only four observed corruption shapes qualify:
    ///
    /// 1. an `### Re:` heading — that is the *exchange response* form and belongs
    ///    to `agent:exchange`; a legitimate section header is a topic label;
    /// 2. a line carrying `] [#id]` — the signature of an item whose leading
    ///    `- [ ` was eaten, i.e. a destroyed item boundary;
    /// 3. a fenced `<dynamic_context_ref>` manifest — prompt input that belongs
    ///    to `agent:exchange`, never a tracked-work section;
    /// 4. a complete top-level fenced agent-doc transcript containing either an
    ///    interactive `› agent-doc start ...` prompt or the absolute
    ///    `.../agent-doc start ...` command — captured terminal output, not
    ///    backlog prose. An unmatched fence is preserved fail-closed.
    ///
    /// Everything else survives: headers, prose, blank spacing, continuation.
    fn drop_spliced_non_item_text(&self) -> (Self, Vec<String>) {
        let mut segments = Vec::with_capacity(self.segments.len());
        let mut dropped = Vec::new();
        let mut index = 0usize;
        while index < self.segments.len() {
            if let Some(end) = dynamic_context_splice_end(&self.segments, index)
                .or_else(|| fenced_agent_doc_log_splice_end(&self.segments, index))
            {
                for segment in &self.segments[index..end] {
                    if let PendingSegment::Text(raw) = segment {
                        dropped.push(raw.clone());
                    }
                }
                index = end;
                continue;
            }
            match &self.segments[index] {
                PendingSegment::Text(raw) if text_is_splice_debris(raw) => {
                    dropped.push(raw.clone())
                }
                other => segments.push(other.clone()),
            }
            index += 1;
        }
        (Self { segments }, dropped)
    }

    fn non_item_segments(&self) -> Vec<String> {
        self.segments
            .iter()
            .filter_map(|segment| match segment {
                PendingSegment::Text(raw) => Some(raw.clone()),
                PendingSegment::Item { .. } => None,
            })
            .collect()
    }
}

fn split_explicit_id_prefix(text: &str) -> Option<&str> {
    let id = text.strip_prefix("[#")?;
    (!id.contains(']') && is_valid_pending_id(id)).then_some(id)
}

fn split_explicit_id_description(text: &str) -> Option<&str> {
    let after_bracket = text.strip_prefix(']')?;
    let description = after_bracket.trim_start();
    (description.len() < after_bracket.len() && !description.is_empty()).then_some(description)
}

fn split_explicit_id_row_pair(
    previous: &PendingItem,
    next: &PendingItem,
) -> Option<(String, String)> {
    if !previous.id.is_empty()
        || !next.id.is_empty()
        || previous.marker != next.marker
        || previous.state != next.state
        || previous.gate_type != next.gate_type
        || !previous.continuation.is_empty()
    {
        return None;
    }
    Some((
        split_explicit_id_prefix(&previous.text)?.to_lowercase(),
        split_explicit_id_description(&next.text)?.to_string(),
    ))
}

fn parse_item_line_outside_literals(
    line: &str,
    line_start: usize,
    literal_ranges: &[(usize, usize)],
) -> Option<PendingItem> {
    let item = parse_item_line(line)?;
    let marker_offset = line.len() - line.trim_start().len();
    let marker = line_start + marker_offset;
    (!literal_ranges
        .iter()
        .any(|(start, end)| marker >= *start && marker < *end))
    .then_some(item)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShadowPendingItem {
    pub id: String,
    pub text: String,
    pub line: usize,
}

impl ShadowPendingItem {
    pub fn reference(&self) -> String {
        format!("#{} (line {})", self.id, self.line)
    }
}

pub fn format_shadow_refs(items: &[ShadowPendingItem]) -> String {
    items
        .iter()
        .map(ShadowPendingItem::reference)
        .collect::<Vec<_>>()
        .join(", ")
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ShadowPendingReport {
    pub duplicated_in_live_backlog: Vec<ShadowPendingItem>,
    pub shadow_only: Vec<ShadowPendingItem>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MalformedPendingItemLine {
    pub id: String,
    pub line: usize,
    pub text: String,
}

impl MalformedPendingItemLine {
    pub fn reference(&self) -> String {
        format!("#{} (line {}): {}", self.id, self.line, self.text)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MalformedTrackedItemRef {
    pub component: String,
    pub item: MalformedPendingItemLine,
}

impl MalformedTrackedItemRef {
    pub fn reference(&self) -> String {
        format!("{} {}", self.component, self.item.reference())
    }
}

/// Find lines that look like tracked checklist items but are not parseable as
/// live pending items. These lines are dangerous during closeout because guards
/// that operate on parsed items would otherwise treat the matching id as absent.
pub fn detect_malformed_item_lines(body: &str) -> Vec<MalformedPendingItemLine> {
    let literal_ranges = agent_doc_element::element::find_markdown_literal_ranges(body);
    let mut offset = 0usize;
    let mut in_item = false;
    body.split_inclusive('\n')
        .enumerate()
        .filter_map(|(idx, raw_line)| {
            let line_start = offset;
            offset += raw_line.len();
            let line = raw_line.strip_suffix('\n').unwrap_or(raw_line);
            let line = line.strip_suffix('\r').unwrap_or(line);
            let parent = parse_item_line_outside_literals(line, line_start, &literal_ranges);
            let nested = in_item && is_indented_continuation_line(line);
            if !line.is_empty() && !nested {
                in_item = parent.is_some();
            }
            if parent.is_some() {
                return None;
            }
            let trimmed = line.trim();
            let (id, id_start) = find_valid_hash_id(trimmed)?;
            let trimmed_start = line.len() - line.trim_start().len();
            let id_offset = line_start + trimmed_start + id_start;
            if literal_ranges
                .iter()
                .any(|(start, end)| id_offset >= *start && id_offset < *end)
            {
                return None;
            }
            let prefix = &trimmed[..id_start];
            if !prefix_contains_task_checkbox(prefix)
                || (nested
                    && parse_item_line(trimmed)
                        .is_some_and(|item| item.id.eq_ignore_ascii_case(id)))
            {
                return None;
            }
            Some(MalformedPendingItemLine {
                id: id.to_string(),
                line: idx + 1,
                text: trimmed.to_string(),
            })
        })
        .collect()
}

pub fn malformed_tracked_item_refs_in_components(
    content: &str,
    components: &[element::Component],
) -> Vec<MalformedTrackedItemRef> {
    components
        .iter()
        .filter(|component| element::is_tracked_work_component(&component.name))
        .flat_map(|component| {
            let component_name = component.name.clone();
            detect_malformed_item_lines(component.content(content))
                .into_iter()
                .map(move |item| MalformedTrackedItemRef {
                    component: component_name.clone(),
                    item,
                })
        })
        .collect()
}

pub fn malformed_tracked_item_refs(content: &str) -> Vec<MalformedTrackedItemRef> {
    let Ok(components) = element::parse(content) else {
        return Vec::new();
    };
    malformed_tracked_item_refs_in_components(content, &components)
}

pub fn malformed_tracked_item_interruption_message(refs: &[String]) -> String {
    format!(
        "[session-check] INTERRUPTED: malformed tracked checklist item(s) in live backlog/icebox: {}. Repair the checklist prefix before closeout so pending guards can prove the item state",
        refs.join("; ")
    )
}

fn find_valid_hash_id(line: &str) -> Option<(&str, usize)> {
    let start = line.find("[#")?;
    let after = &line[start + 2..];
    let close = after.find(']')?;
    let id = &after[..close];
    is_valid_pending_id(id).then_some((id, start))
}

fn prefix_contains_task_checkbox(prefix: &str) -> bool {
    prefix.contains("[ ]")
        || prefix.contains("[/]")
        || prefix.contains("[x]")
        || prefix.contains("[X]")
        || prefix
            .split("[/")
            .nth(1)
            .and_then(|tail| tail.split(']').next())
            .is_some_and(|gate| {
                !gate.is_empty()
                    && gate
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            })
}

/// Parse the pending component body into (prelude, items, postlude).
///
/// - Prelude: leading non-list lines (whitespace, non tracked parent lines).
/// - Items: parsed tracked entries (`- ...` / `1. ...`, legacy or fully-migrated).
/// - Postlude: trailing non-list lines after the last item.
///
/// Interleaved non-item lines between backlog entries are intentionally not
/// surfaced here. Mutation helpers preserve those lines through `PendingLayout`;
/// `parse_items` remains the lossy item-only view used by reorder/diff checks.
pub fn parse_items(body: &str) -> (String, Vec<PendingItem>, String) {
    let layout = PendingLayout::parse(body);
    let Some(first_item) = layout.first_item_index() else {
        return (body.to_string(), Vec::new(), String::new());
    };
    let last_item = layout
        .segments
        .iter()
        .rposition(|segment| matches!(segment, PendingSegment::Item { .. }))
        .unwrap_or(first_item);

    let mut prelude = String::new();
    for segment in &layout.segments[..first_item] {
        if let PendingSegment::Text(raw) = segment {
            prelude.push_str(raw);
        }
    }

    let mut postlude = String::new();
    if last_item + 1 < layout.segments.len() {
        for segment in &layout.segments[last_item + 1..] {
            if let PendingSegment::Text(raw) = segment {
                postlude.push_str(raw);
            }
        }
    }

    let mut items = Vec::new();
    for segment in &layout.segments[first_item..=last_item] {
        if let PendingSegment::Item { item, .. } = segment {
            items.push(item.clone());
        }
    }

    (prelude, items, postlude)
}

/// Stable semantic signature for tracked-work content, excluding ephemeral
/// queue lifecycle projection markers.
///
/// Recognized pending items are encoded field-by-field so task identity, state,
/// text, continuations, list shape, and surrounding prose remain significant.
/// Malformed item-looking lines remain raw text and therefore fail closed.
pub fn content_signature_without_in_progress(body: &str) -> String {
    fn push_field(signature: &mut String, value: &str) {
        signature.push_str(&value.len().to_string());
        signature.push(':');
        signature.push_str(value);
    }

    let layout = PendingLayout::parse(body);
    let mut signature = String::new();
    for segment in &layout.segments {
        match segment {
            PendingSegment::Text(raw) => {
                signature.push('T');
                push_field(&mut signature, raw);
            }
            PendingSegment::Item { item, has_newline } => {
                signature.push('I');
                match item.marker {
                    PendingListMarker::Bullet => signature.push('b'),
                    PendingListMarker::Ordered(index) => {
                        signature.push('o');
                        push_field(&mut signature, &index.to_string());
                    }
                }
                signature.push(item.state.box_char());
                match &item.gate_type {
                    Some(gate_type) => {
                        signature.push('g');
                        push_field(&mut signature, gate_type);
                    }
                    None => signature.push('-'),
                }
                signature.push(if *has_newline { 'n' } else { '-' });
                push_field(&mut signature, &item.id);
                push_field(&mut signature, &item.text);
                push_field(&mut signature, &item.continuation);
            }
        }
    }
    signature
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackedComponentItemDrop {
    pub component: String,
    pub before: usize,
    pub after: usize,
}

/// Count tracked checklist items in every non-exchange component.
///
/// This is a document-level safety policy for operations that are supposed to
/// rewrite only `agent:exchange`. Component parse failures return no counts,
/// matching the historical fail-open comparison behavior in compact.
pub fn tracked_component_item_counts(content: &str) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    let Ok(components) = element::parse(content) else {
        return counts;
    };
    for component in &components {
        if component.name == "exchange" {
            continue;
        }
        let (_, items, _) = parse_items(component.content(content));
        if !items.is_empty() {
            counts.insert(component.name.clone(), items.len());
        }
    }
    counts
}

pub fn completed_items(body: &str) -> Vec<PendingItem> {
    let (_, items, _) = parse_items(body);
    items.into_iter().filter(PendingItem::is_done).collect()
}

pub fn completed_tracked_items_in_components(
    content: &str,
    components: &[element::Component],
) -> Vec<PendingItem> {
    components
        .iter()
        .filter(|component| element::is_tracked_work_component(&component.name))
        .flat_map(|component| completed_items(component.content(content)))
        .collect()
}

pub fn completed_tracked_items_in_content(content: &str) -> Result<Vec<PendingItem>> {
    let components = element::parse(content)?;
    Ok(completed_tracked_items_in_components(content, &components))
}

pub fn tracked_item_ref(item: &PendingItem) -> String {
    if item.id.is_empty() {
        format!("<missing-id> {}", item.text)
    } else {
        format!("#{}", item.id)
    }
}

pub fn tracked_item_refs(items: &[PendingItem]) -> Vec<String> {
    items.iter().map(tracked_item_ref).collect()
}

pub fn ensure_no_completed_tracked_items(content: &str, surface: &str) -> Result<()> {
    let completed = completed_tracked_items_in_content(content).with_context(|| {
        format!("failed to parse {surface} components during pending reap check")
    })?;
    if completed.is_empty() {
        return Ok(());
    }

    let refs = tracked_item_refs(&completed).join(", ");
    bail!("pending maintenance left completed tracked items in the {surface}: {refs}");
}

pub fn component_matches_tracked_surface(name: &str, surface: &str) -> bool {
    if element::is_backlog_component(surface) {
        element::is_backlog_component(name)
    } else {
        name == surface
    }
}

pub fn maintenance_surface_label(surface: &str) -> &'static str {
    if element::is_backlog_component(surface) {
        "pending"
    } else if element::is_review_component(surface) {
        "review"
    } else {
        "icebox"
    }
}

pub fn should_reap_already_done_mirrors(surface: &str) -> bool {
    element::is_backlog_component(surface) || element::is_review_component(surface)
}

pub fn should_reap_ops_proof_completions(surface: &str) -> bool {
    element::is_backlog_component(surface) || element::is_review_component(surface)
}

pub fn tracked_body_for_reorder(content: &str) -> Option<&str> {
    element::parse(content).ok().and_then(|comps| {
        comps
            .into_iter()
            .find(|component| element::is_backlog_component(&component.name))
            .map(|component| component.content(content))
    })
}

pub fn review_counts(content: &str) -> (usize, usize) {
    let Some(body) = element::parse(content).ok().and_then(|comps| {
        comps
            .into_iter()
            .find(|component| element::is_review_component(&component.name))
            .map(|component| component.content(content).to_string())
    }) else {
        return (0, 0);
    };
    let (_, items, _) = parse_items(&body);
    let review_items: Vec<_> = items.into_iter().filter(|item| !item.is_done()).collect();
    let gated = review_items
        .iter()
        .filter(|item| matches!(item.state, PendingState::Gated))
        .count();
    (review_items.len(), gated)
}

pub fn open_tracked_work_ids_in_content(content: &str) -> Vec<String> {
    let Ok(components) = element::parse(content) else {
        return Vec::new();
    };
    components
        .into_iter()
        .filter(|component| element::is_tracked_work_component(&component.name))
        .flat_map(|component| {
            let (_, items, _) = parse_items(component.content(content));
            items
        })
        .filter(|item| !item.is_done())
        .map(|item| item.id)
        .collect()
}

pub fn open_backlog_ids_in_content(content: &str) -> Vec<String> {
    let Ok(components) = element::parse(content) else {
        return Vec::new();
    };
    components
        .into_iter()
        .filter(|component| element::is_backlog_component(&component.name))
        .flat_map(|component| {
            let (_, items, _) = parse_items(component.content(content));
            items
        })
        .filter(|item| !item.is_done())
        .map(|item| item.id)
        .filter(|id| !id.is_empty())
        .collect()
}

pub fn tracked_work_ids_from_component_body(body: &str) -> HashSet<String> {
    let (_, items, _) = parse_items(body);
    items
        .into_iter()
        .filter(|item| !item.is_done())
        .map(|item| normalize_pending_id(&item.id))
        .filter(|id| !id.is_empty())
        .collect()
}

pub fn tracked_work_ids_for_target(
    content: &str,
    preferred_component: Option<&str>,
) -> Result<HashSet<String>> {
    let components = element::parse(content)?;
    let component = preferred_component
        .and_then(|name| components.iter().find(|component| component.name == name))
        .or_else(|| {
            components
                .iter()
                .find(|component| element::is_backlog_component(&component.name))
        })
        .or_else(|| {
            components
                .iter()
                .find(|component| element::is_tracked_work_component(&component.name))
        });
    Ok(component
        .map(|component| tracked_work_ids_from_component_body(component.content(content)))
        .unwrap_or_default())
}

/// Return non-exchange components whose tracked checklist item count decreased.
pub fn dropped_tracked_component_items(before: &str, after: &str) -> Vec<TrackedComponentItemDrop> {
    let before_counts = tracked_component_item_counts(before);
    let after_counts = tracked_component_item_counts(after);

    before_counts
        .into_iter()
        .filter_map(|(component, before)| {
            let after = after_counts.get(&component).copied().unwrap_or(0);
            (after < before).then_some(TrackedComponentItemDrop {
                component,
                before,
                after,
            })
        })
        .collect()
}

/// Parse a single list item line into a `PendingItem` (id optional).
///
/// Returns `None` when the line is not a list item. When the id is missing,
/// the returned item has an empty id — callers must run `backfill` to assign one.
fn parse_item_line(line: &str) -> Option<PendingItem> {
    let (marker, rest) = parse_parent_list_marker(line)?;
    let rest = rest.trim_start();

    if agent_doc_markdown_ast::overlay::is_ignored_list_comment(rest) {
        return None;
    }

    // Checkbox? Supports typed gates: [/release], [/deploy], etc.
    let (state, gate_type, after_box) = if let Some(r) = rest.strip_prefix("[ ]") {
        (PendingState::Open, None, r.trim_start())
    } else if let Some(r) = rest.strip_prefix("[/]") {
        (PendingState::Gated, None, r.trim_start())
    } else if let Some(inner) = rest.strip_prefix("[/") {
        // Typed gate: [/release], [/deploy], etc.
        if let Some(close) = inner.find(']') {
            let gt = &inner[..close];
            if !gt.is_empty()
                && gt
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            {
                let r = &inner[close + 1..];
                (PendingState::Gated, Some(gt.to_lowercase()), r.trim_start())
            } else {
                (PendingState::Open, None, rest)
            }
        } else {
            (PendingState::Open, None, rest)
        }
    } else if let Some(r) = rest.strip_prefix("[x]") {
        (PendingState::Done, None, r.trim_start())
    } else if let Some(r) = rest.strip_prefix("[X]") {
        (PendingState::Done, None, r.trim_start())
    } else if let Some(r) = rest.strip_prefix("[~]") {
        // Legacy/in-progress task marker. Treat as open so an existing hash
        // immediately after it is preserved instead of re-keyed by backfill.
        (PendingState::Open, None, r.trim_start())
    } else {
        (PendingState::Open, None, rest)
    };

    // `#backlogrowmarker`: a queue attempt marker projected between the
    // checkbox and the `[#id]` is stray projection, never work text. Parse
    // drops it so every render of the row strips it. Text without a following
    // `[#id]` is operator prose and stays verbatim.
    let after_box = strip_stray_lifecycle_marker(after_box);

    // Hash id?
    let (id, text) = if let Some(after_hash) = after_box.strip_prefix("[#") {
        if let Some(close) = after_hash.find(']') {
            let id_raw = &after_hash[..close];
            let tail = after_hash[close + 1..].trim_start();
            if is_valid_pending_id(id_raw) {
                (id_raw.to_lowercase(), tail.to_string())
            } else if id_raw.is_empty() {
                // Bare [#] placeholder — consume it, text starts after ]
                (String::new(), tail.to_string())
            } else {
                (String::new(), after_box.to_string())
            }
        } else {
            (String::new(), after_box.to_string())
        }
    } else {
        (String::new(), after_box.to_string())
    };

    // Self-heal a redundant self-referential `[#id]` token embedded in the text
    // (`#pending-redundant-self-id-strip`): when an item was created with its own
    // id repeated inside the content (e.g. `[#x] [recommended] [#x] ...` from a
    // `--pending-add` whose text already carried the id), the leading `[#x]`
    // becomes the parsed id and the second `[#x]` would otherwise render as a
    // duplicate. Cross-references to *other* ids are left intact.
    let text = if id.is_empty() {
        text
    } else {
        strip_redundant_self_id_tag(&text, &id)
    };

    Some(PendingItem {
        marker,
        id,
        state,
        gate_type,
        text: text.trim_end().to_string(),
        continuation: String::new(),
    })
}

fn strip_stray_lifecycle_marker(text: &str) -> &str {
    let (seen, rest) = consume_lifecycle_marker(text);
    if seen.is_some() && rest.starts_with("[#") {
        rest
    } else {
        text
    }
}

fn consume_lifecycle_marker(text: &str) -> (Option<QueueLifecycleMarker>, &str) {
    let mut rest = text.trim_start();
    let mut seen = None;
    loop {
        let icons = queue_icons();
        let candidates = [
            (QueueLifecycleMarker::Seen, icons.seen.as_str()),
            (QueueLifecycleMarker::Pending, icons.pending.as_str()),
            (QueueLifecycleMarker::Claimed, icons.claimed.as_str()),
            (QueueLifecycleMarker::Running, icons.running.as_str()),
            (QueueLifecycleMarker::Reported, icons.reported.as_str()),
            (QueueLifecycleMarker::Lost, icons.lost.as_str()),
            (
                QueueLifecycleMarker::LostClaimed,
                icons.lost_claimed.as_str(),
            ),
            (
                QueueLifecycleMarker::LostRunning,
                icons.lost_running.as_str(),
            ),
            (
                QueueLifecycleMarker::LostReported,
                icons.lost_reported.as_str(),
            ),
            (
                QueueLifecycleMarker::Reconciling,
                icons.reconciling.as_str(),
            ),
            (QueueLifecycleMarker::Unknown, icons.unknown.as_str()),
            (QueueLifecycleMarker::Skipped, icons.skipped.as_str()),
            (
                QueueLifecycleMarker::AwaitingOperator,
                icons.awaiting_operator.as_str(),
            ),
            (QueueLifecycleMarker::Seen, "👀"),
            (QueueLifecycleMarker::Pending, "📥"),
            (QueueLifecycleMarker::Claimed, "🟡"),
            (QueueLifecycleMarker::Running, IN_PROGRESS_MARKER),
            (QueueLifecycleMarker::Reported, "☑️"),
            (QueueLifecycleMarker::Reported, "📫"),
            (QueueLifecycleMarker::Reported, "📤"),
            (QueueLifecycleMarker::Lost, "⚠️"),
            (QueueLifecycleMarker::LostClaimed, "⚠️🟡"),
            (QueueLifecycleMarker::LostRunning, "⚠️🚧"),
            (QueueLifecycleMarker::LostReported, "⚠️☑️"),
            (QueueLifecycleMarker::Reconciling, "🔄"),
            (QueueLifecycleMarker::Unknown, "❔"),
            (QueueLifecycleMarker::Skipped, "⏭️"),
            (QueueLifecycleMarker::AwaitingOperator, "⏳"),
        ];
        let Some((state, after_marker)) = candidates
            .into_iter()
            .filter_map(|(state, marker)| {
                rest.strip_prefix(marker)
                    .map(|tail| (state, marker.len(), tail))
            })
            .max_by_key(|(_, len, _)| *len)
            .map(|(state, _, tail)| (state, tail))
        else {
            break;
        };
        seen = Some(state);
        rest = after_marker.trim_start();
    }
    (seen, rest)
}

/// Remove the first bracketed `[#id]` token in `text` that equals the item's own
/// `id`, collapsing the surrounding spaces it leaves behind. Only a token that
/// matches the item's own id is removed; references to other ids stay.
fn strip_redundant_self_id_tag(text: &str, id: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    let mut stripped = false;
    while let Some(pos) = rest.find("[#") {
        if !stripped {
            let after = &rest[pos + 2..];
            if let Some(close) = after.find(']') {
                let tok = &after[..close];
                if is_valid_pending_id(tok) && tok.eq_ignore_ascii_case(id) {
                    out.push_str(&rest[..pos]);
                    rest = &after[close + 1..];
                    stripped = true;
                    continue;
                }
            }
        }
        let keep_to = pos + 2;
        out.push_str(&rest[..keep_to]);
        rest = &rest[keep_to..];
    }
    out.push_str(rest);
    if stripped {
        collapse_inline_spaces(&out)
    } else {
        out
    }
}

/// Collapse runs of ASCII spaces/tabs to a single space and trim ends, leaving
/// newlines intact. Used after removing an inline token from a one-line item.
fn collapse_inline_spaces(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut prev_space = false;
    for ch in text.chars() {
        if ch == ' ' || ch == '\t' {
            if !prev_space {
                out.push(' ');
            }
            prev_space = true;
        } else {
            prev_space = false;
            out.push(ch);
        }
    }
    out.trim().to_string()
}

fn parse_parent_list_marker(line: &str) -> Option<(PendingListMarker, &str)> {
    if let Some(rest) = line.strip_prefix("- ") {
        return Some((PendingListMarker::Bullet, rest));
    }

    let digit_len = line.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digit_len == 0 {
        return None;
    }

    let (digits, tail) = line.split_at(digit_len);
    let tail = tail.strip_prefix('.')?;
    if !tail.starts_with(char::is_whitespace) {
        return None;
    }
    let rest = tail.trim_start();
    let ordinal = digits.parse::<usize>().ok()?;
    Some((PendingListMarker::Ordered(ordinal), rest))
}

fn is_indented_continuation_line(line: &str) -> bool {
    line.starts_with(' ') || line.starts_with('\t')
}

fn is_structural_inter_item_line(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.starts_with('#')
        || trimmed.starts_with("<!--")
        || matches!(trimmed, "---" | "***" | "___")
}

fn split_reapable_trailing_text_segment(raw: &str) -> Option<(String, String)> {
    if raw.is_empty() {
        return None;
    }

    let mut reap = String::new();
    let mut keep = String::new();
    let mut pending_blank = String::new();
    let mut reaping = true;

    for segment in raw.split_inclusive('\n') {
        let line = segment.strip_suffix('\n').unwrap_or(segment);
        if !reaping {
            keep.push_str(segment);
            continue;
        }
        if line.trim().is_empty() {
            pending_blank.push_str(segment);
            continue;
        }
        if is_structural_inter_item_line(line) {
            keep.push_str(&pending_blank);
            pending_blank.clear();
            keep.push_str(segment);
            reaping = false;
            continue;
        }
        reap.push_str(&pending_blank);
        pending_blank.clear();
        reap.push_str(segment);
    }

    if reap.is_empty() {
        return None;
    }
    reap.push_str(&pending_blank);
    Some((reap, keep))
}

fn retain_clear_structural_text(raw: &str) -> String {
    raw.split_inclusive('\n')
        .filter(|segment| {
            let line = segment.strip_suffix('\n').unwrap_or(segment);
            line.trim().is_empty() || is_structural_inter_item_line(line)
        })
        .collect()
}

pub fn is_valid_pending_id(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

pub fn normalize_pending_id(id: &str) -> String {
    id.trim().trim_start_matches('#').to_ascii_lowercase()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackedWorkList {
    Backlog,
    Icebox,
    /// `agent:review` — gated work awaiting an external gate. Only the
    /// marker-attribute route (`agent-doc review set-attr|unset-attr`) addresses
    /// it through this enum; review item mutations keep their own
    /// `--review-*` paths.
    Review,
}

impl TrackedWorkList {
    pub fn label(self) -> &'static str {
        match self {
            Self::Backlog => "backlog",
            Self::Icebox => "icebox",
            Self::Review => "review",
        }
    }

    pub fn matches_component_name(self, name: &str) -> bool {
        match self {
            Self::Backlog => element::is_backlog_component(name),
            Self::Icebox => element::is_icebox_component(name),
            Self::Review => element::is_review_component(name),
        }
    }
}

pub fn find_tracked_work_component_in_content(
    content: &str,
    list: TrackedWorkList,
) -> Result<element::Component> {
    let components = element::parse(content).context("failed to parse components")?;
    components
        .into_iter()
        .find(|component| list.matches_component_name(&component.name))
        .with_context(|| format!("document has no {} component", list.label()))
}

/// Resolve the canonical completed-work archive component.
///
/// Component-name compatibility belongs to the pure tracked-work model; I/O
/// adapters should not independently classify current and legacy done names.
pub fn find_done_archive_component_in_content(content: &str) -> Result<element::Component> {
    let components = element::parse(content).context("failed to parse components")?;
    components
        .into_iter()
        .find(|component| element::is_backlog_done_component(&component.name))
        .context("document has no agent:done component")
}

/// Build the active document identity registry for tracked-work lookup.
///
/// Each normalized `#id` maps to the active sources that define it: frontmatter
/// `prompt_presets`, active backlog/review/icebox items, or both. Done items
/// and `agent:done` archives are intentionally excluded because they are not
/// active dispatch targets.
pub fn document_active_identities(content: &str) -> BTreeMap<String, Vec<String>> {
    let mut sources: BTreeMap<String, Vec<String>> = BTreeMap::new();
    if let Ok((frontmatter, _)) = agent_doc_frontmatter::frontmatter::parse(content) {
        for key in frontmatter.prompt_presets.keys() {
            let id = normalize_pending_id(key);
            if !id.is_empty() {
                sources.entry(id).or_default().push("macros".to_string());
            }
        }
    }
    if let Ok(components) = element::parse(content) {
        for component in components {
            let label = if element::is_backlog_component(&component.name) {
                "agent:backlog"
            } else if element::is_review_component(&component.name) {
                "agent:review"
            } else if element::is_icebox_component(&component.name) {
                "agent:icebox"
            } else {
                continue;
            };
            let (_, items, _) = parse_items(component.content(content));
            for item in items.into_iter().filter(|item| !item.is_done()) {
                let id = normalize_pending_id(&item.id);
                if !id.is_empty() {
                    sources.entry(id).or_default().push(label.to_string());
                }
            }
        }
    }
    sources
}

/// Collect identities that resolve under more than one active source.
///
/// When the same `#id` exists in two active sources, `do #id`, queue generation,
/// and "top backlog item: #id" are ambiguous between preset expansion and item
/// execution.
pub fn detect_identity_collisions(content: &str) -> Vec<String> {
    document_active_identities(content)
        .into_iter()
        .filter(|(_, srcs)| srcs.len() > 1)
        .map(|(id, srcs)| format!("#{id} ({})", srcs.join(" + ")))
        .collect()
}

/// Return existing active sources that a new explicit id would collide with.
pub fn identity_collision_for_new_id(content: &str, candidate_id: &str) -> Option<Vec<String>> {
    let candidate_id = normalize_pending_id(candidate_id);
    if candidate_id.is_empty() {
        return None;
    }
    document_active_identities(content)
        .get(&candidate_id)
        .filter(|sources| !sources.is_empty())
        .cloned()
}

/// Every id that already has a current or historical meaning in the document.
///
/// Active tracked-work and prompt-preset ids come from
/// [`document_active_identities`]. Completed rows still waiting in a tracked
/// component and each inline `agent:done` entry are also reserved: dispatch may
/// ignore completed work, but minting must not reuse its identity.
///
/// `#idcollisionnamespace`: a DERIVED id must avoid these too. `assign_unique_id`
/// only ever saw the one list being added to, so a slug derived from an item's
/// own words could duplicate a review or preset id and was never suffixed. The
/// `preset_item_id_collision` guard then blocked queue dispatch on an ambiguity
/// nothing had a chance to prevent.
pub fn document_reserved_identity_ids(content: &str) -> HashSet<String> {
    let mut reserved: HashSet<String> = document_active_identities(content)
        .into_iter()
        .filter(|(_, sources)| !sources.is_empty())
        .map(|(id, _)| id)
        .collect();
    if let Ok(components) = element::parse(content) {
        for component in components {
            if element::is_tracked_work_component(&component.name) {
                let (_, items, _) = parse_items(component.content(content));
                reserved.extend(items.into_iter().filter_map(|item| {
                    let id = normalize_pending_id(&item.id);
                    (!id.is_empty()).then_some(id)
                }));
            } else if agent_doc_element::todo::is_todo_component(&component.name) {
                reserved.extend(component.content(content).lines().filter_map(|line| {
                    let id = agent_doc_element::todo::parse_todo_line(line)?.own_id?;
                    let id = normalize_pending_id(id);
                    (!id.is_empty()).then_some(id)
                }));
            } else if element::is_backlog_done_component(&component.name) {
                reserved.extend(extract_done_item_own_ids(component.content(content)));
            }
        }
    }
    reserved
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExplicitIdCollision {
    pub candidate_id: String,
    pub sources: Vec<String>,
}

/// Return existing active sources that a new explicit item id would collide
/// with.
///
/// Scope note (`#idcollisionnamespace`): this covers only EXPLICIT ids, which
/// fail closed with a specific message. Derived ids used to be assumed
/// collision-free, which was false — they are now suffixed against
/// [`document_reserved_identity_ids`] on the add path instead.
pub fn explicit_new_item_id_collision(
    full_content: &str,
    item: &str,
) -> Option<ExplicitIdCollision> {
    let candidate_id = explicit_custom_id(item)?;
    let candidate_id = normalize_pending_id(&candidate_id);
    if candidate_id.is_empty() {
        return None;
    }
    let sources = identity_collision_for_new_id(full_content, &candidate_id)?;
    Some(ExplicitIdCollision {
        candidate_id,
        sources,
    })
}

/// Collapse an add's body text to the form two spellings of the same item share.
///
/// The replay compares a recorded add against the item that add already
/// produced. Between them are line wrapping and, for nested sub-items,
/// canonicalization (`#nestedtodoadd`): an added `  - child` line is stored as
/// the tracked subtask `  - [ ] [#<parent>-<hash>] child`, so each nested list
/// line is compared with its checkbox and leading own id stripped
/// ([`nested_line_identity`]). A replay that ignored that minted a second copy
/// of the item (auto id) or failed the explicit-id guard.
fn replayed_add_text_identity(text: &str) -> String {
    let mut lines = text.lines();
    let mut normalized = lines.next().unwrap_or_default().to_string();
    for line in lines {
        normalized.push('\n');
        normalized.push_str(&nested_line_identity(line));
    }
    normalized.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// One continuation line as replay identity: a nested list item
/// (`- [s] [#id] text`) loses its checkbox and leading own id, so the plain
/// `- text` an add carried equals the subtask canonicalization made of it, and
/// a later operator check-off of that subtask does not make a replay look new.
/// Other lines are returned unchanged.
fn nested_line_identity(line: &str) -> String {
    let trimmed = line.trim_start();
    let Some(rest) = trimmed.strip_prefix("- ") else {
        return line.to_string();
    };
    let mut rest = rest.trim_start();
    if let Some(after_open) = rest.strip_prefix('[')
        && let Some(close) = after_open.find(']')
        && close <= 32
    {
        let inner = &after_open[..close];
        let tail = &after_open[close + 1..];
        if (matches!(inner, " " | "x" | "X") || inner.starts_with('/'))
            && (tail.is_empty() || tail.starts_with(' '))
        {
            rest = tail.trim_start();
        }
    }
    if let Some(after_open) = rest.strip_prefix("[#")
        && let Some(close) = after_open.find(']')
    {
        let tail = &after_open[close + 1..];
        if tail.is_empty() || tail.starts_with(' ') {
            rest = tail.trim_start();
        }
    }
    format!("- {rest}")
}

/// Is this explicit-id add already satisfied — same id, same text, still active?
///
/// `#captureresumereplaynotidempotent`: a captured closeout records its
/// tracked-work mutations so a resume can replay them, but the replay reaches
/// [`ensure_new_item_explicit_id_available`] with the item its own earlier run
/// already inserted. The guard cannot tell that from a real collision, so it
/// fails closed and the resume reports `refusing to commit a half-applied
/// cycle` for a document that is in fact fully applied. Observed 2026-09-11:
/// the response, the queue strike, the `--done` reap and the `--backlog-add`
/// had all landed; only the commit was outstanding, and the recovery the
/// `#capturedresumeunowned` remedy names could not run.
///
/// Deliberately narrow. Identical id **and** identical text is not an ambiguity
/// — it is the same item — so replaying it is a no-op. The same id carrying
/// DIFFERENT text is exactly the two-meanings case the guard exists for and
/// still fails. A `Done` item does not satisfy an add either: re-adding a
/// reaped id is a real request for new work.
///
/// Returns the component the satisfying item lives in, for the ops record.
pub fn explicit_add_already_satisfied(full_content: &str, item: &str) -> Option<String> {
    let (custom_id, text) = parse_custom_id_prefix(item).ok()?;
    let id = normalize_pending_id(&custom_id?);
    active_item_with_id_and_text(full_content, &id, &text)
}

/// An add the document already shows, and the id it landed under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SatisfiedAdd {
    pub component: String,
    pub id: String,
}

/// Is this add — explicit id OR inferred leading bare `#tag` — already
/// satisfied by an active item with the same id and the same text?
///
/// `#respondcloseoutbacklog`: [`explicit_add_already_satisfied`] covers only
/// `id=` / `[#id]`. A `--backlog-add "#tag text"` add is promoted to id `tag` by
/// the add path, so a SECOND application of that very mutation (the retained
/// foreground write and the captured-finalize resume both applying the same
/// plan) found `tag` taken and degraded to a generated id with `#tag` left in
/// the text — the same item filed twice under two ids. The inference is the
/// mutation's identity on both applications, so it is resolved here exactly as
/// the add path resolves it.
///
/// Same narrowness as the explicit check: the same id carrying different text
/// is not satisfied (that is the `#baretagidcollide` classification-tag case),
/// and a `Done` item never satisfies an add.
pub fn add_already_satisfied(full_content: &str, item: &str) -> Option<SatisfiedAdd> {
    let (id, text) = requested_add_identity(item)?;
    let component = active_item_with_id_and_text(full_content, &id, &text)?;
    Some(SatisfiedAdd { component, id })
}

/// The `(id, text)` an add resolves to before any collision handling: an
/// explicit `id=` / `[#id]` prefix, else an inferred leading bare `#tag`.
/// `None` for an auto-id add (its identity is its text, which the add path's
/// own text dedup already covers) and for a malformed prefix.
fn requested_add_identity(item: &str) -> Option<(String, String)> {
    let (custom_id, text) = parse_custom_id_prefix(item).ok()?;
    if let Some(custom_id) = custom_id {
        return Some((normalize_pending_id(&custom_id), text));
    }
    let (tag, cleaned) = leading_bare_tag_id(text.trim())?;
    Some((normalize_pending_id(&tag), cleaned))
}

/// Same-item witness shared by the explicit and inferred add checks: an
/// active tracked-work item whose id is `id` and whose text (plus
/// continuation) matches `text` up to whitespace. Returns its component name.
fn active_item_with_id_and_text(full_content: &str, id: &str, text: &str) -> Option<String> {
    if id.is_empty() {
        return None;
    }
    let want = replayed_add_text_identity(text);
    if want.is_empty() {
        return None;
    }
    let components = element::parse(full_content).ok()?;
    components.into_iter().find_map(|component| {
        if !element::is_tracked_work_component(&component.name) {
            return None;
        }
        let (_, items, _) = parse_items(component.content(full_content));
        items
            .into_iter()
            .any(|existing| {
                let existing_payload = if existing.continuation.is_empty() {
                    existing.text.clone()
                } else {
                    format!("{}\n{}", existing.text, existing.continuation)
                };
                existing.id == id
                    && existing.state != PendingState::Done
                    && replayed_add_text_identity(&existing_payload) == want
            })
            .then(|| component.name.clone())
    })
}

/// Enforce that an explicit new tracked-work id has exactly one active meaning
/// in the document after insertion.
pub fn ensure_new_item_explicit_id_available(full_content: &str, item: &str) -> Result<()> {
    let Some(collision) = explicit_new_item_id_collision(full_content, item) else {
        return Ok(());
    };
    let candidate = collision.candidate_id;
    let sources = collision.sources.join(" + ");
    bail!(
        "pending add: refusing to add item with explicit id `#{candidate}` — that identity is already active under {sources}. Each #id must have exactly one active meaning per document so `do #id`, queue generation, and \"top backlog item\" stay unambiguous (#preset-item-id-collision-enforce). Choose a different id, or rename the existing {sources} entry first."
    );
}

pub fn find_open_tracked_work_component_in_content(
    content: &str,
    id: &str,
) -> Result<element::Component> {
    let id = normalize_pending_id(id);
    let components = element::parse(content).context("failed to parse components")?;
    components
        .into_iter()
        .find(|component| {
            if !element::is_tracked_work_component(&component.name) {
                return false;
            }
            let (_, items, _) = parse_items(component.content(content));
            items
                .into_iter()
                .any(|item| item.id == id && item.state != PendingState::Done)
        })
        .with_context(|| format!("id not found in backlog/icebox: {id}"))
}

/// The tracked-work component that still lists `id` as a checked `[x]` item:
/// completed but not yet reaped into `agent:done` (`#reportcompletereap`).
pub fn find_completed_tracked_work_component_in_content(
    content: &str,
    id: &str,
) -> Option<element::Component> {
    let id = normalize_pending_id(id);
    if id.is_empty() {
        return None;
    }
    element::parse(content).ok()?.into_iter().find(|component| {
        element::is_tracked_work_component(&component.name)
            && parse_items(component.content(content))
                .1
                .into_iter()
                .any(|item| item.id == id && item.is_done())
    })
}

pub fn open_tracked_work_component_name_in_content(
    content: &str,
    id: &str,
) -> Result<Option<String>> {
    let id = normalize_pending_id(id);
    let components = element::parse(content).context("failed to parse components")?;
    for component in components {
        if !element::is_tracked_work_component(&component.name) {
            continue;
        }
        let (_, items, _) = parse_items(component.content(content));
        if items
            .into_iter()
            .any(|item| item.id == id && item.state != PendingState::Done)
        {
            return Ok(Some(component.name));
        }
    }
    Ok(None)
}

pub fn content_has_resolved_tracked_work_id(content: &str, id: &str) -> Result<bool> {
    let id = normalize_pending_id(id);
    if id.is_empty() {
        return Ok(false);
    }

    let components = element::parse(content).context("failed to parse components")?;
    let archive_ref = format!("[#{id}]");
    for component in components {
        let body = component.content(content);
        if element::is_backlog_done_component(&component.name)
            && body
                .lines()
                .any(|line| line.to_ascii_lowercase().contains(&archive_ref))
        {
            return Ok(true);
        }
        if element::is_tracked_work_component(&component.name) {
            let (_, items, _) = parse_items(body);
            if items
                .into_iter()
                .any(|item| item.id == id && item.state == PendingState::Done)
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

pub fn trim_tracked_parent_prefix(line: &str) -> &str {
    let trimmed = line.trim();
    if let Some(rest) = trimmed.strip_prefix("- ") {
        return rest.trim_start();
    }

    let digit_len = trimmed.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digit_len == 0 {
        return trimmed;
    }
    let (_, tail) = trimmed.split_at(digit_len);
    let Some(tail) = tail.strip_prefix('.') else {
        return trimmed;
    };
    if !tail.starts_with(char::is_whitespace) {
        return trimmed;
    }
    tail.trim_start()
}

/// Restore `next`'s trailing-newline shape to match `original`.
///
/// A tracked-work body sits between its component's opening and closing
/// markers, so dropping its trailing newline welds the closing marker onto the
/// last item line — which the structural-target guard then rejects as
/// `non_standalone_component_marker:<component>:close:<line>` (`#backlogclosemarkeroffbyone`).
fn preserve_trailing_newline_shape(original: &str, mut next: String) -> String {
    match (original.ends_with('\n'), next.ends_with('\n')) {
        (true, false) if !next.is_empty() => next.push('\n'),
        (false, true) => {
            next.pop();
        }
        _ => {}
    }
    next
}

/// Remove tracked-work item(s) matching `target`.
///
/// `target` may be the hash id `backlog list` renders (`abc123` or `#abc123`),
/// a full item line in either `- [ ] [#abc123] text` or `[ ] [#abc123] text`
/// form, or the bare item text. Matching runs over parsed items so a
/// multi-line item's continuation lines are removed with it, and the body's
/// newline shape is preserved exactly; only when no item matches does this fall
/// back to raw line matching for non-item body text.
pub fn op_remove_matching_tracked_line(body: &str, target: &str, contains: bool) -> (String, bool) {
    let layout = PendingLayout::parse(body);
    let id = normalize_pending_id(target);
    let target_line = trim_tracked_parent_prefix(target);
    let matches_item = |item: &PendingItem| -> bool {
        if !id.is_empty() && item.id == id {
            return true;
        }
        let rendered = item.render();
        if contains {
            return rendered.contains(target) || item.continuation.contains(target);
        }
        let first_line = rendered.lines().next().unwrap_or_default();
        trim_tracked_parent_prefix(first_line) == target_line || item.text.trim() == target
    };

    if layout.items().iter().any(&matches_item) {
        let next = layout.remove_items_with_trailing_spill(matches_item);
        return (preserve_trailing_newline_shape(body, next.render()), true);
    }

    let mut out = String::with_capacity(body.len());
    let mut removed = false;
    for raw in body.split_inclusive('\n') {
        let line = raw.strip_suffix('\n').unwrap_or(raw);
        let matched = if contains {
            line.contains(target)
        } else {
            trim_tracked_parent_prefix(line) == target
        };
        if matched {
            removed = true;
        } else {
            out.push_str(raw);
        }
    }
    (preserve_trailing_newline_shape(body, out), removed)
}

/// Non-empty tracked-work body lines as rendered by the CLI list command.
pub fn printable_tracked_work_lines(body: &str) -> Vec<String> {
    body.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SymptomDedupeKey {
    pub invariant_id: String,
    pub document_id: String,
    pub component: String,
    pub content_hash: String,
}

impl SymptomDedupeKey {
    pub fn new(
        invariant_id: impl Into<String>,
        document_id: impl Into<String>,
        component: impl Into<String>,
        content_hash: impl Into<String>,
    ) -> Result<Self> {
        Ok(Self {
            invariant_id: validate_symptom_token("invariant", invariant_id.into())?,
            document_id: validate_symptom_token("document", document_id.into())?,
            component: validate_symptom_token("component", component.into())?,
            content_hash: validate_symptom_token("content_hash", content_hash.into())?,
        })
    }

    pub fn marker(&self) -> String {
        format!(
            "[symptom-key invariant={} document={} component={} content_hash={}]",
            self.invariant_id, self.document_id, self.component, self.content_hash
        )
    }

    pub fn log_fields(&self) -> String {
        format!(
            "invariant={} document={} component={} content_hash={}",
            self.invariant_id, self.document_id, self.component, self.content_hash
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingAddOutcome {
    pub body: String,
    pub id: String,
    pub inserted: bool,
    pub deduped_key: Option<SymptomDedupeKey>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingAddBatchItemOutcome {
    pub text: String,
    pub id: String,
    pub inserted: bool,
    pub deduped_key: Option<SymptomDedupeKey>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingAddBatchItemFailure {
    pub text: String,
    pub error: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingAddBatchOutcome {
    pub body: String,
    pub outcomes: Vec<PendingAddBatchItemOutcome>,
    pub failures: Vec<PendingAddBatchItemFailure>,
}

pub fn symptom_dedupe_key_from_text(text: &str) -> Result<Option<SymptomDedupeKey>> {
    let Some(marker_start) = text.find("[symptom-key ") else {
        return Ok(None);
    };
    let marker_body_start = marker_start + "[symptom-key ".len();
    let Some(marker_end_rel) = text[marker_body_start..].find(']') else {
        bail!("symptom-key marker is missing closing `]`");
    };
    let marker_body = &text[marker_body_start..marker_body_start + marker_end_rel];

    let mut invariant_id = None;
    let mut document_id = None;
    let mut component = None;
    let mut content_hash = None;
    for field in marker_body.split_whitespace() {
        let Some((name, value)) = field.split_once('=') else {
            bail!("symptom-key field must be key=value: {field}");
        };
        let slot = match name {
            "invariant" => &mut invariant_id,
            "document" => &mut document_id,
            "component" => &mut component,
            "content_hash" => &mut content_hash,
            _ => bail!("unknown symptom-key field `{name}`"),
        };
        if slot.is_some() {
            bail!("duplicate symptom-key field `{name}`");
        }
        *slot = Some(validate_symptom_token(name, value.to_string())?);
    }

    Ok(Some(SymptomDedupeKey::new(
        invariant_id.context("symptom-key missing invariant")?,
        document_id.context("symptom-key missing document")?,
        component.context("symptom-key missing component")?,
        content_hash.context("symptom-key missing content_hash")?,
    )?))
}

fn validate_symptom_token(field: &str, value: String) -> Result<String> {
    if value.trim().is_empty() {
        bail!("symptom-key {field} must not be empty");
    }
    if value.trim() != value || !value.chars().all(is_symptom_token_char) {
        bail!("symptom-key {field} must be a single field-safe token: {value}");
    }
    Ok(value)
}

fn is_symptom_token_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.' | ':' | '/')
}

fn strip_symptom_dedupe_key_marker(text: &str) -> String {
    let Some(marker_start) = text.find("[symptom-key ") else {
        return text.trim().to_string();
    };
    let marker_body_start = marker_start + "[symptom-key ".len();
    let Some(marker_end_rel) = text[marker_body_start..].find(']') else {
        return text.trim().to_string();
    };
    let marker_end = marker_body_start + marker_end_rel + 1;
    let mut out = String::with_capacity(text.len());
    out.push_str(&text[..marker_start]);
    out.push_str(&text[marker_end..]);
    collapse_inline_spaces(&out)
}

fn symptom_evidence_line(text: &str) -> String {
    let evidence = strip_symptom_dedupe_key_marker(text);
    if evidence.is_empty() {
        "  evidence: repeated symptom".to_string()
    } else {
        format!("  evidence: {evidence}")
    }
}

fn append_unique_continuation_line(continuation: &str, line: &str) -> String {
    if continuation
        .lines()
        .any(|existing| existing.trim() == line.trim())
    {
        return continuation.to_string();
    }
    let mut out = continuation.to_string();
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(line);
    out.push('\n');
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LeadingCustomIdPrefix {
    Explicit,
    Bracketed,
    BarePlaceholder,
}

fn detect_leading_custom_id_prefix(text: &str) -> Option<LeadingCustomIdPrefix> {
    let trimmed = text.trim_start();
    if trimmed.starts_with("id=") {
        return Some(LeadingCustomIdPrefix::Explicit);
    }
    let after_hash = trimmed.strip_prefix("[#")?;
    let close = after_hash.find(']')?;
    if close == 0 {
        Some(LeadingCustomIdPrefix::BarePlaceholder)
    } else {
        Some(LeadingCustomIdPrefix::Bracketed)
    }
}

pub(crate) fn ensure_no_leading_custom_id_prefix(text: &str, context: &str) -> Result<()> {
    match detect_leading_custom_id_prefix(text) {
        None => Ok(()),
        Some(LeadingCustomIdPrefix::BarePlaceholder) => bail!(
            "{}: bare `[#]` placeholder is invalid — omit it or use `id=<id> <text>`",
            context
        ),
        Some(LeadingCustomIdPrefix::Explicit) | Some(LeadingCustomIdPrefix::Bracketed) => bail!(
            "{}: duplicate leading custom id prefix in item text — use exactly one leading `id=<id>` or `[#id]` prefix",
            context
        ),
    }
}

pub fn ensure_no_new_leading_custom_id_prefix(
    item_id: &str,
    text: &str,
    existing_ids: &HashSet<String>,
    context: &str,
) -> Result<()> {
    match detect_leading_custom_id_prefix(text) {
        None => Ok(()),
        Some(LeadingCustomIdPrefix::BarePlaceholder) => bail!(
            "{}: bare `[#]` placeholder is invalid — omit it or use `id=<id> <text>`",
            context
        ),
        Some(LeadingCustomIdPrefix::Explicit) => bail!(
            "{}: duplicate leading custom id prefix in item text — use exactly one leading `id=<id>` or `[#id]` prefix",
            context
        ),
        Some(LeadingCustomIdPrefix::Bracketed) if existing_ids.contains(item_id) => Ok(()),
        Some(LeadingCustomIdPrefix::Bracketed) => bail!(
            "{}: duplicate leading custom id prefix in item text — use exactly one leading `id=<id>` or `[#id]` prefix",
            context
        ),
    }
}

fn extract_inline_tag_id(text: &str) -> Option<(String, String)> {
    let mut search_from = 0;
    while search_from < text.len() {
        let remaining = &text[search_from..];
        let pos = match remaining.find("[#") {
            Some(p) => p,
            None => break,
        };
        let abs_pos = search_from + pos;
        let after_open = match text.get(abs_pos + 2..) {
            Some(s) => s,
            None => {
                search_from = abs_pos + 2;
                continue;
            }
        };
        let close = match after_open.find(']') {
            Some(c) => c,
            None => {
                search_from = abs_pos + 2;
                continue;
            }
        };
        let raw_id = &after_open[..close];
        if !raw_id.is_empty() && is_valid_pending_id(raw_id) {
            let tag_end = abs_pos + 2 + close + 1;
            let before = text[..abs_pos].trim_end();
            let after = text[tag_end..].trim_start();
            let new_text = if before.is_empty() {
                after.to_string()
            } else if after.is_empty() {
                before.to_string()
            } else {
                format!("{} {}", before, after)
            };
            if !new_text.is_empty() {
                return Some((raw_id.to_lowercase(), new_text));
            }
        }
        search_from = abs_pos + 2;
    }
    None
}

/// Promote a leading bare `#tag` to the item id. A bare leading tag is treated
/// as the caller's intended id when it is a clean pending id (ASCII alphanumeric
/// plus hyphen) immediately followed by whitespace and more item text. Mid-text
/// `#tag` references are never promoted — only a tag at the very front of the
/// line qualifies, and a trailing non-whitespace char (e.g. `=` in
/// `#lazilyspecpin=Pin …`) disqualifies it so compound topic labels keep their
/// auto hash id. Returns `(id, remaining_text)` or `None`.
///
/// This closes the "agent-doc ignores the explicit id" gap: an agent that adds
/// `#mergestatemachine3 JB+VSCode report…` now gets `[#mergestatemachine3] …`
/// instead of a generated hash with the tag left dangling in the text.
/// Split leading bracketed **state** tags (`[operator-verify]`, `[clean-session]`,
/// `[focused-cycle]`, `[recommended]`, ...) off the front of an item's text.
///
/// `#operatorverifyliveid`: those tags are queue/closeout metadata, not identity.
/// A bracketed custom id (`[#id]`) is NOT a state tag and is left in place — it
/// has its own parser that runs earlier.
///
/// Returns `(tags, remainder)`; `tags` is the joined tag prefix, trimmed.
fn split_leading_state_tags(text: &str) -> (&str, &str) {
    let mut rest = text.trim_start();
    let start = rest;
    let mut consumed = 0;
    while let Some(after_open) = rest.strip_prefix('[') {
        // `[#id]` is a custom id, not a state tag.
        if after_open.starts_with('#') {
            break;
        }
        let Some(close) = after_open.find(']') else {
            break;
        };
        let tag = &after_open[..close];
        if tag.is_empty() || !tag.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            break;
        }
        let next = after_open[close + 1..].trim_start();
        consumed = start.len() - next.len();
        rest = next;
    }
    (start[..consumed].trim_end(), rest)
}

fn leading_bare_tag_id(text: &str) -> Option<(String, String)> {
    // Look past any leading state tag for the caller's explicit id, then put the
    // tag back on the item text. Without this, `[operator-verify] #someid text`
    // discards `#someid` and mints a slug from the tag's own words — so every
    // `[operator-verify]` item derives the SAME id and collides.
    let (state_tags, trimmed) = split_leading_state_tags(text);
    let after_hash = trimmed.strip_prefix('#')?;
    let end = after_hash
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
        .unwrap_or(after_hash.len());
    if end == 0 {
        return None;
    }
    let token = &after_hash[..end];
    if !is_valid_pending_id(token) {
        return None;
    }
    // The token must be terminated by whitespace (not punctuation like `=`), and
    // there must be remaining item text — a bare `#tag` that IS the whole line is
    // a reference, not an id request, and is left untouched.
    let separator = after_hash[end..].chars().next()?;
    if !separator.is_whitespace() {
        return None;
    }
    let rest = after_hash[end..].trim_start();
    if rest.is_empty() {
        return None;
    }
    let rest = if state_tags.is_empty() {
        rest.to_string()
    } else {
        format!("{state_tags} {rest}")
    };
    Some((token.to_lowercase(), rest))
}

/// The id of an active item in `body` that a leading bare-`#tag` add already
/// produced: same inferred id, same text up to whitespace.
fn replayed_bare_tag_add(body: &str, text: &str) -> Option<String> {
    let (tag, cleaned) = leading_bare_tag_id(text.trim())?;
    let id = normalize_pending_id(&tag);
    let want = replayed_add_text_identity(&cleaned);
    if id.is_empty() || want.is_empty() {
        return None;
    }
    let (_, items, _) = parse_items(body);
    items
        .into_iter()
        .find(|existing| {
            let payload = if existing.continuation.is_empty() {
                existing.text.clone()
            } else {
                format!("{}\n{}", existing.text, existing.continuation)
            };
            existing.id == id
                && existing.state != PendingState::Done
                && replayed_add_text_identity(&payload) == want
        })
        .map(|existing| existing.id)
}

fn custom_id_error(raw_id: &str) -> anyhow::Error {
    anyhow!(
        "pending add: invalid custom id `{}` — ids must be non-empty ASCII alphanumeric strings (hyphen allowed)",
        raw_id.trim()
    )
}

fn parse_explicit_custom_id_prefix(rest: &str) -> Result<(Option<String>, String)> {
    let Some((raw_id, remainder)) = rest.split_once(char::is_whitespace) else {
        bail!(
            "pending add: custom id prefix must be followed by item text (expected `id=<id> <text>`)"
        );
    };
    let custom_id = raw_id.trim().trim_start_matches('#');
    if custom_id.is_empty() {
        bail!("pending add: empty custom id after `id=` — expected `id=<id> <text>`");
    }
    if !is_valid_pending_id(custom_id) {
        return Err(custom_id_error(raw_id));
    }
    let remainder = remainder.trim();
    if remainder.is_empty() {
        bail!(
            "pending add: custom id prefix must be followed by item text (expected `id=<id> <text>`)"
        );
    }
    ensure_no_leading_custom_id_prefix(remainder, "pending add")?;
    Ok((Some(custom_id.to_lowercase()), remainder.to_string()))
}

fn parse_bracketed_custom_id_prefix(trimmed: &str) -> Result<(Option<String>, String)> {
    let Some(after_hash) = trimmed.strip_prefix("[#") else {
        return Ok((None, trimmed.to_string()));
    };
    let Some(close) = after_hash.find(']') else {
        return Ok((None, trimmed.to_string()));
    };
    let raw_id = &after_hash[..close];
    let remainder = after_hash[close + 1..].trim_start();
    if raw_id.is_empty() {
        bail!("pending add: bare `[#]` placeholder is invalid — use `id=<id> <text>` or omit it");
    }
    if !is_valid_pending_id(raw_id) {
        return Err(custom_id_error(raw_id));
    }
    if remainder.is_empty() {
        bail!(
            "pending add: bracketed custom id prefix must be followed by item text (expected `[#id] <text>`)"
        );
    }
    ensure_no_leading_custom_id_prefix(remainder, "pending add")?;
    Ok((Some(raw_id.to_lowercase()), remainder.to_string()))
}

fn parse_custom_id_prefix(text: &str) -> Result<(Option<String>, String)> {
    let trimmed = text.trim();
    if let Some(rest) = trimmed.strip_prefix("id=") {
        return parse_explicit_custom_id_prefix(rest);
    }
    reject_edit_shaped_id_prefix(trimmed)?;
    parse_bracketed_custom_id_prefix(trimmed)
}

/// `#addvseditidsyntax`: reject `--backlog-add "<id>=<text>"`.
///
/// `--backlog-edit` takes `<id>=<new text>`; `--backlog-add` takes
/// `id=<custom> <text>` — the literal keyword `id`. The same `=` separator means
/// opposite things, and getting it wrong FAILED SILENTLY: the whole string became
/// the item body, so `--backlog-add "resumeuuidstallsdrain=#agent-doc-bug FIXED
/// in 0.35.201..."` produced an item whose text opened with a stray
/// `resumeuuidstallsdrain=` and whose id was auto-derived from the following
/// words as `resumeuuidstallsdrainbug`. Three items in
/// `tasks/agent-doc/agent-doc-bugs2.md` were written that way on 2026-08-09
/// before anyone noticed — the id an agent later cites resolves to nothing,
/// which is exactly what the coined-id guard exists to prevent.
///
/// Fail closed instead. A backlog item legitimately opening with `word=` is
/// rare, and the error names both correct forms, so the cost of a false
/// positive is one rephrase; the cost of the silent accept is a corrupted
/// record nobody sees.
fn reject_edit_shaped_id_prefix(trimmed: &str) -> Result<()> {
    let Some((head, _)) = trimmed.split_once(char::is_whitespace) else {
        return Ok(());
    };
    let Some((candidate_id, after_equals)) = head.split_once('=') else {
        return Ok(());
    };
    // `=` must separate a plausible id from real text — not appear mid-token
    // (`a=b=c`) or open the value (`x= y`).
    if after_equals.is_empty() && !head.ends_with('=') {
        return Ok(());
    }
    let candidate_id = candidate_id.trim();
    // A LEADING `#` is a different, already-decided syntax: `#lazilyspecpin=Pin
    // the vocabulary` is a compound topic label, and
    // `op_add_leading_bare_tag_with_trailing_equals_keeps_auto_hash` pins that
    // the `=` disqualifies promotion and the full text is preserved. The
    // mistake this guard catches has no `#` — it is an id typed as if for
    // `--backlog-edit`.
    if candidate_id.starts_with('#')
        || candidate_id.is_empty()
        || !is_valid_pending_id(candidate_id)
    {
        return Ok(());
    }
    bail!(
        "pending add: `{candidate_id}=` looks like `--backlog-edit` syntax. `--backlog-edit` takes \
         `<id>=<new text>`; add takes the literal keyword `id`: `id={candidate_id} <text>` (or \
         `[#{candidate_id}] <text>`). Accepting this silently would file the item with \
         `{candidate_id}=` inside its body and an auto-generated id, so the id you meant would \
         resolve to nothing later. If the text really must start with `{candidate_id}=`, rephrase \
         it or pass an explicit `id=<id> ` prefix first."
    )
}

/// Return the explicit, caller-provided custom id from a `--pending-add` item
/// string (`id=<id> <text>` or `[#<id>] <text>`), normalized (lowercase, no
/// `#`). Returns `None` for auto-id items (no explicit prefix) and for malformed
/// prefixes — callers that need the strict parse error use the add path itself.
/// Used by mutation-time collision enforcement (#preset-item-id-collision-enforce)
/// so an explicit id that collides with a prompt preset or active item id is
/// rejected before the add is written.
/// The id a caller **asked for**, if any.
///
/// `#baretagidcollide`: only `id=<id>` and `[#id]` are explicit requests. A
/// leading bare `#tag` is an *inference* the add path makes so that, for
/// example, `[operator-verify] #someid text` keeps `#someid` instead of
/// deriving a slug from the tag's own words. Treating that inference as an
/// explicit request made a document-wide classification tag single-use: the
/// first `--backlog-add "#agent-doc-bug ..."` claimed the id and every later
/// one failed closed, even though the caller never asked for an id at all.
/// Observed twice on `tasks/agent-doc/agent-doc-bugs2.md`.
///
/// The spec's rule is that auto-id adds are never blocked, so the inference now
/// degrades to an auto id on collision (see [`inferred_bare_tag_id_if_free`])
/// rather than failing the turn. An explicit `id=` / `[#id]` collision still
/// fails closed — that one really is an ambiguous request.
pub fn explicit_custom_id(item: &str) -> Option<String> {
    match parse_custom_id_prefix(item) {
        Ok((id, _)) => id,
        Err(_) => None,
    }
}

/// `#trackedworkdropped`: backlog/icebox/review adds and edits refuse item
/// text carrying a literal component marker, naming the item; a backtick-quoted
/// marker is prose and is accepted.
#[test]
fn add_and_edit_refuse_literal_component_marker_in_item_text() {
    let body = "- [ ] [#keep] keep me\n";
    let err = op_add(body, "quote <!-- /agent:run --> verbatim", "doc", false)
        .expect_err("a live marker must be refused")
        .to_string();
    assert!(err.starts_with("pending add: item "), "{err}");
    assert!(err.contains("quote <!-- /agent:run --> verbatim"), "{err}");
    let err = op_edit(body, "keep", "now <!-- agent:queue --> here")
        .expect_err("a live marker must be refused")
        .to_string();
    assert!(err.starts_with("pending edit: item "), "{err}");
    let (added, _) = op_add(body, "quote `<!-- /agent:run -->` safely", "doc", false)
        .expect("a quoted marker is prose");
    assert!(added.contains("`<!-- /agent:run -->`"), "{added}");
}

#[test]
fn add_rejects_edit_shaped_id_prefix_instead_of_swallowing_it() {
    // The exact string that produced `#resumeuuidstallsdrainbug` on
    // `tasks/agent-doc/agent-doc-bugs2.md`.
    let err = parse_custom_id_prefix("resumeuuidstallsdrain=#agent-doc-bug FIXED in 0.35.201.")
        .expect_err("edit-shaped add input must fail closed, not become body text");
    let err = err.to_string();
    assert!(
        err.contains("--backlog-edit") && err.contains("id=resumeuuidstallsdrain "),
        "the error must name both forms so the fix is obvious: {err}"
    );

    // The correct add form is untouched.
    let (id, text) = parse_custom_id_prefix("id=resumeuuidstallsdrain #agent-doc-bug FIXED")
        .expect("the documented add form still parses");
    assert_eq!(id.as_deref(), Some("resumeuuidstallsdrain"));
    assert_eq!(text, "#agent-doc-bug FIXED");

    // So is the bracketed compatibility form, and plain auto-id text.
    let (id, _) = parse_custom_id_prefix("[#someid] some text").expect("bracketed form");
    assert_eq!(id.as_deref(), Some("someid"));
    let (id, text) = parse_custom_id_prefix("just ordinary item text").expect("auto id");
    assert_eq!(id, None);
    assert_eq!(text, "just ordinary item text");
}

/// The guard must not start rejecting ordinary prose. Only a leading token whose
/// pre-`=` part is a VALID id shape is ambiguous with edit syntax.
#[test]
fn add_still_accepts_prose_that_merely_contains_an_equals() {
    for text in [
        "a == b is not an assignment in this context",
        "set queue_active: true =/= flipping go mode",
        "fix the x = y + 1 off-by-one in the parser",
        "kernel arg root=/dev/sda1 breaks the initramfs",
        // A leading bare tag with `=` is a compound topic label, not an id
        // request — see `op_add_leading_bare_tag_with_trailing_equals_keeps_auto_hash`.
        "#lazilyspecpin=Pin the vocabulary",
    ] {
        let (id, body) = parse_custom_id_prefix(text)
            .unwrap_or_else(|e| panic!("prose must still add cleanly: {text:?} -> {e}"));
        assert_eq!(id, None, "{text:?} must not be read as a custom id");
        assert_eq!(body, text);
    }
}

#[test]
fn existing_item_may_keep_leading_alias_tag() {
    let mut existing_ids = HashSet::new();
    existing_ids.insert("yckq".to_string());

    ensure_no_new_leading_custom_id_prefix(
        "yckq",
        "[#ss01] ShipStation fix",
        &existing_ids,
        "pending/backlog patch",
    )
    .expect("existing alias tag should not be rejected");
}

#[test]
fn new_item_still_rejects_leading_alias_tag() {
    let existing_ids = HashSet::new();
    let err = ensure_no_new_leading_custom_id_prefix(
        "yckq",
        "[#ss01] ShipStation fix",
        &existing_ids,
        "pending/backlog patch",
    )
    .expect_err("new item alias tag should still be rejected");
    assert!(
        err.to_string()
            .contains("duplicate leading custom id prefix"),
        "unexpected error: {}",
        err
    );
}

/// Serialize items back to a body string.
#[allow(dead_code)]
pub fn render_items(prelude: &str, items: &[PendingItem], postlude: &str) -> String {
    let mut out = String::new();
    let ordered_mode = items.iter().any(|item| item.marker.is_ordered());
    let mut ordered_index = 1usize;
    out.push_str(prelude);
    if !prelude.is_empty() && !prelude.ends_with('\n') {
        out.push('\n');
    }
    for item in items {
        let render = if ordered_mode {
            let render = item.render_with_ordered_index(Some(ordered_index));
            ordered_index += 1;
            render
        } else {
            item.render()
        };
        out.push_str(&render);
        if item.continuation.is_empty() || !item.continuation.ends_with('\n') {
            out.push('\n');
        }
    }
    if !postlude.is_empty() {
        out.push_str(postlude);
        if !postlude.ends_with('\n') {
            out.push('\n');
        }
    }
    out
}

/// Remove a tracked item by id and return the updated body plus the removed item.
pub fn op_take_item(body: &str, id: &str) -> Result<(String, PendingItem)> {
    let id = normalize_pending_id(id);
    let layout = PendingLayout::parse(body);
    let mut taken = None;
    let rewritten = layout.replace_items(|item| {
        if item.id == id {
            taken = Some(item.clone());
            None
        } else {
            Some(item.clone())
        }
    });
    let Some(item) = taken else {
        bail!("id not found in pending list: {}", id);
    };
    Ok((rewritten.render(), item))
}

/// Remove every item whose id matches `id`, returning the rewritten body and
/// the removed items. Unlike [`op_take_item`] (which keeps a single
/// representative and errors on a miss), this collapses duplicate-id entries in
/// one pass and returns them all — used by `--review-remove` so a duplicated
/// review id (e.g. an interleaved finalize that wrote the same `#id` twice) can
/// be cleared without an ambiguous edit-by-id.
pub fn op_take_all_by_id(body: &str, id: &str) -> (String, Vec<PendingItem>) {
    let id = normalize_pending_id(id);
    let layout = PendingLayout::parse(body);
    let mut taken = Vec::new();
    let rewritten = layout.replace_items(|item| {
        if item.id == id {
            taken.push(item.clone());
            None
        } else {
            Some(item.clone())
        }
    });
    (rewritten.render(), taken)
}

/// Collapse runs of identical same-id entries to a single representative,
/// preserving first-seen order. Two items are "identical" when their id, state,
/// gate type, text, and continuation all match — this targets the exact-dup
/// shape an interleaved finalize produces, never distinct items that merely
/// share an id (those remain so an ambiguity warning still surfaces). Returns
/// the rewritten body and the ids that had duplicates removed.
pub fn op_dedupe_identical_items(body: &str) -> (String, Vec<String>) {
    let layout = PendingLayout::parse(body);
    let mut seen: Vec<PendingItem> = Vec::new();
    let mut deduped_ids: Vec<String> = Vec::new();
    let rewritten = layout.replace_items(|item| {
        if seen.iter().any(|prev| prev == item) {
            if !deduped_ids.contains(&item.id) {
                deduped_ids.push(item.id.clone());
            }
            None
        } else {
            seen.push(item.clone());
            Some(item.clone())
        }
    });
    (rewritten.render(), deduped_ids)
}

/// Insert an existing tracked item at the first item slot of a component body.
pub fn op_insert_item_first(body: &str, item: PendingItem) -> String {
    let mut layout = PendingLayout::parse(body);
    layout.insert_first_item(item);
    layout.render()
}

/// Append existing tracked items after the current item list, preserving order.
pub fn op_append_items(body: &str, items: &[PendingItem]) -> String {
    let mut layout = PendingLayout::parse(body);
    let insert_at = layout
        .segments
        .iter()
        .rposition(|segment| matches!(segment, PendingSegment::Item { .. }))
        .map(|idx| idx + 1)
        .unwrap_or_else(|| layout.first_item_index().unwrap_or(layout.segments.len()));
    layout.ensure_separator_before(insert_at);
    for (offset, item) in items.iter().enumerate() {
        layout.segments.insert(
            insert_at + offset,
            PendingSegment::Item {
                item: item.clone(),
                has_newline: true,
            },
        );
    }
    layout.render()
}

/// Extract all items matching `state`, returning the updated body and removed items.
///
/// A malformed flush-left text segment immediately following a matching item is
/// part of that item's logical block. Carry it with the item so callers that
/// move items between components cannot strand stale prose in the source
/// component. Structural headings/comments remain in place.
pub fn op_take_items_by_state(body: &str, state: PendingState) -> (String, Vec<PendingItem>) {
    let layout = PendingLayout::parse(body);
    let mut taken = Vec::new();
    let mut segments = Vec::with_capacity(layout.segments.len());
    let mut index = 0usize;
    while index < layout.segments.len() {
        match &layout.segments[index] {
            PendingSegment::Item { item, .. } if item.state == state => {
                let mut moved_item = item.clone();
                index += 1;
                while let Some(PendingSegment::Text(raw)) = layout.segments.get(index) {
                    let Some((moved_text, keep_text)) = split_reapable_trailing_text_segment(raw)
                    else {
                        segments.push(PendingSegment::Text(raw.clone()));
                        index += 1;
                        break;
                    };
                    moved_item.continuation.push_str(&moved_text);
                    index += 1;
                    if !keep_text.is_empty() {
                        segments.push(PendingSegment::Text(keep_text));
                        break;
                    }
                }
                taken.push(moved_item);
            }
            segment => {
                segments.push(segment.clone());
                index += 1;
            }
        }
    }
    (PendingLayout { segments }.render(), taken)
}

/// Extract non-done items with ids in `ids`, returning the updated body and removed items.
pub fn op_take_active_items_by_ids(
    body: &str,
    ids: &HashSet<String>,
) -> (String, Vec<PendingItem>) {
    if ids.is_empty() {
        return (body.to_string(), Vec::new());
    }
    let ids: HashSet<String> = ids.iter().map(|id| normalize_pending_id(id)).collect();
    let layout = PendingLayout::parse(body);
    let mut taken = Vec::new();
    let rewritten = layout.replace_items(|item| {
        if !item.is_done() && ids.contains(&item.id) {
            taken.push(item.clone());
            None
        } else {
            Some(item.clone())
        }
    });
    (rewritten.render(), taken)
}

pub fn canonicalize_preserving_non_item_lines(body: &str) -> String {
    PendingLayout::parse(body).render()
}

fn parse_pending_edit_payload(new_text: &str) -> Result<(String, String)> {
    element::ensure_item_text_has_no_live_component_marker("pending edit", new_text)?;
    let synthetic = format!("- [ ] [#edit] {}", new_text);
    let layout = PendingLayout::parse(&synthetic);
    let items = layout.items();
    if items.len() != 1 {
        bail!(
            "pending edit: multiline text may only describe one parent item; use indented continuation lines for child subtasks"
        );
    }
    if layout
        .non_item_segments()
        .into_iter()
        .any(|segment| !segment.trim().is_empty())
    {
        bail!(
            "pending edit: multiline text may only contain indented continuation lines after the first line"
        );
    }
    let mut item = items.into_iter().next().expect("single parsed edit item");
    if !item.continuation.is_empty() && !item.continuation.ends_with('\n') {
        item.continuation.push('\n');
    }
    Ok((item.text, item.continuation))
}

/// Canonicalize a multiline add into one tracked item.
///
/// Unlike edits, adds are also fed from captured operator prompts, whose
/// continuation lines are ordinary flush-left Markdown. Storing the whole
/// payload in `PendingItem::text` made those lines render outside the item;
/// completing the item could then leave a fenced prompt body behind as
/// unreachable component residue (`#componentresidue`). Keep the first line as
/// the item text and indent every later flush-left line so the parser owns it as
/// continuation. Existing indentation is preserved.
fn normalize_pending_add_payload(text: &str) -> Result<(String, String)> {
    let text = text.trim();
    // `#trackedworkdropped`: a literal component marker inserted verbatim
    // breaks the document's component structure and the write is refused.
    element::ensure_item_text_has_no_live_component_marker("pending add", text)?;
    let (first, rest) = text.split_once('\n').unwrap_or((text, ""));
    let first = first.trim().to_string();
    if first.is_empty() {
        bail!("pending add: text must be non-empty");
    }
    if rest.is_empty() {
        return Ok((first, String::new()));
    }

    let mut continuation = String::new();
    for line in rest.lines() {
        if line.is_empty() {
            continuation.push('\n');
        } else {
            if !is_indented_continuation_line(line) {
                continuation.push_str("  ");
            }
            continuation.push_str(line);
            continuation.push('\n');
        }
    }
    Ok((first, continuation))
}

fn trim_boundary_blank_segments(mut segments: Vec<String>) -> Vec<String> {
    while matches!(segments.first(), Some(segment) if segment.trim().is_empty()) {
        segments.remove(0);
    }
    while matches!(segments.last(), Some(segment) if segment.trim().is_empty()) {
        segments.pop();
    }
    segments
}

pub fn preserves_non_item_structure(lhs: &str, rhs: &str) -> bool {
    trim_boundary_blank_segments(PendingLayout::parse(lhs).non_item_segments())
        == trim_boundary_blank_segments(PendingLayout::parse(rhs).non_item_segments())
}

pub fn merge_partial_backlog_prefix(current_body: &str, target_body: &str) -> Option<String> {
    let current = PendingLayout::parse(current_body);
    let target = PendingLayout::parse(target_body);

    let current_texts: Vec<(usize, String)> = current
        .segments
        .iter()
        .enumerate()
        .filter_map(|(idx, segment)| match segment {
            PendingSegment::Text(raw) if !raw.trim().is_empty() => Some((idx, raw.clone())),
            _ => None,
        })
        .collect();
    let target_texts: Vec<String> = target
        .segments
        .iter()
        .filter_map(|segment| match segment {
            PendingSegment::Text(raw) if !raw.trim().is_empty() => Some(raw.clone()),
            _ => None,
        })
        .collect();

    if current_texts.is_empty()
        || target_texts.is_empty()
        || target_texts.len() >= current_texts.len()
        || !target_texts
            .iter()
            .zip(current_texts.iter())
            .all(|(target_text, (_, current_text))| target_text == current_text)
    {
        return None;
    }

    let tail_start = current_texts[target_texts.len()].0;
    let mut segments = target.segments.clone();
    segments.extend(current.segments[tail_start..].iter().cloned());
    Some(PendingLayout { segments }.render())
}

/// Find open tracked-work rows (`- [ ] [#id] ...`) that live outside the live
/// `agent:backlog`, for the preflight and session-check shadow-backlog guard.
///
/// Invariant (GH #275): the scan reads only bytes where a drifted backlog row
/// can hide: stray prose, HTML comments, and non-component sections. It skips
/// every component whose rows are not backlog copies: tracked work
/// (`backlog`/`review`/`icebox`), the `exchange` transcript, the `queue`
/// (directive heads cite ids), and the operator-owned `todo` checklist, whose
/// leading `[#id]` is the todo item's own id. Component exclusion is
/// structural; it never depends on whether a row also contains inline code.
///
/// Code exclusion (`#shadowbacklogscan`) is decided by the row head only: a
/// code block or backtick span covering the list marker, checkbox or `[#id]`
/// skips the row, while inline code later in the row text does not hide it.
pub fn detect_shadow_open_items(doc: &str) -> Result<ShadowPendingReport> {
    let components = agent_doc_element::element::parse(doc)?;
    let Some(backlog_component) = components
        .iter()
        .find(|component| agent_doc_element::element::is_backlog_component(&component.name))
    else {
        return Ok(ShadowPendingReport::default());
    };

    let (_, live_items, _) = parse_items(backlog_component.content(doc));
    let live_open_ids: HashSet<String> = live_items
        .into_iter()
        .filter(|item| !item.id.is_empty() && !item.is_done())
        .map(|item| item.id)
        .collect();

    let excluded_ranges: Vec<(usize, usize)> = components
        .iter()
        .filter(|component| {
            agent_doc_element::element::is_tracked_work_component(&component.name)
                || component.name == "exchange"
                // `agent:queue` `[#id]` / `do [#id]` heads are legitimate queue
                // references to backlog items, NOT shadow backlog items hiding in
                // commented-out prose. A reaped id's lingering queue head (e.g.
                // `[#jbacceptwedge]: 0.2.170 installed`) or any `#mirrorall`-mirrored
                // head must not be misclassified as an "open backlog item outside
                // the live backlog" and hard-wedge preflight — the done-strike
                // maintenance pass owns clearing resolved queue heads
                // (#qheadsync orphan-shadow). The shadow guard targets stray prose
                // (HTML comments, non-component sections), so exclude the queue too.
                || component.name == "queue"
                // GH #275: `agent:todo` is the operator-owned checklist
                // (`#operatortodo`). `--todo-add` writes `- [ ] [#id] <action>`
                // rows whose leading `[#id]` is the todo item's OWN id, drawn
                // from a separate namespace (allocated collision-free against
                // every tracked-work id). Such a row has the exact shape of an
                // open backlog item but is never a backlog copy, so reading it
                // as one made every `--todo-add` closeout INTERRUPT session-check
                // and refuse every later preflight. Exclusion is by component,
                // so it holds whether or not the row carries an inline code span.
                || agent_doc_element::todo::is_todo_component(&component.name)
        })
        .map(|component| (component.open_start, component.close_end))
        .collect();
    let code_ranges = agent_doc_element::element::find_code_ranges(doc);

    let mut report = ShadowPendingReport::default();
    let mut seen_ids = HashSet::new();
    let mut offset = 0usize;

    for (line_idx, raw_line) in doc.split_inclusive('\n').enumerate() {
        let line = raw_line.strip_suffix('\n').unwrap_or(raw_line);
        let line_start = offset;
        let line_end = offset + raw_line.len();
        offset = line_end;

        if excluded_ranges
            .iter()
            .any(|(start, end)| line_start < *end && line_end > *start)
        {
            continue;
        }
        let Some(item) = parse_item_line(line) else {
            continue;
        };
        if item.id.is_empty() || item.is_done() {
            continue;
        }
        // `#shadowbacklogscan`: only the row's head (list marker, checkbox and
        // `[#id]` token) decides whether it is quoted. A fenced/indented code
        // block covers the whole head, and a backtick span over the marker or
        // the `[#id]` quotes the row, so either skips it. Inline code AFTER the
        // id is ordinary row text: skipping the whole line on it hid every
        // drifted open row whose description mentioned `code`.
        let head_end = line_start + shadow_row_head_len(line, &item.id);
        if code_ranges
            .iter()
            .any(|(start, end)| line_start < *end && head_end > *start)
        {
            continue;
        }
        if !seen_ids.insert(item.id.clone()) {
            continue;
        }

        let shadow = ShadowPendingItem {
            id: item.id.clone(),
            text: item.text,
            line: line_idx + 1,
        };
        if live_open_ids.contains(&item.id) {
            report.duplicated_in_live_backlog.push(shadow);
        } else {
            report.shadow_only.push(shadow);
        }
    }

    Ok(report)
}

/// Byte length of an id-bearing row's head: everything up to and including its
/// leading `[#id]` token. `parse_item_line` reads the id from the first `[#`
/// after the list marker, checkbox and in-progress marker, none of which can
/// contain `[#`, so the first `[#` on the line is the id token. Falls back to
/// the whole line (the conservative pre-`#shadowbacklogscan` skip) if the
/// token cannot be located.
fn shadow_row_head_len(line: &str, id: &str) -> usize {
    let Some(open) = line.find("[#") else {
        return line.len();
    };
    let after = open + 2;
    match line[after..].find(']') {
        Some(close) if line[after..after + close].eq_ignore_ascii_case(id) => after + close + 1,
        _ => line.len(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DroppedBacklogItem {
    pub id: String,
    pub text: String,
}

impl DroppedBacklogItem {
    pub fn reference(&self) -> String {
        format!("#{}", self.id)
    }
}

pub fn format_dropped_refs(items: &[DroppedBacklogItem]) -> String {
    items
        .iter()
        .map(DroppedBacklogItem::reference)
        .collect::<Vec<_>>()
        .join(", ")
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DroppedBacklogReport {
    pub dropped: Vec<DroppedBacklogItem>,
}

/// Compare current document against a baseline to find open backlog items that
/// existed in the baseline but are completely absent from the current document.
///
/// "Completely absent" means the item's ID does not appear in:
/// - the live `agent:backlog` (any state: open, gated, or done)
/// - the `agent:icebox` component
/// - shadow/commented sections outside the live backlog
///
/// Items found in shadow sections are NOT reported here — the shadow guard
/// (`detect_shadow_open_items`) handles those separately.
///
/// `done_ids` allows callers to exclude items that were explicitly marked done
/// during the current cycle (from `cycle_state.pending_done_ids`).
#[allow(dead_code)]
pub fn detect_dropped_from_history(
    current_doc: &str,
    baseline_doc: &str,
    done_ids: &HashSet<String>,
) -> Result<DroppedBacklogReport> {
    detect_dropped_from_history_with_extra_current_ids(
        current_doc,
        baseline_doc,
        done_ids,
        &HashSet::new(),
    )
}

pub fn detect_dropped_from_history_with_extra_current_ids(
    current_doc: &str,
    baseline_doc: &str,
    done_ids: &HashSet<String>,
    extra_current_ids: &HashSet<String>,
) -> Result<DroppedBacklogReport> {
    let baseline_components = agent_doc_element::element::parse(baseline_doc)?;
    let Some(baseline_backlog) = baseline_components
        .iter()
        .find(|c| agent_doc_element::element::is_backlog_component(&c.name))
    else {
        return Ok(DroppedBacklogReport::default());
    };

    let (_, baseline_items, _) = parse_items(baseline_backlog.content(baseline_doc));
    let baseline_open: Vec<(String, String)> = baseline_items
        .into_iter()
        .filter(|item| !item.id.is_empty() && !item.is_done())
        .map(|item| (item.id, item.text))
        .collect();

    if baseline_open.is_empty() {
        return Ok(DroppedBacklogReport::default());
    }

    let current_components = agent_doc_element::element::parse(current_doc)?;

    let mut current_ids: HashSet<String> = HashSet::new();

    for comp in &current_components {
        if agent_doc_element::element::is_tracked_work_component(&comp.name) {
            let (_, items, _) = parse_items(comp.content(current_doc));
            for item in items {
                if !item.id.is_empty() {
                    current_ids.insert(item.id);
                }
            }
        } else if agent_doc_element::element::is_backlog_done_component(&comp.name) {
            current_ids.extend(extract_pending_ids_from_text(comp.content(current_doc)));
        }
    }
    current_ids.extend(extra_current_ids.iter().cloned());

    let excluded_ranges: Vec<(usize, usize)> = current_components
        .iter()
        .filter(|c| agent_doc_element::element::is_tracked_work_component(&c.name))
        .map(|c| (c.open_start, c.close_end))
        .collect();
    let code_ranges = agent_doc_element::element::find_code_ranges(current_doc);

    let mut offset = 0usize;
    for raw_line in current_doc.split_inclusive('\n') {
        let line = raw_line.strip_suffix('\n').unwrap_or(raw_line);
        let line_start = offset;
        let line_end = offset + raw_line.len();
        offset = line_end;

        if excluded_ranges
            .iter()
            .any(|(start, end)| line_start < *end && line_end > *start)
        {
            continue;
        }
        if code_ranges
            .iter()
            .any(|(start, end)| line_start < *end && line_end > *start)
        {
            continue;
        }

        if let Some(item) = parse_item_line(line)
            && !item.id.is_empty()
        {
            current_ids.insert(item.id);
        }
    }

    let mut dropped = Vec::new();
    for (id, text) in baseline_open {
        if done_ids.contains(&id) {
            continue;
        }
        if !current_ids.contains(&id) {
            dropped.push(DroppedBacklogItem { id, text });
        }
    }

    Ok(DroppedBacklogReport { dropped })
}

/// Active (open `[ ]`, not gated, not done) backlog item ids in document order.
///
/// Used by the `queue` attribute on `agent:backlog` / `agent:icebox` to
/// regenerate `agent:queue` `do [#id]` prompts (`#backlog-queue-sync-attr`).
/// Gated (`[/]`) and done (`[x]`) items are excluded — they are not actionable
/// queue targets. Items without an id are skipped.
pub fn active_item_ids(body: &str) -> Vec<String> {
    let today = today_civil_day();
    PendingLayout::parse(body)
        .items()
        .into_iter()
        .filter(|item| matches!(item.state, PendingState::Open) && !item.id.is_empty())
        .filter(|item| !item_precondition_unmet(&item.text, today))
        .map(|item| item.id.clone())
        .collect()
}

/// Strip every queue attempt marker from tracked-work rows (`#backlogrowmarker`).
///
/// Queue attempt markers (`📥 🟡 🚧 ☑️ ⚠️ 🔄` ...) belong only on queue rows;
/// a tracked row carrying one reads as that attempt state long after the
/// queue row was consumed (a `☑️` backlog row reads as done while still open).
/// Returns the rewritten body and whether any row changed.
pub fn strip_lifecycle_item_markers(body: &str) -> (String, bool) {
    let new_body = PendingLayout::parse(body).render();
    let changed = new_body != body;
    (new_body, changed)
}

fn item_has_enqueue_marker(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains(":inbox_tray:") || lower.split_whitespace().any(token_is_enqueue_marker)
}

fn token_is_enqueue_marker(token: &str) -> bool {
    let trimmed =
        token.trim_matches(|ch: char| matches!(ch, '[' | ']' | '(' | ')' | ':' | ',' | '.' | ';'));
    matches!(
        trimmed,
        "/enqueue" | "**enqueue**" | "__enqueue__" | "*enqueue*" | "_enqueue_" | "`enqueue`"
    )
}

/// Active open backlog item ids marked for one-shot queue insertion.
///
/// `:inbox_tray:`, `/enqueue`, and Markdown-decorated `enqueue` markers let
/// an item opt into queue population without requiring the whole component to
/// carry the `queue` attribute.
pub fn active_enqueue_item_ids(body: &str) -> Vec<String> {
    let today = today_civil_day();
    PendingLayout::parse(body)
        .items()
        .into_iter()
        .filter(|item| matches!(item.state, PendingState::Open) && !item.id.is_empty())
        .filter(|item| item_has_enqueue_marker(&item.text))
        .filter(|item| !item_precondition_unmet(&item.text, today))
        .map(|item| item.id.clone())
        .collect()
}

/// Active (open) backlog item ids paired with their priority rank, in document
/// order. Used to priority-order a synced `agent:queue` (`#backlog-priority-attribute`).
pub fn active_item_priorities(body: &str) -> Vec<(String, u8)> {
    let today = today_civil_day();
    PendingLayout::parse(body)
        .items()
        .into_iter()
        .filter(|item| matches!(item.state, PendingState::Open) && !item.id.is_empty())
        .filter(|item| !item_precondition_unmet(&item.text, today))
        .map(|item| (item.id.clone(), item_priority_rank(&item.text)))
        .collect()
}

/// Parse a `not-before=YYYY-MM-DD` scheduling precondition from an item's text
/// (`#backlog-not-before`). Returns the threshold as a day number (days since
/// 1970-01-01) so callers can compare it against [`today_civil_day`]. The token
/// must start at a word boundary so prose does not match, and only a strict
/// zero-or-more-digit `YYYY-MM-DD` is accepted; a malformed value is ignored (the
/// item is then treated as having no precondition rather than silently held).
pub fn item_not_before_day(text: &str) -> Option<i64> {
    const TOK: &str = "not-before=";
    let mut search = 0;
    while let Some(rel) = text[search..].find(TOK) {
        let idx = search + rel;
        let boundary_ok = idx == 0
            || !text[..idx]
                .chars()
                .next_back()
                .map(|c| c.is_ascii_alphanumeric() || c == '-')
                .unwrap_or(false);
        search = idx + TOK.len();
        if !boundary_ok {
            continue;
        }
        let value: String = text[search..]
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '-')
            .collect();
        if let Some(day) = parse_ymd_to_civil_day(&value) {
            return Some(day);
        }
    }
    None
}

fn parse_ymd_to_civil_day(value: &str) -> Option<i64> {
    let parts: Vec<&str> = value.split('-').collect();
    if parts.len() != 3 {
        return None;
    }
    let y: i64 = parts[0].parse().ok()?;
    let m: u32 = parts[1].parse().ok()?;
    let d: u32 = parts[2].parse().ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    Some(days_from_civil(y, m, d))
}

/// Days from 1970-01-01 for a proleptic Gregorian calendar date (Howard
/// Hinnant's `days_from_civil`). Negative before the epoch.
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = (if y >= 0 { y } else { y - 399 }) / 400;
    let yoe = y - era * 400;
    let mp = ((m + 9) % 12) as i64;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// Today as a day number (days since 1970-01-01, UTC) from the system clock,
/// for evaluating `not-before=` scheduling preconditions. Best-effort: a clock
/// before the epoch clamps to day 0.
pub fn today_civil_day() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| (d.as_secs() / 86_400) as i64)
        .unwrap_or(0)
}

/// True when an item's `not-before=` scheduling precondition is still in the
/// future relative to `today` (so it must be held out of the backlog→queue
/// sync). An item with no `not-before=` token, or with a threshold on/<= `today`,
/// is eligible (`#backlog-not-before`).
pub fn item_precondition_unmet(text: &str, today: i64) -> bool {
    item_not_before_day(text).is_some_and(|day| day > today)
}

/// Parse `after=#id` dependency tokens from an item's text
/// (`#queue-auto-dag-priority`). Declares that this item must be ordered *after*
/// each named id. Accepts repeated tokens and comma lists: `after=#a`,
/// `after=#a,#b`, `after=#a after=#b`. Ids are normalized lowercase with
/// `#`/`[`/`]` stripped; only valid pending ids are kept. The `after=` token must
/// start at a word boundary so prose like `hereafter=` does not match.
///
/// An upstream reference in the list (a URL such as
/// `after=https://github.com/o/r/pull/5`, or the `owner/repo#N` short form;
/// see [`after_upstream_ref_len`]) is not an id and is skipped here. The
/// queue's typed-condition reader gates on it instead (`#untilcondition`).
pub fn item_after_deps(text: &str) -> Vec<String> {
    let mut deps = Vec::new();
    let bytes = text.as_bytes();
    let mut search = 0;
    while let Some(rel) = text[search..].find(AFTER_ATTR) {
        let idx = search + rel;
        search = idx + AFTER_ATTR.len();
        if idx > 0 && bytes[idx - 1].is_ascii_alphanumeric() {
            continue;
        }
        let mut rest = &text[search..];
        loop {
            if let Some(len) = after_upstream_ref_len(rest) {
                rest = &rest[len..];
            } else {
                let part: String = rest
                    .chars()
                    .take_while(|c| {
                        c.is_ascii_alphanumeric() || matches!(c, '#' | '-' | '_' | '[' | ']')
                    })
                    .collect();
                rest = &rest[part.len()..];
                let id = part
                    .trim_matches(|c| matches!(c, '#' | '[' | ']'))
                    .to_ascii_lowercase();
                if !id.is_empty() && is_valid_pending_id(&id) {
                    deps.push(id);
                }
            }
            match rest.strip_prefix(',') {
                Some(next) => rest = next,
                None => break,
            }
        }
    }
    deps
}

/// The dependency attribute an item's text states its order with.
pub const AFTER_ATTR: &str = "after=";

/// When `value` (the text right after `after=`, or after a `,` in its list)
/// starts with an upstream reference rather than an id, the byte length of
/// that reference: up to the next whitespace or `,`.
///
/// A reference is a URL (`<scheme>://…`, or `github.com/…` without a
/// scheme) or the `owner/repo#N` short form. Whether it names a pull request
/// or an issue, or is malformed, is the typed-condition reader's question
/// (`#untilcondition`); the id reader only needs to keep it from becoming a
/// fake id such as `https`.
pub fn after_upstream_ref_len(value: &str) -> Option<usize> {
    let len = value
        .find(|c: char| c.is_whitespace() || c == ',')
        .unwrap_or(value.len());
    let token = &value[..len];
    let lower = token.to_ascii_lowercase();
    let scheme_len = lower
        .find("://")
        .filter(|at| *at > 0 && lower[..*at].chars().all(|c| c.is_ascii_alphanumeric()));
    let is_url = scheme_len.is_some()
        || lower.starts_with("github.com/")
        || lower.starts_with("www.github.com/");
    (is_url || is_owner_repo_number(token)).then_some(len)
}

/// `owner/repo#N`, with trailing `)`, `.`, `;` dropped.
fn is_owner_repo_number(token: &str) -> bool {
    let token = token.trim_end_matches([')', '.', ';']);
    let Some((slug, number)) = token.split_once('#') else {
        return false;
    };
    let Some((owner, repo)) = slug.split_once('/') else {
        return false;
    };
    let name = |part: &str| {
        !part.is_empty()
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    name(owner) && name(repo) && !number.is_empty() && number.chars().all(|c| c.is_ascii_digit())
}

/// Active (open) backlog item ids paired with their `after=#id` dependency ids,
/// in document order. Feeds the auto-dag queue ordering (`#queue-auto-dag-priority`).
pub fn active_item_after_deps(body: &str) -> Vec<(String, Vec<String>)> {
    PendingLayout::parse(body)
        .items()
        .into_iter()
        .filter(|item| matches!(item.state, PendingState::Open) && !item.id.is_empty())
        .map(|item| (item.id.clone(), item_after_deps(&item.text)))
        .collect()
}

/// Author-controlled execution-context tag literals on a backlog item
/// (`#goqueuestall`). They live as bracketed tokens in the item text alongside
/// markers like `[recommended]` / `[TOP]`, and gate whether a `go`-mode queue
/// may auto-drain the item in the current session type.
pub const CLEAN_SESSION_TAG: &str = "[clean-session]";
pub const OPERATOR_VERIFY_TAG: &str = "[operator-verify]";
pub const FOCUSED_CYCLE_TAG: &str = "[focused-cycle]";

/// Machine-readable execution-context attributes parsed from a backlog item's
/// text (`#goqueuestall`).
///
/// - `clean_session_required` — `[clean-session]`: the item must run from a
///   session WITHOUT a live editor-IPC listener; running it under a live IPC
///   listener risks closeout corruption, so go-mode skips it while live. NOTE
///   (`#qcontdrain`): `[clean-session]` items now DRAIN IN PLACE in the
///   in-session loop, so this flag no longer defers the continuation decision.
/// - `operator_verify_required` — `[operator-verify]`: completion needs
///   operator-driven live verification the agent cannot perform, so go-mode
///   never auto-drains it.
/// - `focused_cycle_required` — `[focused-cycle]` (`#qstallguard` Layer A): the
///   OPERATOR has declared that this item needs its own dedicated, operator-
///   initiated cycle (e.g. merge-core / supervisor-core work that needs
///   `make tmux-ci` across live panes), so it must NOT be auto-drained inside
///   the queue loop even though the agent could perform the work. This is the
///   ONLY sanctioned way to mark an agent-doable item non-loop-drainable: it
///   moves the "this needs a focused cycle" judgment OUT of the agent's prose
///   reading (where it became a stall excuse) and INTO a binary-read tag. The
///   agent must never re-derive non-drainability from an item's description —
///   absent this tag, a drainable head is drained.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExecutionContext {
    pub clean_session_required: bool,
    pub operator_verify_required: bool,
    pub focused_cycle_required: bool,
}

impl ExecutionContext {
    /// True when at least one deferral tag is present.
    pub fn is_deferred(&self) -> bool {
        self.clean_session_required || self.operator_verify_required || self.focused_cycle_required
    }

    /// True when the item is undrainable by the IN-SESSION queue loop — it needs a
    /// human (`[operator-verify]`) or a dedicated, freshly-cleared cycle
    /// (`[focused-cycle]`). `[clean-session]` is intentionally EXCLUDED: it
    /// drains in place (`#qcontdrain`). This is the single authority for
    /// "the in-session loop must not auto-drain this head" (`#qstallguard` Layer A).
    pub fn loop_undrainable(&self) -> bool {
        self.operator_verify_required || self.focused_cycle_required
    }

    /// True when the item is undrainable even by the SUPERVISOR clear-and-continue
    /// drain — it needs a human (`[operator-verify]`). Unlike
    /// [`Self::loop_undrainable`], `[focused-cycle]` is NOT supervisor-undrainable
    /// (`#qfocsup`): the supervisor idle-watch force-`/clear`s the session and
    /// re-dispatches a `[focused-cycle]` head to a genuinely fresh context, which
    /// is exactly the fresh cycle the tag demands. So a `[focused-cycle]` item is
    /// deferred by the in-session loop (which cannot give it fresh context) but
    /// DRAINED by the supervisor's clear-and-continue path instead of stranding the
    /// queue idle. `[clean-session]` drains everywhere.
    pub fn supervisor_undrainable(&self) -> bool {
        self.operator_verify_required
    }

    /// [`Self::loop_undrainable`] with the `[operator-verify]` gate treated as
    /// satisfied when the operator answered the queue head inline
    /// (`#opverifyanswered`).
    ///
    /// `[operator-verify]` defers a head because it needs a human to look at
    /// something the agent cannot. Once the operator writes that verdict into
    /// the head itself (`do [#id]: verified. looks good`), the human input has
    /// arrived and the gate is met. `[focused-cycle]` is deliberately NOT
    /// satisfied by a verdict — it asks for a fresh cycle, not an opinion.
    pub fn loop_undrainable_with_operator_verdict(&self, operator_answered: bool) -> bool {
        if operator_answered {
            self.focused_cycle_required
        } else {
            self.loop_undrainable()
        }
    }

    /// [`Self::supervisor_undrainable`] with an operator's inline verdict
    /// satisfying the `[operator-verify]` gate (`#opverifyanswered`).
    pub fn supervisor_undrainable_with_operator_verdict(&self, operator_answered: bool) -> bool {
        !operator_answered && self.supervisor_undrainable()
    }
}

/// True when the item text carries a `[clean-session]` tag token
/// (`#goqueuestall`). Matched case-insensitively as a whitespace-delimited
/// bracketed token so prose mentions of the word do not trip it.
pub fn item_clean_session_required(text: &str) -> bool {
    text_has_bracket_tag(text, "clean-session")
}

/// True when the item text carries an `[operator-verify]` tag token
/// (`#goqueuestall`).
pub fn item_operator_verify_required(text: &str) -> bool {
    text_has_bracket_tag(text, "operator-verify")
}

/// True when the item text carries a `[focused-cycle]` tag token
/// (`#qstallguard` Layer A).
pub fn item_focused_cycle_required(text: &str) -> bool {
    text_has_bracket_tag(text, "focused-cycle")
}

/// Parse all execution-context tags from an item's text (`#goqueuestall` /
/// `#qstallguard`).
pub fn item_execution_context(text: &str) -> ExecutionContext {
    ExecutionContext {
        clean_session_required: item_clean_session_required(text),
        operator_verify_required: item_operator_verify_required(text),
        focused_cycle_required: item_focused_cycle_required(text),
    }
}

/// `text` with the contents of every balanced inline code span (backtick
/// run to the matching run) blanked byte for byte, so byte offsets still
/// index the original text. An unbalanced backtick is ordinary prose.
///
/// `#ftquotedid`: a row that QUOTES another row (``the row `… [operator-verify]
/// [#q-…]` should have a count``) is about that row, not tagged like it. Every
/// row-marker detector reads the masked text, the same rule `1a497b2fc0`
/// applied to a quoted `[#id]`.
pub fn mask_inline_code_spans(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'`' {
            i += 1;
            continue;
        }
        let fence = bytes[i..].iter().take_while(|b| **b == b'`').count();
        let mut j = i + fence;
        let mut close = None;
        while j < bytes.len() {
            if bytes[j] == b'`' {
                let run = bytes[j..].iter().take_while(|b| **b == b'`').count();
                if run == fence {
                    close = Some(j);
                    break;
                }
                j += run;
                continue;
            }
            j += 1;
        }
        match close {
            Some(end) => {
                out.push_str(&text[copied..i]);
                out.extend(std::iter::repeat_n(' ', end + fence - i));
                i = end + fence;
                copied = i;
            }
            None => i += fence,
        }
    }
    out.push_str(&text[copied..]);
    out
}

/// Whether `text` carries `[tag]` as a whitespace-delimited token outside
/// inline code (`#ftquotedid`).
fn text_has_bracket_tag(text: &str, tag: &str) -> bool {
    mask_inline_code_spans(text)
        .split_whitespace()
        .any(|token| {
            let trimmed =
                token.trim_matches(|c: char| matches!(c, '(' | ')' | ',' | '.' | ';' | ':'));
            trimmed.len() == tag.len() + 2
                && trimmed.starts_with('[')
                && trimmed.ends_with(']')
                && trimmed[1..trimmed.len() - 1].eq_ignore_ascii_case(tag)
        })
}

/// Remove the `[clean-session]` / `[operator-verify]` execution-context tags
/// from display text (`#goqueuestall`), collapsing the whitespace they leave
/// behind. Mirrors how machine-only markers are kept out of rendered prose.
pub fn strip_execution_context_tags(text: &str) -> String {
    // A tag quoted inside inline code is part of the quote, not a tag
    // (`#ftquotedid`): it stays.
    let masked = mask_inline_code_spans(text);
    let kept: Vec<&str> = text
        .split_whitespace()
        .filter(|token| {
            let at = token.as_ptr() as usize - text.as_ptr() as usize;
            if masked[at..at + token.len()].trim().is_empty() {
                return true;
            }
            let trimmed =
                token.trim_matches(|c: char| matches!(c, '(' | ')' | ',' | '.' | ';' | ':'));
            !(trimmed.eq_ignore_ascii_case(CLEAN_SESSION_TAG)
                || trimmed.eq_ignore_ascii_case(OPERATOR_VERIFY_TAG)
                || trimmed.eq_ignore_ascii_case(FOCUSED_CYCLE_TAG))
        })
        .collect();
    kept.join(" ")
}

/// Active (open) backlog item ids paired with their parsed execution context,
/// in document order (`#goqueuestall`). Feeds the go-mode backlog→queue sync
/// skip and the queue-continuation drainable-head computation.
pub fn active_item_execution_contexts(body: &str) -> Vec<(String, ExecutionContext)> {
    PendingLayout::parse(body)
        .items()
        .into_iter()
        .filter(|item| matches!(item.state, PendingState::Open) && !item.id.is_empty())
        .map(|item| (item.id.clone(), item_execution_context(&item.text)))
        .collect()
}

/// Stable-sort the item lines of a pending body by per-item priority
/// (`#backlog-priority-attribute`), preserving every non-item segment (blank
/// lines, prose, ordered-list separators) at its original position. Returns
/// `Some(new_body)` when the order changes, `None` otherwise (idempotent).
pub fn sort_by_priority(body: &str) -> Option<String> {
    let layout = PendingLayout::parse(body);
    let positions: Vec<usize> = layout
        .segments
        .iter()
        .enumerate()
        .filter_map(|(i, s)| matches!(s, PendingSegment::Item { .. }).then_some(i))
        .collect();
    if positions.len() < 2 {
        return None;
    }
    let mut slots: Vec<(usize, PendingItem)> = positions
        .iter()
        .enumerate()
        .map(|(slot, &pos)| match &layout.segments[pos] {
            PendingSegment::Item { item, .. } => (slot, item.clone()),
            _ => unreachable!(),
        })
        .collect();
    let before: Vec<usize> = slots.iter().map(|(slot, _)| *slot).collect();
    slots.sort_by_key(|(_, item)| item_priority_rank(&item.text));
    let after: Vec<usize> = slots.iter().map(|(slot, _)| *slot).collect();
    if before == after {
        return None;
    }
    let mut segments = layout.segments.clone();
    for (target, &pos) in positions.iter().enumerate() {
        let item = slots[target].1.clone();
        if let PendingSegment::Item { has_newline, .. } = layout.segments[pos] {
            segments[pos] = PendingSegment::Item { item, has_newline };
        }
    }
    Some(PendingLayout { segments }.render())
}

pub fn extract_pending_ids_from_text(text: &str) -> HashSet<String> {
    let mut ids = HashSet::new();
    let mut rest = text;
    while let Some(start) = rest.find("[#") {
        let after = &rest[start + 2..];
        let Some(end) = after.find(']') else {
            break;
        };
        let id = &after[..end];
        if is_valid_pending_id(id) {
            ids.insert(id.to_ascii_lowercase());
        }
        rest = &after[end + 1..];
    }
    ids
}

/// Ordered unique bare `#id` references in free text.
///
/// Unlike [`extract_pending_ids_from_text`], this accepts both bracketed
/// `[#id]` and bare `#id` forms and preserves first-seen order. It is used by
/// prompt/directive parsers that need deterministic target order.
pub fn extract_pending_hash_ids(text: &str) -> Vec<String> {
    let mut ids = Vec::new();
    let chars = text.char_indices().collect::<Vec<_>>();
    let mut idx = 0usize;

    while idx < chars.len() {
        let (byte_idx, ch) = chars[idx];
        if ch != '#' {
            idx += 1;
            continue;
        }

        let start = byte_idx + ch.len_utf8();
        let mut end = start;
        let mut cursor = idx + 1;
        while cursor < chars.len() {
            let (next_byte, next_ch) = chars[cursor];
            if next_ch.is_ascii_alphanumeric() || next_ch == '-' || next_ch == '_' {
                end = next_byte + next_ch.len_utf8();
                cursor += 1;
                continue;
            }
            break;
        }

        if end > start {
            let id = normalize_pending_id(&text[start..end]);
            if !ids.iter().any(|existing| existing == &id) {
                ids.push(id);
            }
        }
        idx = cursor.max(idx + 1);
    }

    ids
}

/// Extract only each done/archive **item's own** `#id` — the FIRST `[#id]` on a
/// list-item line (`- <date> [#id] …` / `- [x] [#id] …`) — and ignore any other
/// `[#id]` cited in that item's prose.
///
/// `#donemirrorreap`: the whole-text [`extract_pending_ids_from_text`] harvests
/// every bracketed id anywhere in the text, so a `[#other]` cited inside one done
/// entry's body (e.g. "behind do `[#fullboundary]`" inside the `#ftstrike` entry)
/// is wrongly treated as done — which then falsely reaps a still-open `#other`
/// review/backlog mirror. An item's identity is its leading id, never a citation
/// in its description, so done-id collection must use this per-item extractor.
pub fn extract_done_item_own_ids(text: &str) -> HashSet<String> {
    let mut ids = HashSet::new();
    for line in text.lines() {
        let trimmed = line.trim_start();
        // Only list-item lines carry an item's own id; prose / continuation lines
        // contribute none (a cited id there is a reference, not an identity).
        if !(trimmed.starts_with("- ") || trimmed.starts_with("* ")) {
            continue;
        }
        // The item's own id is the FIRST bracketed id on the line; a leading
        // checkbox (`[x]` / `[ ]` / `[/]`) has no `#` so `find("[#")` skips it.
        if let Some(start) = trimmed.find("[#") {
            let after = &trimmed[start + 2..];
            if let Some(end) = after.find(']') {
                let id = &after[..end];
                if is_valid_pending_id(id) {
                    ids.insert(id.to_ascii_lowercase());
                }
            }
        }
    }
    ids
}

/// Generate a stable variable-width base32 hash. `width` is clamped to `[4, 8]`
/// — the spec §1 ceiling on collision extension.
///
/// Width-4 output is bit-identical to the pre-#14z4 `generate_hash` formula,
/// so lazy backfill on existing docs is a no-op.
pub fn generate_hash_n(text: &str, doc_id: &str, counter: u64, width: usize) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    hasher.update(b":");
    hasher.update(doc_id.as_bytes());
    hasher.update(b":");
    hasher.update(counter.to_le_bytes());
    let digest = hasher.finalize();

    // Base32 lowercase alphabet (no 0/1/8/9 per crockford would complicate collisions;
    // stick with full a-z/0-9 subset for simplicity).
    const ALPHABET: &[u8] = b"0123456789abcdefghjkmnpqrstvwxyz"; // 32 chars

    let width = width.clamp(4, 8);
    let mut out = String::with_capacity(width);

    // First 4 chars: preserve the original bit packing so width-4 output is
    // stable across the #14z4 refactor. (bottom 20 bits of b0<<16 | b1<<8 | b2)
    let b0 = digest[0] as u32;
    let b1 = digest[1] as u32;
    let b2 = digest[2] as u32;
    let v: u32 = (b0 << 16) | (b1 << 8) | b2;
    out.push(ALPHABET[((v >> 15) & 0x1f) as usize] as char);
    out.push(ALPHABET[((v >> 10) & 0x1f) as usize] as char);
    out.push(ALPHABET[((v >> 5) & 0x1f) as usize] as char);
    out.push(ALPHABET[(v & 0x1f) as usize] as char);

    // Extra chars (5..=8): draw from bytes 3..=5 of the digest. Same 5-bit
    // packing layout, starting from a fresh 24-bit window so layer N+1 is not
    // a mechanical continuation of layer N (prevents widening from aliasing
    // to a near-neighbor that also collides).
    if width > 4 {
        let e0 = digest[3] as u32;
        let e1 = digest[4] as u32;
        let e2 = digest[5] as u32;
        let extra: u32 = (e0 << 16) | (e1 << 8) | e2;
        for i in 0..(width - 4) {
            let shift = 15 - (i as u32) * 5;
            out.push(ALPHABET[((extra >> shift) & 0x1f) as usize] as char);
        }
    }
    out
}

/// Maximum length of a derived representative id, before any collision suffix.
const REPRESENTATIVE_ID_MAX_LEN: usize = 24;

/// How many representative keywords are joined into a derived id.
const REPRESENTATIVE_ID_WORDS: usize = 3;

/// Shortest keyword worth carrying into a representative id.
const REPRESENTATIVE_ID_MIN_WORD_LEN: usize = 3;

/// Structural noise and low-signal English that never distinguishes one tracked
/// item from another. `agent`/`doc` are included because nearly every item in an
/// agent-doc session document mentions them, so they carry no selectivity.
const REPRESENTATIVE_ID_STOPWORDS: &[&str] = &[
    "the", "and", "but", "for", "not", "are", "was", "were", "been", "being", "this", "that",
    "these", "those", "should", "would", "could", "will", "shall", "can", "may", "must", "does",
    "did", "done", "have", "has", "had", "with", "from", "into", "out", "over", "under", "again",
    "all", "any", "some", "more", "most", "than", "then", "when", "where", "which", "what", "why",
    "how", "its", "it", "you", "our", "we", "use", "used", "using", "make", "makes", "made",
    "please", "also", "still", "just", "only", "even", "new", "get", "gets", "set", "sets", "add",
    "adds", "via", "per", "each", "both", "there", "their", "they", "them", "here", "about",
    "instead", "rather", "because", "since", "while", "after", "before", "agent", "doc",
    "agentdoc",
];

/// Strip fenced blocks, inline code spans, and blockquoted context so a derived
/// id keys off the operator's own directive rather than pasted logs or a quoted
/// prior response.
fn representative_id_source(text: &str) -> String {
    // `#operatorverifyliveid`: a leading state tag is metadata shared by many
    // items, so letting it contribute words makes every `[operator-verify]` item
    // derive the same id. Identity comes from what the item is ABOUT.
    let (_, text) = split_leading_state_tags(text);
    let mut source = String::new();
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") || trimmed.starts_with('>') {
            break;
        }
        source.push_str(line);
        source.push('\n');
    }
    // Drop inline code spans: `do [#task-id]` contributes "task"/"id", which are
    // structural, not representative.
    let mut cleaned = String::with_capacity(source.len());
    let mut in_code = false;
    for ch in source.chars() {
        if ch == '`' {
            in_code = !in_code;
            cleaned.push(' ');
            continue;
        }
        if !in_code {
            cleaned.push(ch);
        }
    }
    // Drop `#tag` references. A tag in an item's text names OTHER work; minting
    // it as this item's identity would invent an id the operator never assigned
    // and collide with the thing being referenced.
    cleaned
        .split_whitespace()
        .filter(|word| !word.trim_start_matches(['[', '(']).starts_with('#'))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Derive a human-readable id from an item's own words, or `None` when the text
/// carries no distinctive keywords (an empty, emoji-only, or pure-boilerplate
/// item) and a surrogate hash is the honest answer.
///
/// Keywords are taken in document order rather than by frequency: the operator's
/// opening clause is the part that names the work, and order-preserving output
/// stays predictable and reproducible. Repeats are dropped so a text that leans
/// on one term still yields a distinguishing id.
pub fn derive_representative_id(text: &str) -> Option<String> {
    let source = representative_id_source(text);
    let mut words: Vec<String> = Vec::new();
    for raw in source
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
    {
        let word = raw.to_ascii_lowercase();
        if word.len() < REPRESENTATIVE_ID_MIN_WORD_LEN
            || word.chars().all(|c| c.is_ascii_digit())
            || REPRESENTATIVE_ID_STOPWORDS.contains(&word.as_str())
            || words.contains(&word)
        {
            continue;
        }
        words.push(word);
        if words.len() == REPRESENTATIVE_ID_WORDS {
            break;
        }
    }
    if words.is_empty() {
        return None;
    }
    let mut id = words.concat();
    if id.len() > REPRESENTATIVE_ID_MAX_LEN {
        id.truncate(REPRESENTATIVE_ID_MAX_LEN);
    }
    is_valid_pending_id(&id).then_some(id)
}

/// Assign an id that does not collide with `taken`.
///
/// Prefers a representative id derived from the item's own words
/// (`#freetextqueue` over `#0dsr`) so a queue head, commit message, or code
/// comment referencing it resolves to something a reader can place. Falls back
/// to the surrogate hash when the text yields no distinctive keywords, and
/// appends a short hash to a representative id that is already taken so
/// readability never costs uniqueness.
fn assign_unique_id(text: &str, doc_id: &str, taken: &HashSet<String>) -> String {
    if let Some(representative) = derive_representative_id(text) {
        if !taken.contains(&representative) {
            return representative;
        }
        for counter in 0..16u64 {
            let suffix = generate_hash_n(text, doc_id, counter, 4);
            let candidate = format!("{representative}-{suffix}");
            if !taken.contains(&candidate) {
                return candidate;
            }
        }
    }
    assign_unique_hash(text, doc_id, taken)
}

/// Assign a hash id that does not collide with `taken`.
///
/// Starts at width 4 and extends up to the spec §1 ceiling of 8. Counter
/// cycles within each width before widening — at width 4 that's ~1M values
/// before we touch width 5, so normal docs never widen in practice.
/// True when a non-item segment is debris from a component splice
/// (`#adbacklogorphanseg`).
///
/// Both signatures are taken from observed corruption, not guessed. Any line in
/// the segment matching either one condemns it — a splice can leave the heading
/// and the eaten-boundary fragment in a single text run.
fn text_is_splice_debris(text: &str) -> bool {
    text.lines().any(|line| {
        let trimmed = line.trim();
        // An exchange *response* heading. `### Active` / `### Later` are
        // legitimate section labels and must survive; `### Re:` is the response
        // block form and only reaches a tracked-work body by being spliced in.
        let is_response_heading = trimmed
            .trim_start_matches('#')
            .trim_start()
            .starts_with("Re:")
            && trimmed.starts_with('#');
        // An item whose leading `- [ ` was eaten, leaving the checkbox's closing
        // bracket immediately before its hash id.
        let has_orphaned_item_boundary = trimmed.contains("] [#");
        // Prompt-context manifests belong to the exchange input envelope. A
        // manifest in a tracked-work Text segment is necessarily a whole-block
        // splice from a response-cycle projection, even when its surrounding
        // Markdown fence otherwise looks like valid prose.
        let has_dynamic_context_manifest = trimmed.starts_with("<dynamic_context_ref ");
        is_response_heading || has_orphaned_item_boundary || has_dynamic_context_manifest
    })
}

fn dynamic_context_splice_end(segments: &[PendingSegment], start: usize) -> Option<usize> {
    let text_at = |index| match segments.get(index) {
        Some(PendingSegment::Text(raw)) => Some(raw.as_str()),
        _ => None,
    };
    let first = text_at(start)?;
    let first_is_fence = first.trim().starts_with("```") || first.trim().starts_with("~~~");
    let manifest_start = if first_is_fence {
        let next = text_at(start + 1)?;
        next.lines()
            .any(|line| line.trim().starts_with("<dynamic_context_ref "))
            .then_some(start + 1)?
    } else if first
        .lines()
        .any(|line| line.trim().starts_with("<dynamic_context_ref "))
    {
        start
    } else {
        return None;
    };

    let mut index = manifest_start;
    while let Some(raw) = text_at(index) {
        index += 1;
        if raw.contains("</dynamic_context_ref>") {
            if first_is_fence
                && text_at(index).is_some_and(|next| {
                    next.trim().starts_with("```") || next.trim().starts_with("~~~")
                })
            {
                index += 1;
            }
            return Some(index);
        }
    }
    None
}

/// Return the exclusive end of a complete top-level fenced agent-doc terminal
/// transcript (`#backlogfencedlogcleanup`).
///
/// Ordinary fenced prose remains valid operator content. The live corruption
/// shape is distinguished by the invocation prompt inside the fence, and an
/// unterminated fence fails closed so cleanup can never consume later items.
fn fenced_agent_doc_log_splice_end(segments: &[PendingSegment], start: usize) -> Option<usize> {
    let text_at = |index| match segments.get(index) {
        Some(PendingSegment::Text(raw)) => Some(raw.as_str()),
        _ => None,
    };
    let opening = text_at(start)?.trim_end_matches(['\r', '\n']);
    let fence_char = opening.chars().next()?;
    if !matches!(fence_char, '`' | '~') {
        return None;
    }
    let fence_len = opening.chars().take_while(|ch| *ch == fence_char).count();
    if fence_len < 3 {
        return None;
    }

    let mut contains_agent_doc_prompt = false;
    let mut index = start + 1;
    while let Some(raw) = text_at(index) {
        let line = raw.trim_end_matches(['\r', '\n']);
        let closing_len = line.chars().take_while(|ch| *ch == fence_char).count();
        let is_closing =
            closing_len >= fence_len && line[closing_len..].chars().all(char::is_whitespace);
        if is_closing {
            return contains_agent_doc_prompt.then_some(index + 1);
        }
        let trimmed = line.trim_start();
        let interactive = trimmed.starts_with('›');
        let command_line = trimmed
            .strip_prefix('›')
            .map(str::trim_start)
            .unwrap_or(trimmed);
        let mut words = command_line.split_whitespace();
        let executable = words.next().unwrap_or_default();
        let subcommand = words.next().unwrap_or_default();
        contains_agent_doc_prompt |= (interactive && executable == "agent-doc")
            || (executable.ends_with("/agent-doc") && subcommand == "start");
        index += 1;
    }
    None
}

/// True when `text` is nothing but a `do [#id]` queue directive.
///
/// `#adqueuelinephantomid`: this is the signature of an `agent:queue` line that
/// landed in the backlog body — the splice shape `#capturebacklogatomic` tracks.
/// A real backlog item describes work; a bare directive only points at an id
/// that already has its own row, so there is nothing to mint an id *for*.
///
/// Deliberately strict. Any prose beyond the directive means the row carries
/// its own content (a genuine item that happens to open with a directive, or a
/// splice that ate a real item's text — both must keep their id rather than be
/// silently dropped), so only an exact match qualifies.
fn text_is_bare_queue_directive_reference(text: &str) -> bool {
    let mut rest = text.trim();
    // Priority markers are cosmetic and may ride along on an absorbed line.
    let icons = agent_doc_frontmatter::frontmatter::queue_icons();
    loop {
        let before = rest.len();
        for marker in [
            icons.prioritized.as_str(),
            icons.agent_prioritized.as_str(),
            icons.claimed.as_str(),
            icons.running.as_str(),
            icons.seen.as_str(),
            icons.pending.as_str(),
            icons.reported.as_str(),
            icons.lost.as_str(),
            icons.reconciling.as_str(),
            icons.unknown.as_str(),
            icons.skipped.as_str(),
            icons.awaiting_operator.as_str(),
            "📌",
            "📍",
            "🟡",
            "🚧",
            "👀",
            "📥",
            "☑️",
            "📫",
            "📤",
            "⚠️",
            "🔄",
            "❔",
            "⏭️",
            "⏭",
            "⏳",
            ":pushpin:",
            "**pin**",
            "**prioritized**",
        ] {
            while let Some(stripped) = rest.strip_prefix(marker) {
                rest = stripped.trim_start();
            }
        }
        if let Some(after_marker) = [icons.operator_action.as_str(), "🙋"]
            .into_iter()
            .filter_map(|marker| rest.strip_prefix(marker).map(|tail| (marker.len(), tail)))
            .max_by_key(|(len, _)| *len)
            .map(|(_, tail)| tail.trim_start())
            && let Some(after_open) = after_marker.strip_prefix("[#")
            && let Some((_, after_id)) = after_open.split_once(']')
        {
            rest = after_id.trim_start();
        }
        if rest.len() == before {
            break;
        }
    }
    let Some(rest) = rest
        .strip_prefix("do ")
        .or_else(|| rest.strip_prefix("do\t"))
    else {
        return false;
    };
    let rest = rest.trim();
    let Some(rest) = rest.strip_prefix("[#") else {
        return false;
    };
    let Some(id) = rest.strip_suffix(']') else {
        return false;
    };
    !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn assign_unique_hash(text: &str, doc_id: &str, taken: &HashSet<String>) -> String {
    // Per-width retry budget: small because a single widening step gives
    // another 5 bits of entropy, which is a much bigger win than continuing
    // to spin at the old width.
    const RETRIES_PER_WIDTH: u64 = 4;
    let mut counter: u64 = 0;
    loop {
        // width = 4 + (counter / 4), clamped at 8 (spec §1 ceiling).
        // Once we hit width 8, keep spinning counter forever — at 40 bits of
        // entropy a further collision is effectively impossible in practice.
        let width = std::cmp::min(4 + (counter / RETRIES_PER_WIDTH) as usize, 8);
        let id = generate_hash_n(text, doc_id, counter, width);
        if !taken.contains(&id) {
            return id;
        }
        counter = counter.saturating_add(1);
    }
}

/// Assign a nested subtask id using the parent id as a visible prefix.
///
/// Shape: `<parent_id>-<suffix>`, where `suffix` is a stable 4..=8 char hash.
fn assign_unique_child_hash(
    parent_id: &str,
    text: &str,
    doc_id: &str,
    taken: &HashSet<String>,
) -> String {
    const RETRIES_PER_WIDTH: u64 = 4;
    let seed = format!("{parent_id}:{text}");
    let mut counter: u64 = 0;
    loop {
        let width = std::cmp::min(4 + (counter / RETRIES_PER_WIDTH) as usize, 8);
        let suffix = generate_hash_n(&seed, doc_id, counter, width);
        let candidate = format!("{parent_id}-{suffix}");
        if !taken.contains(&candidate) {
            return candidate;
        }
        counter = counter.saturating_add(1);
    }
}

fn split_indent(line: &str) -> (&str, &str) {
    let idx = line
        .char_indices()
        .find_map(|(idx, ch)| (!ch.is_whitespace()).then_some(idx))
        .unwrap_or(line.len());
    line.split_at(idx)
}

/// Prompt blocker fields are review metadata. Older backfills may have
/// decorated these protocol-owned bullets with a generated child checklist ID.
fn prompt_blocker_field<'a>(line: &'a str, parent_id: &str) -> Option<&'a str> {
    let text = if let Some(text) = line.strip_prefix("- [ ] [#") {
        let (id, text) = text.split_once("] ")?;
        let suffix = id.strip_prefix(parent_id)?.strip_prefix('-')?;
        if !(4..=8).contains(&suffix.len()) || !is_valid_pending_id(suffix) {
            return None;
        }
        text
    } else {
        line.strip_prefix("- ")?
    };
    ["**Complete by:**", "**Prompt:**", "**Evidence:**"]
        .iter()
        .any(|label| text.starts_with(label))
        .then_some(text)
}

fn normalize_nested_subtasks(
    continuation: &str,
    parent_id: &str,
    doc_id: &str,
    taken: &mut HashSet<String>,
    is_prompt_blocker: bool,
) -> (String, bool) {
    if continuation.is_empty() {
        return (String::new(), false);
    }

    let literal_ranges = agent_doc_element::element::find_markdown_literal_ranges(continuation);
    let mut changed = false;
    let mut out = String::with_capacity(continuation.len());
    let mut offset = 0usize;
    for raw_line in continuation.split_inclusive('\n') {
        let line_start = offset;
        offset += raw_line.len();
        let has_newline = raw_line.ends_with('\n');
        let line = raw_line.strip_suffix('\n').unwrap_or(raw_line);
        if !is_indented_continuation_line(line) {
            out.push_str(raw_line);
            continue;
        }

        let (indent, trimmed) = split_indent(line);
        let marker = line_start + indent.len();
        if literal_ranges
            .iter()
            .any(|(start, end)| marker >= *start && marker < *end)
        {
            out.push_str(raw_line);
            continue;
        }
        if is_prompt_blocker && let Some(field) = prompt_blocker_field(trimmed, parent_id) {
            out.push_str(indent);
            out.push_str("- ");
            out.push_str(field);
            if has_newline {
                out.push('\n');
            }
            changed |= trimmed.strip_prefix("- ") != Some(field);
            continue;
        }
        let Some(mut child) = parse_item_line(trimmed) else {
            out.push_str(raw_line);
            continue;
        };

        let duplicate_existing_id = !child.id.is_empty() && taken.contains(&child.id);
        if child.id.is_empty() || duplicate_existing_id {
            child.id = assign_unique_child_hash(parent_id, &child.text, doc_id, taken);
            taken.insert(child.id.clone());
            changed = true;
        } else {
            taken.insert(child.id.clone());
        }

        let rendered = child.render();
        if rendered != trimmed {
            changed = true;
        }
        out.push_str(indent);
        out.push_str(&rendered);
        if has_newline {
            out.push('\n');
        }
    }
    (out, changed)
}

/// Lazy backfill: ensure every item has a hash id and a checkbox.
///
/// - Items missing a hash get a new one (guaranteed unique within the component).
/// - Checkboxes are normalized (default `[ ]`).
/// - Returns `(new_body, changed)`. `changed = false` when the body was already canonical.
pub fn backfill(body: &str, doc_id: &str, existing_ids: &HashSet<String>) -> (String, bool) {
    let (body, changed, _dropped) = backfill_reporting_dropped_text(body, doc_id, existing_ids);
    (body, changed)
}

/// [`backfill`], additionally returning any non-item text it removed
/// (`#adbacklogorphanseg`).
///
/// Deleting operator-visible text is the one thing this codebase treats as
/// absolute, so the drop is never silent: callers that hold a file path log every
/// removed segment to `ops.log`, which makes the deletion auditable and
/// recoverable from git rather than a mystery later. `backfill` keeps its
/// signature for the callers that have no path to log against.
pub fn backfill_reporting_dropped_text(
    body: &str,
    doc_id: &str,
    existing_ids: &HashSet<String>,
) -> (String, bool, Vec<String>) {
    let (mut layout, dropped_text) = PendingLayout::parse(body).drop_spliced_non_item_text();
    let mut changed = layout.repair_split_explicit_id_rows();
    let items = layout.items();
    let mut taken: HashSet<String> = existing_ids.clone();
    for item in &items {
        if !item.id.is_empty() {
            taken.insert(item.id.clone());
        }
    }

    let mut prompt_blocker_opener = false;
    layout.segments.retain_mut(|segment| {
        let PendingSegment::Item { item, .. } = segment else {
            if let PendingSegment::Text(raw) = segment
                && !raw.trim().is_empty()
            {
                prompt_blocker_opener = raw.trim_end() == PROMPT_BLOCKER_OPEN_MARKER;
            }
            return true;
        };
        let is_prompt_blocker =
            std::mem::take(&mut prompt_blocker_opener) && item.state == PendingState::Gated;
        // Drop content-less items: a bullet with no description text and no
        // continuation carries no information (typically a stray empty `- [ ]`
        // from an editor/IPC insertion). Backfilling it would manufacture a
        // phantom `[#hash]` id for an empty line — the "description disappeared"
        // bug (#icebox-empty-item-phantom-id) — so remove it instead. This also
        // self-heals an already-cemented id-only empty item (`- [ ] [#hash]`).
        if item.text.trim().is_empty() && item.continuation.trim().is_empty() {
            changed = true;
            return false;
        }
        // Same class, different disguise (`#adqueuelinephantomid`). A row whose
        // whole text is a bare `do [#other]` queue directive is an absorbed
        // `agent:queue` line, not a work item — it describes nothing and points
        // at an id that already has its own row. Backfilling it mints a
        // synthetic id for a pointer, and the `queue` backlog attribute then
        // mirrors that id back out as a head (`do [#7h6r]`) which NO response
        // can ever answer: the agent sees and quotes the referenced prompt
        // (`do [#preflightinbinary]`), so the directive-response materializer
        // logs `found=false`, the reap strands a retained document-write
        // intent, and `preflight` refuses every subsequent cycle while
        // `session-check` reports ok — an unrecoverable circle observed
        // 2026-07-26 on tasks/agent-doc/agent-doc-bugs2.md (#7h6r, #f5gn).
        //
        // Only ever a *mint*-time guard: an item that already carries an id may
        // be referenced from `agent:done` or a queue head, so dropping it here
        // would trade one silent loss for another. Repairing cemented rows is
        // an explicit edit, not a backfill side effect.
        if item.id.is_empty()
            && item.continuation.trim().is_empty()
            && text_is_bare_queue_directive_reference(&item.text)
        {
            changed = true;
            return false;
        }
        if item.id.is_empty() {
            let id = assign_unique_hash(&item.text, doc_id, &taken);
            taken.insert(id.clone());
            item.id = id;
            changed = true;
        }
        let (continuation, nested_changed) = normalize_nested_subtasks(
            &item.continuation,
            &item.id,
            doc_id,
            &mut taken,
            is_prompt_blocker,
        );
        if nested_changed {
            item.continuation = continuation;
            changed = true;
        }
        true
    });

    let new_body = layout.render();

    // Also mark as changed when the canonical render differs from the input
    // (e.g., legacy whitespace / missing checkbox normalization).
    if new_body != body {
        changed = true;
    }
    if !dropped_text.is_empty() {
        changed = true;
    }
    (new_body, changed, dropped_text)
}

/// Render a tracked-work component body in canonical form, assigning any
/// missing ids against an otherwise empty active-id registry.
pub fn canonicalize_tracked_work_body(body: &str, doc_id: &str) -> String {
    let (canonical, _) = backfill(body, doc_id, &HashSet::new());
    canonical
}

/// Reap `[x]` items. `[/]` (gated) items are never reaped.
/// Returns `(new_body, removed_ids)`.
#[allow(dead_code)]
pub fn reap(body: &str) -> Result<(String, Vec<String>)> {
    let (new_body, removed) = reap_with_items(body)?;
    let ids = removed.iter().map(|i| i.id.clone()).collect();
    Ok((new_body, ids))
}

/// Reap `[x]` items and return the removed items (with text), not just ids.
/// Used by preflight to archive reaped items to an `agent:done` component.
pub fn reap_with_items(body: &str) -> Result<(String, Vec<PendingItem>)> {
    let layout = PendingLayout::parse(body);
    let items = layout.items();
    let missing_done: Vec<&PendingItem> = items
        .iter()
        .filter(|item| item.is_done() && item.id.is_empty())
        .collect();
    if !missing_done.is_empty() {
        let refs = missing_done
            .iter()
            .map(|item| format!("\"{}\"", item.text))
            .collect::<Vec<_>>()
            .join(", ");
        bail!(
            "pending reap requires ids for completed items; run backfill first (missing ids on done item(s): {})",
            refs
        );
    }
    let mut removed = Vec::new();
    let mut segments = Vec::with_capacity(layout.segments.len());
    let mut index = 0usize;
    while index < layout.segments.len() {
        match &layout.segments[index] {
            PendingSegment::Text(raw) => {
                segments.push(PendingSegment::Text(raw.clone()));
                index += 1;
            }
            PendingSegment::Item { item, has_newline } => {
                if !item.is_done() {
                    segments.push(PendingSegment::Item {
                        item: item.clone(),
                        has_newline: *has_newline,
                    });
                    index += 1;
                    continue;
                }

                let mut removed_item = item.clone();
                let mut next_index = index + 1;
                while let Some(PendingSegment::Text(raw)) = layout.segments.get(next_index) {
                    if let Some((reap_text, keep_text)) = split_reapable_trailing_text_segment(raw)
                    {
                        removed_item.continuation.push_str(&reap_text);
                        next_index += 1;
                        if !keep_text.is_empty() {
                            segments.push(PendingSegment::Text(keep_text));
                            break;
                        }
                    } else {
                        segments.push(PendingSegment::Text(raw.clone()));
                        next_index += 1;
                        break;
                    }
                }
                if !removed_item.id.is_empty() {
                    removed.push(removed_item);
                }
                index = next_index;
            }
        }
    }
    let new_layout = PendingLayout { segments };
    if removed.is_empty() {
        return Ok((body.to_string(), removed));
    }
    let new_body = new_layout.render();
    Ok((new_body, removed))
}

/// Remove specific tracked items by id while preserving surrounding non-item
/// structure in the source body. Returns `(remaining_body, moved_body, matched_ids)`.
pub fn extract_items_by_id(body: &str, ids: &[String]) -> Result<(String, String, Vec<String>)> {
    let requested: Vec<String> = ids.iter().map(|id| id.trim().to_lowercase()).collect();
    let mut matched_ids = Vec::new();
    let mut moved_items = Vec::new();
    let remaining = PendingLayout::parse(body).replace_items(|item| {
        if requested.contains(&item.id) {
            matched_ids.push(item.id.clone());
            moved_items.push(item.clone());
            None
        } else {
            Some(item.clone())
        }
    });
    let moved_body = render_items("", &moved_items, "");
    Ok((remaining.render(), moved_body, matched_ids))
}

/// Detect reorder: returns `Some(current_order)` when id-sets match but order differs.
/// Returns `None` when id-sets differ or order is identical.
pub fn detect_reorder(snapshot_body: &str, current_body: &str) -> Option<Vec<String>> {
    let (_, snap_items, _) = parse_items(snapshot_body);
    let (_, cur_items, _) = parse_items(current_body);

    let snap_ids: Vec<String> = snap_items
        .iter()
        .filter(|i| !i.id.is_empty())
        .map(|i| i.id.clone())
        .collect();
    let cur_ids: Vec<String> = cur_items
        .iter()
        .filter(|i| !i.id.is_empty())
        .map(|i| i.id.clone())
        .collect();

    if snap_ids.len() != cur_ids.len() {
        return None;
    }
    let snap_set: HashSet<&String> = snap_ids.iter().collect();
    let cur_set: HashSet<&String> = cur_ids.iter().collect();
    if snap_set != cur_set {
        return None;
    }
    if snap_ids == cur_ids {
        return None;
    }
    Some(cur_ids)
}

/// Insert a new item at the beginning of the body. Binary assigns hash and `[ ]`
/// (or `[/]` if `gated`).
/// Returns `(new_body, assigned_id)`.
/// `#ah0s`: explicit insertion position for a newly added pending item. The
/// backlog is a priority-ordered pool with id-based consumption (not a stack or
/// queue), so position encodes author intent and is set explicitly when it
/// matters. `First` is the cheap default used by `--pending-add`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddPosition<'a> {
    /// Insert at the front of the active list (default).
    First,
    /// Append at the tail of the active list (before any trailing text).
    Last,
    /// Insert immediately after the existing item with this id.
    After(&'a str),
    /// Insert immediately before the existing item with this id.
    Before(&'a str),
}

pub fn op_add(body: &str, text: &str, doc_id: &str, gated: bool) -> Result<(String, String)> {
    op_add_at(body, text, doc_id, gated, AddPosition::First)
}

pub fn op_add_with_outcome(
    body: &str,
    text: &str,
    doc_id: &str,
    gated: bool,
) -> Result<PendingAddOutcome> {
    op_add_at_with_outcome(body, text, doc_id, gated, AddPosition::First)
}

/// [`op_add_with_outcome`] with ids reserved by other identity sources
/// (`#idcollisionnamespace`).
pub fn op_add_with_outcome_reserved(
    body: &str,
    text: &str,
    doc_id: &str,
    gated: bool,
    reserved: &HashSet<String>,
) -> Result<PendingAddOutcome> {
    op_add_at_with_outcome_reserved(body, text, doc_id, gated, AddPosition::First, reserved)
}

/// Prepend multiple new tracked-work items while preserving caller order.
///
/// Each single add prepends to the front, so the batch is applied in reverse and
/// item outcomes are returned in the caller's original order.
pub fn op_prepend_many_with_outcomes(
    body: &str,
    items: &[String],
    doc_id: &str,
    gated: bool,
) -> Result<PendingAddBatchOutcome> {
    op_prepend_many_with_outcomes_reserved(body, items, doc_id, gated, &HashSet::new())
}

/// [`op_prepend_many_with_outcomes`] with ids reserved by every active identity
/// source in the containing document (`#idcollisionnamespace`). A malformed or
/// conflicting item is reported in [`PendingAddBatchOutcome::failures`] without
/// discarding successful siblings from the same maintenance pass.
pub fn op_prepend_many_with_outcomes_reserved(
    body: &str,
    items: &[String],
    doc_id: &str,
    gated: bool,
    reserved: &HashSet<String>,
) -> Result<PendingAddBatchOutcome> {
    let mut body = body.to_string();
    let mut outcomes = Vec::with_capacity(items.len());
    let mut failures = Vec::new();
    for item in items.iter().rev() {
        match op_add_with_outcome_reserved(&body, item, doc_id, gated, reserved) {
            Ok(outcome) => {
                body = outcome.body;
                outcomes.push(PendingAddBatchItemOutcome {
                    text: item.clone(),
                    id: outcome.id,
                    inserted: outcome.inserted,
                    deduped_key: outcome.deduped_key,
                });
            }
            Err(error) => failures.push(PendingAddBatchItemFailure {
                text: item.clone(),
                error: format!("{error:#}"),
            }),
        }
    }
    outcomes.reverse();
    failures.reverse();
    Ok(PendingAddBatchOutcome {
        body,
        outcomes,
        failures,
    })
}

/// Position-aware variant of [`op_add`] (`#ah0s`). Assigns/validates the id and
/// dedups exactly like `op_add`, then inserts the new item at `position`.
/// `After`/`Before` error if the anchor id is absent.
pub fn op_add_at(
    body: &str,
    text: &str,
    doc_id: &str,
    gated: bool,
    position: AddPosition<'_>,
) -> Result<(String, String)> {
    let outcome = op_add_at_with_outcome(body, text, doc_id, gated, position)?;
    Ok((outcome.body, outcome.id))
}

/// Add a pending item and report whether it inserted a new item or attached
/// evidence to an existing symptom with the same de-duplication key.
pub fn op_add_at_with_outcome(
    body: &str,
    text: &str,
    doc_id: &str,
    gated: bool,
    position: AddPosition<'_>,
) -> Result<PendingAddOutcome> {
    op_add_at_with_outcome_reserved(body, text, doc_id, gated, position, &HashSet::new())
}

/// [`op_add_at_with_outcome`] with ids reserved by OTHER identity sources
/// (`agent:review`, prompt presets, sibling tracked-work lists).
///
/// `#idcollisionnamespace`: a derived id is suffixed when it duplicates one of
/// these, exactly as it already was for a duplicate within the target list.
/// Explicit ids keep their own dedicated cross-source guard
/// ([`ensure_new_item_explicit_id_available`]) so their error message stays
/// specific.
pub fn op_add_at_with_outcome_reserved(
    body: &str,
    text: &str,
    doc_id: &str,
    gated: bool,
    position: AddPosition<'_>,
    reserved: &HashSet<String>,
) -> Result<PendingAddOutcome> {
    let (custom_id, text) = parse_custom_id_prefix(text)?;
    let mut text = text.trim().to_string();
    if text.is_empty() {
        bail!("pending add: text must be non-empty");
    }
    if text.starts_with("[ ]")
        || text.starts_with("[/]")
        || text.starts_with("[x]")
        || text.starts_with("[X]")
    {
        bail!(
            "pending add: text must not start with a state marker ([ ], [/], [x]); use --pending-add-gated for gated items"
        );
    }

    let mut inline_custom_id = None;
    if custom_id.is_none()
        && let Some(existing_id) = replayed_bare_tag_add(body, &text)
    {
        // `#respondcloseoutbacklog`: this exact bare-tag add already landed
        // under its inferred id. A second application of the same mutation
        // (retained foreground write + captured-finalize resume) is a no-op —
        // without this it saw the id taken, took the `#baretagidcollide`
        // degrade path below, and filed the same item again under a coined id.
        return Ok(PendingAddOutcome {
            body: body.to_string(),
            id: existing_id,
            inserted: false,
            deduped_key: None,
        });
    }
    if custom_id.is_none() {
        // `#baretagidcollide`: the bare-tag id is inferred, not requested, so an
        // id that is already taken means "this was a classification tag, not an
        // id" — keep it as body text and take a generated id. Failing the add
        // here made a document-wide tag like `#agent-doc-bug` single-use.
        if let Some((tag_id, cleaned)) = leading_bare_tag_id(&text)
            .filter(|(id, _)| !reserved.contains(&normalize_pending_id(id)))
        {
            inline_custom_id = Some(tag_id);
            text = cleaned;
        } else if let Some((tag_id, cleaned)) = extract_inline_tag_id(&text)
            .filter(|(id, _)| !reserved.contains(&normalize_pending_id(id)))
        {
            inline_custom_id = Some(tag_id);
            text = cleaned;
        }
    }
    let (text, continuation) = normalize_pending_add_payload(&text)?;

    let mut layout = PendingLayout::parse(body);
    let items = layout.items();

    if let Some(key) = symptom_dedupe_key_from_text(&text)?
        && let Some(existing) = items
            .iter()
            .find(|item| {
                item.state != PendingState::Done
                    && symptom_dedupe_key_from_text(&item.text)
                        .ok()
                        .flatten()
                        .as_ref()
                        == Some(&key)
            })
            .cloned()
    {
        let evidence = symptom_evidence_line(&text);
        let rewritten = layout.replace_items(|item| {
            if item.id == existing.id {
                let mut next = item.clone();
                next.continuation = append_unique_continuation_line(&next.continuation, &evidence);
                Some(next)
            } else {
                Some(item.clone())
            }
        });
        return Ok(PendingAddOutcome {
            body: rewritten.render(),
            id: existing.id,
            inserted: false,
            deduped_key: Some(key),
        });
    }

    // Dedup: adding the same active item is idempotent. This matters for
    // closeout repair: a prior attempt may have captured the backlog item but
    // failed before committing the response, and the retry should satisfy the
    // capture guard without creating a duplicate row.
    //
    // `#nestedtodoadd`: the continuation is compared as replay identity, since
    // canonicalization stored this add's nested `  - child` lines as tracked
    // subtasks; a byte comparison filed a replayed add a second time.
    let same_item = |item: &PendingItem| {
        item.text == text
            && (item.continuation == continuation
                || replayed_add_text_identity(&format!("\n{}", item.continuation))
                    == replayed_add_text_identity(&format!("\n{continuation}")))
    };
    if let Some(existing) = items
        .iter()
        .find(|i| i.state != PendingState::Done && same_item(i))
    {
        return Ok(PendingAddOutcome {
            body: body.to_string(),
            id: existing.id.clone(),
            inserted: false,
            deduped_key: None,
        });
    }
    if items.iter().any(same_item) {
        bail!(
            "pending add: duplicate completed item text already exists: {}",
            text
        );
    }

    let mut taken: HashSet<String> = items
        .iter()
        .filter(|i| !i.id.is_empty())
        .map(|i| i.id.clone())
        .collect();

    let id = if let Some(custom_id) = custom_id {
        if taken.contains(&custom_id) {
            bail!("pending add: custom id already exists: {}", custom_id);
        }
        custom_id
    } else if let Some(inline_id) = inline_custom_id {
        if taken.contains(&inline_id) {
            bail!("pending add: inline tag id already exists: {}", inline_id);
        }
        inline_id
    } else {
        // Derived ids must dodge every active identity, not just this list's.
        let mut derived_taken = taken.clone();
        derived_taken.extend(reserved.iter().cloned());
        assign_unique_id(&text, doc_id, &derived_taken)
    };
    taken.insert(id.clone());

    let new_item = PendingItem {
        marker: PendingListMarker::Bullet,
        id: id.clone(),
        state: if gated {
            PendingState::Gated
        } else {
            PendingState::Open
        },
        gate_type: None,
        text,
        continuation,
    };
    match position {
        AddPosition::First => layout.insert_first_item(new_item),
        AddPosition::Last => {
            let index = layout.last_item_index_plus_one();
            layout.insert_item_at(index, new_item);
        }
        AddPosition::After(anchor) => {
            let anchor = normalize_pending_id(anchor);
            let Some(idx) = layout.item_segment_index(&anchor) else {
                bail!("pending add: anchor id not found for --pending-add-after: {anchor}");
            };
            layout.insert_item_at(idx + 1, new_item);
        }
        AddPosition::Before(anchor) => {
            let anchor = normalize_pending_id(anchor);
            let Some(idx) = layout.item_segment_index(&anchor) else {
                bail!("pending add: anchor id not found for --pending-add-before: {anchor}");
            };
            layout.insert_item_at(idx, new_item);
        }
    }
    Ok(PendingAddOutcome {
        body: layout.render(),
        id,
        inserted: true,
        deduped_key: None,
    })
}

/// Mark an item `[x]` by id. Phase 1: state-machine validation lives in
/// the upcoming `backlog_cmd` layer; this primitive forces Done unconditionally.
pub fn op_done(body: &str, id: &str) -> Result<String> {
    let id = normalize_pending_id(id);
    let mut found = false;
    let layout = PendingLayout::parse(body).replace_items(|item| {
        if item.id == id {
            found = true;
            let mut next = item.clone();
            next.state = PendingState::Done;
            next.gate_type = None;
            Some(next)
        } else {
            Some(item.clone())
        }
    });
    if !found {
        return Err(anyhow!("pending done: no item with id [#{}]", id));
    }
    Ok(layout.render())
}

/// Transition an item to `Gated` (`[/]`) by id.
///
/// - `Open → Gated`: state mutates.
/// - `Gated → Gated`: idempotent no-op (returns body unchanged).
/// - `Done → *`: error (cannot re-gate a completed item).
pub fn op_gate(body: &str, id: &str) -> Result<String> {
    let id = normalize_pending_id(id);
    let layout = PendingLayout::parse(body);
    let current = layout
        .items()
        .into_iter()
        .find(|item| item.id == id)
        .ok_or_else(|| anyhow!("pending gate: no item with id [#{}]", id))?;
    let transition = validate_transition(current.state, PendingOp::Gate)?;
    let mut found = false;
    let mut changed = false;
    let rewritten = layout.replace_items(|item| {
        if item.id != id {
            return Some(item.clone());
        }
        found = true;
        match transition {
            TransitionResult::Transition(next) => {
                changed = true;
                let mut next_item = item.clone();
                next_item.state = next;
                Some(next_item)
            }
            TransitionResult::NoOp => Some(item.clone()),
        }
    });
    debug_assert!(found, "validated item must be present during replacement");
    if !changed {
        Ok(body.to_string())
    } else {
        Ok(rewritten.render())
    }
}

/// Transition an item to `Open` (`[ ]`) by id.
///
/// - `Gated → Open`: state mutates.
/// - `Open → *`: error (no source `[/]`).
/// - `Done → *`: error (cannot ungate a completed item).
pub fn op_ungate(body: &str, id: &str) -> Result<String> {
    let id = normalize_pending_id(id);
    let layout = PendingLayout::parse(body);
    let current = layout
        .items()
        .into_iter()
        .find(|item| item.id == id)
        .ok_or_else(|| anyhow!("pending ungate: no item with id [#{}]", id))?;
    let transition = validate_transition(current.state, PendingOp::Ungate)?;
    let mut found = false;
    let mut changed = false;
    let rewritten = layout.replace_items(|item| {
        if item.id != id {
            return Some(item.clone());
        }
        found = true;
        match transition {
            TransitionResult::Transition(next) => {
                changed = true;
                let mut next_item = item.clone();
                next_item.state = next;
                next_item.gate_type = None;
                Some(next_item)
            }
            TransitionResult::NoOp => Some(item.clone()),
        }
    });
    debug_assert!(found, "validated item must be present during replacement");
    if !changed {
        Ok(body.to_string())
    } else {
        Ok(rewritten.render())
    }
}

/// Edit an item's text, preserving its hash id.
pub fn op_edit(body: &str, id: &str, new_text: &str) -> Result<String> {
    let new_text = new_text.trim();
    if new_text.is_empty() {
        bail!("pending edit: text must be non-empty");
    }
    let (parsed_text, parsed_continuation) = parse_pending_edit_payload(new_text)?;
    let id = normalize_pending_id(id);
    let mut found = false;
    let layout = PendingLayout::parse(body).replace_items(|item| {
        if item.id == id {
            found = true;
            let mut next = item.clone();
            next.text = parsed_text.clone();
            next.continuation = parsed_continuation.clone();
            Some(next)
        } else {
            Some(item.clone())
        }
    });
    if !found {
        return Err(anyhow!("pending edit: no item with id [#{}]", id));
    }
    Ok(layout.render())
}

/// Apply multiple text edits in order to one tracked-work body.
pub fn op_edit_many(body: &str, edits: &[(String, String)]) -> Result<String> {
    let mut next = body.to_string();
    for (id, text) in edits {
        next = op_edit(&next, id, text)?;
    }
    Ok(next)
}

/// Clear all items and non-structural orphan spill from the body. Blank lines and
/// structural headings/comments are preserved.
pub fn op_clear(body: &str) -> Result<String> {
    let layout = PendingLayout::parse(body);
    let segments = layout
        .segments
        .into_iter()
        .filter_map(|segment| match segment {
            PendingSegment::Item { .. } => None,
            PendingSegment::Text(raw) => {
                let structural = retain_clear_structural_text(&raw);
                (!structural.is_empty()).then_some(PendingSegment::Text(structural))
            }
        })
        .collect();
    Ok(PendingLayout { segments }.render())
}

/// Reorder items by id. Listed ids come first (in the given order); unlisted ids
/// keep their relative order and follow.
pub fn op_reorder(body: &str, ids: &[String]) -> Result<String> {
    let layout = PendingLayout::parse(body);
    let items = layout.items();
    let requested: Vec<String> = ids.iter().map(|s| normalize_pending_id(s)).collect();
    for id in &requested {
        if !items.iter().any(|i| i.id == *id) {
            bail!("pending reorder: no item with id [#{}]", id);
        }
    }
    let mut remaining: Vec<PendingItem> = items.clone();
    let mut ordered: Vec<PendingItem> = Vec::new();
    for id in &requested {
        if let Some(pos) = remaining.iter().position(|i| i.id == *id) {
            ordered.push(remaining.remove(pos));
        }
    }
    ordered.extend(remaining);
    let mut ordered_iter = ordered.into_iter();
    let reordered = layout.replace_items(|_| ordered_iter.next());
    Ok(reordered.render())
}

/// Resolve all gated items matching a typed gate. Finds items with `[/<gate_type>]`
/// and flips them to `[x]`. Returns `(new_body, resolved_ids)`.
///
/// Only matches typed gates — untyped `[/]` items are never resolved by this op.
pub fn op_resolve_gate(body: &str, gate_type: &str) -> (String, Vec<String>) {
    let gt = gate_type.trim().to_lowercase();
    let mut resolved = Vec::new();
    let layout = PendingLayout::parse(body).replace_items(|item| {
        if item.state == PendingState::Gated && item.gate_type.as_deref() == Some(gt.as_str()) {
            let mut next = item.clone();
            next.state = PendingState::Done;
            next.gate_type = None;
            resolved.push(next.id.clone());
            Some(next)
        } else {
            Some(item.clone())
        }
    });
    (layout.render(), resolved)
}

/// Set a typed gate on a gated item. The item must already be in `[/]` state.
/// Transitions `[/] → [/<gate_type>]`. Errors if the item is not gated.
pub fn op_set_gate_type(body: &str, id: &str, gate_type: &str) -> Result<String> {
    let id = normalize_pending_id(id);
    let gt = gate_type.trim().to_lowercase();
    if gt.is_empty()
        || !gt
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        bail!("invalid gate type: must be alphanumeric/dash/underscore");
    }
    let layout = PendingLayout::parse(body);
    let current = layout
        .items()
        .into_iter()
        .find(|item| item.id == id)
        .ok_or_else(|| anyhow!("pending set-gate-type: no item with id [#{}]", id))?;
    if current.state != PendingState::Gated {
        bail!(
            "pending set-gate-type: item [#{}] must be gated ([/]) to set a typed gate, current state: [{}]",
            id,
            current.state.box_char()
        );
    }
    let mut found = false;
    let rewritten = layout.replace_items(|item| {
        if item.id != id {
            return Some(item.clone());
        }
        found = true;
        let mut next = item.clone();
        next.gate_type = Some(gt.clone());
        Some(next)
    });
    debug_assert!(found, "validated item must be present during replacement");
    Ok(rewritten.render())
}

/// Set (or replace) a typed proof/disproof verify predicate on a gated item
/// (`#optverify` / `#optv1`). The item must already be in `[/]` state. The
/// predicate is stored as an inline `<!-- gate-verify ... -->` annotation in the
/// item text (see [`crate::gate_verify`]); `set_at` stamps the gate-set time so
/// the later ops.log scan only counts markers emitted at/after it.
///
/// Errors if the item is missing, not gated, or the spec carries no matcher.
pub fn op_set_gate_verify(body: &str, id: &str, spec: &str, set_at: u64) -> Result<String> {
    let id = normalize_pending_id(id);
    let mut predicate = crate::gate_verify::parse_predicate_spec(spec);
    if !predicate.is_actionable() {
        bail!(
            "pending set-verify: spec must include verify=... and/or disproof=..., got: {}",
            spec
        );
    }
    predicate.set_at = Some(set_at);

    let layout = PendingLayout::parse(body);
    let current = layout
        .items()
        .into_iter()
        .find(|item| item.id == id)
        .ok_or_else(|| anyhow!("pending set-verify: no item with id [#{}]", id))?;
    if current.state != PendingState::Gated {
        bail!(
            "pending set-verify: item [#{}] must be gated ([/]) to set a verify predicate, current state: [{}]",
            id,
            current.state.box_char()
        );
    }
    let mut found = false;
    let rewritten = layout.replace_items(|item| {
        if item.id != id {
            return Some(item.clone());
        }
        found = true;
        let mut next = item.clone();
        next.text = crate::gate_verify::upsert_annotation(&next.text, &predicate);
        Some(next)
    });
    debug_assert!(found, "validated item must be present during replacement");
    Ok(rewritten.render())
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOC_ID: &str = "test-doc";

    fn ids() -> HashSet<String> {
        HashSet::new()
    }

    const TRACKED_COMPONENT_DOC: &str = concat!(
        "---\nagent_doc_session: drop-test\nagent_doc_format: template\n---\n\n",
        "## Exchange\n\n",
        "<!-- agent:exchange patch=append -->\n",
        "### Re: topic one\n\nResponse one.\n",
        "<!-- /agent:exchange -->\n\n",
        "## Backlog\n\n",
        "<!-- agent:backlog -->\n",
        "- [ ] [#a1] item one\n",
        "- [ ] [#a2] item two\n",
        "- [ ] [#a3] item three\n",
        "<!-- /agent:backlog -->\n\n",
        "## Review\n\n",
        "<!-- agent:review -->\n",
        "- [/] [#r1] review one\n",
        "<!-- /agent:review -->\n",
    );

    #[test]
    fn tracked_component_item_counts_counts_backlog_and_review() {
        let counts = tracked_component_item_counts(TRACKED_COMPONENT_DOC);
        assert_eq!(counts.get("backlog").copied(), Some(3));
        assert_eq!(counts.get("review").copied(), Some(1));
        assert_eq!(counts.get("exchange"), None);
    }

    #[test]
    fn completed_tracked_items_are_projected_from_tracked_components() {
        let doc = concat!(
            "<!-- agent:exchange -->\n",
            "- [x] [#not-tracked] response list\n",
            "<!-- /agent:exchange -->\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#open] open item\n",
            "- [x] [#done] done item\n",
            "<!-- /agent:backlog -->\n",
            "<!-- agent:review -->\n",
            "- [X] [#review-done] review done item\n",
            "<!-- /agent:review -->\n",
        );
        let completed = completed_tracked_items_in_content(doc).unwrap();
        assert_eq!(
            completed
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            vec!["done", "review-done"]
        );
        assert_eq!(
            tracked_item_refs(&completed),
            vec!["#done".to_string(), "#review-done".to_string()]
        );
        assert!(ensure_no_completed_tracked_items(TRACKED_COMPONENT_DOC, "working tree").is_ok());
        let err = ensure_no_completed_tracked_items(doc, "working tree")
            .expect_err("completed tracked items should fail the guard")
            .to_string();
        assert!(err.contains("working tree"));
        assert!(err.contains("#done"));
        assert!(err.contains("#review-done"));
    }

    #[test]
    fn tracked_surface_policy_handles_pending_alias_review_and_icebox() {
        assert!(component_matches_tracked_surface("backlog", "pending"));
        assert!(component_matches_tracked_surface("pending", "backlog"));
        assert!(component_matches_tracked_surface("review", "review"));
        assert!(!component_matches_tracked_surface("icebox", "review"));

        assert_eq!(maintenance_surface_label("backlog"), "pending");
        assert_eq!(maintenance_surface_label("review"), "review");
        assert_eq!(maintenance_surface_label("icebox"), "icebox");

        assert!(should_reap_already_done_mirrors("backlog"));
        assert!(should_reap_already_done_mirrors("review"));
        assert!(!should_reap_already_done_mirrors("icebox"));

        assert!(should_reap_ops_proof_completions("pending"));
        assert!(should_reap_ops_proof_completions("review"));
        assert!(!should_reap_ops_proof_completions("icebox"));
    }

    #[test]
    fn tracked_surface_body_and_review_counts_are_document_projections() {
        assert_eq!(
            tracked_body_for_reorder(TRACKED_COMPONENT_DOC).map(str::trim),
            Some("- [ ] [#a1] item one\n- [ ] [#a2] item two\n- [ ] [#a3] item three")
        );
        assert_eq!(review_counts(TRACKED_COMPONENT_DOC), (1, 1));

        let no_review = "<!-- agent:backlog -->\n- [ ] [#a] item\n<!-- /agent:backlog -->\n";
        assert_eq!(review_counts(no_review), (0, 0));
    }

    #[test]
    fn open_tracked_work_ids_in_content_lists_non_done_tracked_items() {
        let doc = concat!(
            "<!-- agent:exchange -->\n",
            "### Re: ignored\n\nbody\n",
            "<!-- /agent:exchange -->\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#open] open backlog\n",
            "- [/] [#gated] gated backlog\n",
            "- [x] [#done] done backlog\n",
            "<!-- /agent:backlog -->\n",
            "<!-- agent:review -->\n",
            "- [ ] [#review] open review\n",
            "<!-- /agent:review -->\n",
            "<!-- agent:icebox -->\n",
            "- [ ] [#ice] open icebox\n",
            "<!-- /agent:icebox -->\n",
        );

        assert_eq!(
            open_tracked_work_ids_in_content(doc),
            vec![
                "open".to_string(),
                "gated".to_string(),
                "review".to_string(),
                "ice".to_string(),
            ]
        );
    }

    #[test]
    fn open_backlog_ids_in_content_lists_only_non_done_backlog_items() {
        let doc = concat!(
            "<!-- agent:backlog -->\n",
            "- [ ] [#open] open backlog\n",
            "- [/] [#gated] gated backlog\n",
            "- [x] [#done] done backlog\n",
            "<!-- /agent:backlog -->\n",
            "<!-- agent:review -->\n",
            "- [ ] [#review] open review\n",
            "<!-- /agent:review -->\n",
        );

        assert_eq!(
            open_backlog_ids_in_content(doc),
            vec!["open".to_string(), "gated".to_string()]
        );
    }

    #[test]
    fn tracked_work_ids_from_component_body_lists_normalized_non_done_items() {
        let ids = tracked_work_ids_from_component_body(concat!(
            "- [ ] [#OPEN] open item\n",
            "- [/] [#Gated] gated item\n",
            "- [x] [#done] done item\n",
        ));

        assert_eq!(
            ids,
            ["open", "gated"].into_iter().map(str::to_string).collect()
        );
    }

    #[test]
    fn tracked_work_ids_for_target_prefers_requested_component_then_backlog() {
        let doc = concat!(
            "<!-- agent:review -->\n",
            "- [ ] [#review] review item\n",
            "<!-- /agent:review -->\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#backlog] backlog item\n",
            "<!-- /agent:backlog -->\n",
            "<!-- agent:icebox -->\n",
            "- [ ] [#ice] icebox item\n",
            "<!-- /agent:icebox -->\n",
        );

        assert_eq!(
            tracked_work_ids_for_target(doc, Some("review")).unwrap(),
            ["review"].into_iter().map(str::to_string).collect()
        );
        assert_eq!(
            tracked_work_ids_for_target(doc, None).unwrap(),
            ["backlog"].into_iter().map(str::to_string).collect()
        );
    }

    #[test]
    fn dropped_tracked_component_items_is_empty_when_only_exchange_changes() {
        let after = TRACKED_COMPONENT_DOC.replace("Response one.", "*Compacted.*");
        assert!(dropped_tracked_component_items(TRACKED_COMPONENT_DOC, &after).is_empty());
    }

    #[test]
    fn dropped_tracked_component_items_reports_decreased_component_count() {
        let after = TRACKED_COMPONENT_DOC.replace("- [ ] [#a2] item two\n", "");
        assert_eq!(
            dropped_tracked_component_items(TRACKED_COMPONENT_DOC, &after),
            vec![TrackedComponentItemDrop {
                component: "backlog".to_string(),
                before: 3,
                after: 2,
            }]
        );
    }

    #[test]
    fn extract_pending_hash_ids_preserves_order_and_accepts_bare_ids() {
        let ids = extract_pending_hash_ids("do [#alpha] then #beta then #alpha and #under_score");
        assert_eq!(ids, vec!["alpha", "beta", "under_score"]);
    }

    #[test]
    fn extract_done_item_own_ids_ignores_prose_citations() {
        // #donemirrorreap regression: the #ftstrike done entry cites [#fullboundary]
        // in its prose. The own-id extractor must return only ftstrike, never
        // fullboundary (which would falsely reap an open #fullboundary mirror).
        let archive = concat!(
            "# Agent Doc Completed Work\n\n",
            "- 2026-06-19 [#733r] reconcile queue heads.\n",
            "- 2026-06-19 [#ftstrike] strike free-text heads regardless of position, ",
            "e.g. a head behind do [#fullboundary] is now struck. See [#semmerge].\n",
        );
        let got = extract_done_item_own_ids(archive);
        assert!(got.contains("733r"));
        assert!(got.contains("ftstrike"));
        assert!(
            !got.contains("fullboundary"),
            "a [#id] cited in prose must NOT be treated as a done item id: {got:?}"
        );
        assert!(
            !got.contains("semmerge"),
            "trailing prose citation excluded: {got:?}"
        );
        // Contrast: the whole-text extractor DOES harvest the prose citations.
        assert!(extract_pending_ids_from_text(archive).contains("fullboundary"));
    }

    #[test]
    fn extract_done_item_own_ids_handles_checkbox_and_skips_prose_lines() {
        let body = concat!(
            "- [x] [#foo] done thing depends on [#bar].\n",
            "  continuation prose mentioning [#baz]\n",
            "- [/] [#gated] gated item\n",
            "plain prose line with [#qux]\n",
        );
        let got = extract_done_item_own_ids(body);
        assert!(got.contains("foo"));
        assert!(got.contains("gated"));
        assert!(
            !got.contains("bar"),
            "same-line prose citation excluded: {got:?}"
        );
        assert!(
            !got.contains("baz"),
            "continuation-line citation excluded: {got:?}"
        );
        assert!(
            !got.contains("qux"),
            "non-list prose line excluded: {got:?}"
        );
    }

    #[test]
    fn active_item_ids_returns_open_items_in_order() {
        let body = concat!(
            "- [ ] [#first] one\n",
            "- [/] [#gated] blocked\n",
            "- [x] [#done] finished\n",
            "- [ ] [#second] two\n",
        );
        assert_eq!(active_item_ids(body), vec!["first", "second"]);
    }

    #[test]
    fn stray_lifecycle_marker_after_checkbox_is_dropped_and_preserves_pending_id() {
        // `#backlogrowmarker`: a projected attempt marker parses away; the row
        // keeps its id and state and renders without the marker.
        let body = "- [ ] 🚧 [#first] one\n- [/] 🚧 [#gated] blocked\n";
        let (_, items, _) = parse_items(body);

        assert_eq!(items[0].id, "first");
        assert_eq!(items[0].text, "one");
        assert_eq!(items[1].id, "gated");
        assert_eq!(active_item_ids(body), vec!["first"]);
        assert_eq!(
            render_items("", &items, ""),
            "- [ ] [#first] one\n- [/] [#gated] blocked\n"
        );
    }

    #[test]
    fn strip_lifecycle_item_markers_removes_every_attempt_marker_from_tracked_rows() {
        // 2026-11-04 21:16:52 (agent-loop 9a4f8d5d05): preflight projected the
        // queue row's `☑️` onto the backlog row, so the still-open item read
        // as done after the queue row was consumed.
        let body = concat!(
            "- [ ] ☑️ [#lazilysqlitestoreopen] fix busy_timeout in lazily\n",
            "- [ ] 📥 [#pending] queued\n",
            "- [ ] 🟡 [#claimed] dispatching\n",
            "- [ ] 🚧 [#running] worker running\n",
            "- [ ] ⚠️ [#lost] worker disappeared\n",
            "- [ ] 🔄 [#reconciling] reconciling\n",
            "- [/] ⚠️☑️ [#lostreported] recovered\n",
            "- [x] 🚧 [#done] finished\n",
            "- [ ] [#plain] untouched ⚠️ prose stays\n",
        );

        let (updated, changed) = strip_lifecycle_item_markers(body);

        assert!(changed);
        assert_eq!(
            updated,
            concat!(
                "- [ ] [#lazilysqlitestoreopen] fix busy_timeout in lazily\n",
                "- [ ] [#pending] queued\n",
                "- [ ] [#claimed] dispatching\n",
                "- [ ] [#running] worker running\n",
                "- [ ] [#lost] worker disappeared\n",
                "- [ ] [#reconciling] reconciling\n",
                "- [/] [#lostreported] recovered\n",
                "- [x] [#done] finished\n",
                "- [ ] [#plain] untouched ⚠️ prose stays\n",
            )
        );
        assert_eq!(
            strip_lifecycle_item_markers(&updated),
            (updated.clone(), false)
        );
    }

    #[test]
    fn leading_glyph_on_an_unidentified_row_is_operator_prose() {
        // Projection only ever targets id-bearing rows; a glyph an operator
        // typed in front of new, id-less text is the text.
        let (_, items, _) = parse_items("- [ ] ⚠️ check the deploy\n");
        assert!(items[0].text.starts_with("⚠️ check the deploy"));
    }

    #[test]
    fn content_signature_ignores_queue_lifecycle_projection() {
        let body = concat!(
            "### Active\n",
            "- [ ] [#first] one\n",
            "  continuation\n",
            "- [/] [#gated] blocked\n",
        );
        let marked = body
            .replace("[ ] [#first]", "[ ] ☑️ [#first]")
            .replace("[/] [#gated]", "[/] ⚠️ [#gated]");

        assert_eq!(
            content_signature_without_in_progress(body),
            content_signature_without_in_progress(&marked)
        );
        for changed in [
            body.replace("[#first]", "[#other]"),
            body.replace("[ ] [#first]", "[x] [#first]"),
            body.replace("one", "renamed"),
            body.replace("continuation", "different continuation"),
        ] {
            assert_ne!(
                content_signature_without_in_progress(body),
                content_signature_without_in_progress(&changed),
                "real tracked-work content must remain significant"
            );
        }
    }

    #[test]
    fn active_item_ids_empty_for_empty_body() {
        assert!(active_item_ids("").is_empty());
    }

    #[test]
    fn active_item_ids_holds_future_not_before_items() {
        // #backlog-not-before: a `not-before=` precondition in the future holds
        // the item out of the backlog→queue sync; a past threshold is eligible.
        // 2020-01-01 is always past and 2999-12-31 always future for any real
        // test-run clock, so no clock injection is needed.
        let body = concat!(
            "- [ ] [#now] ready now\n",
            "- [ ] [#past] not-before=2020-01-01 already due\n",
            "- [ ] [#future] not-before=2999-12-31 scheduled later\n",
        );
        assert_eq!(active_item_ids(body), vec!["now", "past"]);
        assert_eq!(
            active_item_priorities(body)
                .into_iter()
                .map(|(id, _)| id)
                .collect::<Vec<_>>(),
            vec!["now", "past"]
        );
    }

    #[test]
    fn active_enqueue_item_ids_holds_future_not_before_items() {
        // A future `not-before=` precondition overrides an explicit enqueue marker.
        let body = concat!(
            "- [ ] [#mark] /enqueue not-before=2999-12-31 scheduled later\n",
            "- [ ] [#ready] /enqueue not-before=2020-01-01 due\n",
        );
        assert_eq!(active_enqueue_item_ids(body), vec!["ready"]);
    }

    #[test]
    fn item_not_before_day_parses_and_validates() {
        assert_eq!(item_not_before_day("not-before=1970-01-01 x"), Some(0));
        assert_eq!(item_not_before_day("text not-before=1970-01-02 x"), Some(1));
        // word boundary: prose / hyphenated prefix must not match
        assert_eq!(item_not_before_day("xnot-before=2020-01-01"), None);
        // malformed → ignored (treated as no precondition)
        assert_eq!(item_not_before_day("not-before=2020-13-01"), None);
        assert_eq!(item_not_before_day("not-before=garbage"), None);
        assert_eq!(item_not_before_day("no token here"), None);
    }

    #[test]
    fn item_precondition_unmet_compares_against_today() {
        let today = days_from_civil(2026, 6, 18);
        assert!(item_precondition_unmet("not-before=2026-06-19 x", today));
        assert!(!item_precondition_unmet("not-before=2026-06-18 x", today)); // due today
        assert!(!item_precondition_unmet("not-before=2026-06-17 x", today));
        assert!(!item_precondition_unmet("no precondition", today));
    }

    #[test]
    fn active_enqueue_item_ids_returns_marked_open_items() {
        let body = concat!(
            "- [ ] [#inbox] :inbox_tray: one\n",
            "- [/] [#gated] :inbox_tray: blocked\n",
            "- [x] [#done] **enqueue** finished\n",
            "- [ ] [#bold] **enqueue** two\n",
            "- [ ] [#slash] /enqueue three\n",
            "- [ ] [#plain] enqueue should not be a marker\n",
            "- [ ] untracked :inbox_tray: no id\n",
        );
        assert_eq!(
            active_enqueue_item_ids(body),
            vec!["inbox", "bold", "slash"]
        );
    }

    #[test]
    fn execution_context_tags_parse_booleans() {
        // #goqueuestall: `[clean-session]` / `[operator-verify]` flip booleans.
        let clean = item_execution_context("[clean-session] needs a quiet session");
        assert!(clean.clean_session_required);
        assert!(!clean.operator_verify_required);
        assert!(clean.is_deferred());

        let oper = item_execution_context("ship it [operator-verify] live drive");
        assert!(!oper.clean_session_required);
        assert!(oper.operator_verify_required);
        assert!(oper.is_deferred());

        // Plain items set neither and are not deferred.
        let plain = item_execution_context("just do the thing");
        assert!(!plain.clean_session_required);
        assert!(!plain.operator_verify_required);
        assert!(!plain.is_deferred());

        // Both tags combine, and they coexist with `[recommended]` / `[TOP]`.
        let both =
            item_execution_context("[recommended] [TOP] [clean-session] [operator-verify] go");
        assert!(both.clean_session_required);
        assert!(both.operator_verify_required);

        // Prose mention of the word (not a bracketed token) does not trip it.
        let prose = item_execution_context("run from a clean session please");
        assert!(!prose.clean_session_required);
    }

    #[test]
    fn focused_cycle_tag_is_loop_undrainable_but_clean_session_is_not() {
        // `#qstallguard` Layer A: `[focused-cycle]` is the operator's binary-read
        // knob for "agent-doable but needs its own dedicated cycle, do not
        // auto-drain in the loop."
        let focused = item_execution_context("[focused-cycle] supervisor-core merge change");
        assert!(focused.focused_cycle_required);
        assert!(focused.is_deferred());
        assert!(
            focused.loop_undrainable(),
            "[focused-cycle] must be undrainable by the queue loop"
        );

        // `[clean-session]` is deferred-flavored but DRAINS IN PLACE — it must NOT
        // be loop_undrainable (`#qcontdrain`).
        let clean = item_execution_context("[clean-session] needs a quiet session");
        assert!(clean.is_deferred());
        assert!(
            !clean.loop_undrainable(),
            "[clean-session] drains in place — never loop_undrainable"
        );

        // `[operator-verify]` needs a human and is loop_undrainable.
        let oper = item_execution_context("[operator-verify] live drive");
        assert!(oper.loop_undrainable());

        // `#qfocsup`: `[focused-cycle]` is loop_undrainable but SUPERVISOR-drainable
        // — the supervisor force-`/clear`s and re-dispatches it to a fresh context,
        // so it must NOT be supervisor_undrainable. Only `[operator-verify]` is.
        assert!(
            !focused.supervisor_undrainable(),
            "[focused-cycle] is drained by the supervisor clear-and-continue path"
        );
        assert!(
            oper.supervisor_undrainable(),
            "[operator-verify] needs a human — undrainable by any agent scope"
        );
        assert!(
            !clean.supervisor_undrainable(),
            "[clean-session] drains everywhere"
        );

        // Plain items are fully drainable: the agent may NOT invent a stall.
        let plain = item_execution_context("just implement #6b5h");
        assert!(!plain.loop_undrainable());
        assert!(!plain.supervisor_undrainable());
        assert!(!plain.is_deferred());

        // The tag strips out of display text and coexists with other markers.
        assert_eq!(
            strip_execution_context_tags("[recommended] [focused-cycle] rework the merge seam"),
            "[recommended] rework the merge seam"
        );
    }

    /// `#ftquotedid`: a tag quoted inside inline code is part of the quote.
    /// The operator's request quoted a whole operator-verify row; the request
    /// itself is agent work, never an `[operator-verify]` row.
    #[test]
    fn execution_context_tags_inside_inline_code_are_quotes() {
        // The operator's request, verbatim: the quoted row holds code spans of
        // its own, so the backticks pair up around them, and the quoted
        // `[operator-verify] [#q-…]` tail still lands inside the last span,
        // exactly as a Markdown renderer shows it.
        let quoting = "The top-level item should have a summary count of what needs to be worked on in the subtrees. So `- ### 🙋 [from:recovery key=q-0e29d5fdf1c4-restore] follow up on an action item from `jbdocdrift`: operator: Decide whether to retain separate 262 and 263 modular ZIPs or authorize the combined `262` through `263.*` ZIP. [operator-verify] [#q-0e29d5fdf1c4]` should have `(1 desicion, 1 running)`. This status must be kept in sync and not drift from the actual state.";
        let single = "a row that quotes `[operator-verify]` inside a code span";
        let double = "quote ``a `b` [operator-verify]`` here";
        for text in [quoting, single, double] {
            assert!(!item_operator_verify_required(text), "{text}");
            assert!(!item_execution_context(text).is_deferred(), "{text}");
        }
        for tag in ["clean-session", "focused-cycle"] {
            let text = format!("quote `[{tag}]` only");
            assert!(!text_has_bracket_tag(&text, tag), "{text}");
        }
        // The row's own tag, outside code, still counts, and a quoted one
        // beside it does not hide it.
        let tagged = "operator: approve `[operator-verify]` rows by hand [operator-verify] [#q-1]";
        assert!(item_operator_verify_required(tagged));
        // An unbalanced backtick is prose.
        assert!(item_operator_verify_required(
            "a ` stray tick [operator-verify]"
        ));
        // Display stripping keeps the quote.
        assert_eq!(
            strip_execution_context_tags("keep `[operator-verify]` quoted [operator-verify]"),
            "keep `[operator-verify]` quoted"
        );
        assert_eq!(
            strip_execution_context_tags("keep `a [operator-verify] b` quoted"),
            "keep `a [operator-verify] b` quoted"
        );
        // Byte offsets survive multibyte text inside and outside a span.
        let masked = mask_inline_code_spans("é `🙋 x` ü");
        assert_eq!(masked.len(), "é `🙋 x` ü".len());
        assert!(
            masked.starts_with("é ") && masked.ends_with(" ü"),
            "{masked:?}"
        );
    }

    #[test]
    fn execution_context_tags_stripped_from_display_text() {
        // #goqueuestall: tags are kept out of rendered display text.
        assert_eq!(
            strip_execution_context_tags("[clean-session] fix the converge path"),
            "fix the converge path"
        );
        assert_eq!(
            strip_execution_context_tags("[recommended] [operator-verify] live verify the flow"),
            "[recommended] live verify the flow"
        );
        assert_eq!(
            strip_execution_context_tags("[clean-session] [operator-verify] both"),
            "both"
        );
        // No tags → unchanged words (whitespace normalized on rejoin).
        assert_eq!(
            strip_execution_context_tags("plain item text"),
            "plain item text"
        );
    }

    #[test]
    fn active_item_execution_contexts_skips_closed_and_idless() {
        // #goqueuestall: only open, id-bearing items surface a context.
        let body = concat!(
            "- [ ] [#a] [clean-session] needs quiet\n",
            "- [x] [#b] [operator-verify] already done\n",
            "- [ ] [#c] plain drainable\n",
        );
        let ctxs = active_item_execution_contexts(body);
        assert_eq!(ctxs.len(), 2);
        assert_eq!(ctxs[0].0, "a");
        assert!(ctxs[0].1.clean_session_required);
        assert_eq!(ctxs[1].0, "c");
        assert!(!ctxs[1].1.is_deferred());
    }

    #[test]
    fn item_priority_rank_parses_token() {
        assert_eq!(item_priority_rank("priority=1 do the thing"), 1);
        assert_eq!(item_priority_rank("text priority=5 more"), 5);
        assert_eq!(item_priority_rank("no token here"), PRIORITY_RANK_UNSET);
        assert_eq!(
            item_priority_rank("priority=0 out of range"),
            PRIORITY_RANK_UNSET
        );
        assert_eq!(
            item_priority_rank("priority=12 out of range"),
            PRIORITY_RANK_UNSET
        );
    }

    #[test]
    fn sort_by_priority_orders_ascending_stable() {
        let body = concat!(
            "- [ ] [#a] priority=3 third\n",
            "- [ ] [#b] no priority\n",
            "- [ ] [#c] priority=1 first\n",
            "- [ ] [#d] priority=1 also first\n",
        );
        let sorted = sort_by_priority(body).expect("order should change");
        // priority=1 items first (stable: c before d), then priority=3, then unset.
        let ids: Vec<&str> = sorted
            .lines()
            .filter_map(|l| l.split("[#").nth(1))
            .filter_map(|s| s.split(']').next())
            .collect();
        assert_eq!(ids, vec!["c", "d", "a", "b"]);
    }

    #[test]
    fn sort_by_priority_idempotent_when_ordered() {
        let body = "- [ ] [#a] priority=1 x\n- [ ] [#b] priority=2 y\n";
        assert!(sort_by_priority(body).is_none());
    }

    #[test]
    fn active_item_priorities_pairs_open_ids_with_rank() {
        let body = concat!(
            "- [ ] [#a] priority=2 one\n",
            "- [/] [#g] priority=1 gated\n",
            "- [ ] [#b] two\n",
        );
        assert_eq!(
            active_item_priorities(body),
            vec![
                ("a".to_string(), 2u8),
                ("b".to_string(), PRIORITY_RANK_UNSET)
            ]
        );
    }

    #[test]
    fn op_take_active_items_by_ids_removes_open_and_gated_matches_only() {
        let body = concat!(
            "intro\n",
            "- [ ] [#open] remove open\n",
            "  child line\n",
            "- [/] [#gated] remove gated\n",
            "- [x] [#done] keep explicit done\n",
            "- [ ] [#keep] keep open\n",
        );
        let ids: HashSet<String> = ["#open".to_string(), "gated".to_string(), "done".to_string()]
            .into_iter()
            .collect();

        let (new_body, removed) = op_take_active_items_by_ids(body, &ids);

        assert_eq!(
            removed
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            vec!["open", "gated"]
        );
        assert!(!new_body.contains("[#open]"));
        assert!(!new_body.contains("child line"));
        assert!(!new_body.contains("[#gated]"));
        assert!(new_body.contains("[#done] keep explicit done"));
        assert!(new_body.contains("[#keep] keep open"));
        assert!(new_body.starts_with("intro\n"));
    }

    #[test]
    fn parse_empty_body() {
        let (p, items, post) = parse_items("");
        assert_eq!(p, "");
        assert!(items.is_empty());
        assert_eq!(post, "");
    }

    #[test]
    fn parse_fully_migrated() {
        let body = "- [ ] [#a3f2] first\n- [x] [#b1c4] second\n";
        let (_, items, _) = parse_items(body);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].marker, PendingListMarker::Bullet);
        assert_eq!(items[0].id, "a3f2");
        assert_eq!(items[0].state, PendingState::Open);
        assert_eq!(items[0].text, "first");
        assert_eq!(items[1].id, "b1c4");
        assert_eq!(items[1].state, PendingState::Done);
    }

    #[test]
    fn detects_malformed_tracked_checklist_lines() {
        let body = concat!(
            "_- [ ] [#pcops] damaged prefix\n",
            "- [ ] [#keep1] valid item\n",
            "plain note mentioning [#note1]\n",
        );

        let malformed = detect_malformed_item_lines(body);

        assert_eq!(malformed.len(), 1);
        assert_eq!(malformed[0].id, "pcops");
        assert_eq!(malformed[0].line, 1);
        assert!(malformed[0].text.contains("damaged prefix"));
    }

    #[test]
    fn malformed_guard_accepts_owned_nested_tasks_but_rejects_orphans() {
        let body = concat!(
            "- [ ] [#parent] parent task\n",
            "\n",
            "  - [ ] [#parent-abcd] child task\n",
            "  _- [ ] [#damaged] damaged child\n",
            "## Separate section\n",
            "  - [ ] [#orphan] no parent\n",
        );

        let ids: Vec<_> = detect_malformed_item_lines(body)
            .into_iter()
            .map(|item| item.id)
            .collect();
        assert_eq!(ids, ["damaged", "orphan"]);
    }

    #[test]
    fn malformed_tracked_item_refs_scan_tracked_components() {
        let doc = concat!(
            "<!-- agent:backlog -->\n",
            "_- [ ] [#backlog1] damaged backlog\n",
            "<!-- /agent:backlog -->\n\n",
            "<!-- agent:review -->\n",
            "_- [ ] [#review1] damaged review\n",
            "<!-- /agent:review -->\n\n",
            "<!-- agent:exchange -->\n",
            "_- [ ] [#exchange1] ignored exchange\n",
            "<!-- /agent:exchange -->\n",
        );

        let refs = malformed_tracked_item_refs(doc);

        assert_eq!(refs.len(), 2);
        assert_eq!(refs[0].component, "backlog");
        assert_eq!(refs[0].item.id, "backlog1");
        assert_eq!(
            refs[0].reference(),
            "backlog #backlog1 (line 1): _- [ ] [#backlog1] damaged backlog"
        );
        assert_eq!(refs[1].component, "review");
        assert_eq!(refs[1].item.id, "review1");
    }

    #[test]
    fn malformed_tracked_item_interruption_message_formats_refs() {
        let message = malformed_tracked_item_interruption_message(&[
            "backlog #a1 (line 1): _- [ ] [#a1] damaged".to_string(),
        ]);

        assert!(message.contains("malformed tracked checklist item"));
        assert!(message.contains("backlog #a1 (line 1)"));
        assert!(message.contains("pending guards can prove the item state"));
    }

    #[test]
    fn parse_hyphenated_id() {
        let body = "- [ ] [#tmuxcrash-abcd] child task\n";
        let (_, items, _) = parse_items(body);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, "tmuxcrash-abcd");
        assert_eq!(items[0].text, "child task");
    }

    #[test]
    fn parse_ordered_items() {
        let body = "1. [ ] [#a3f2] first\n2. [x] [#b1c4] second\n";
        let (_, items, _) = parse_items(body);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].marker, PendingListMarker::Ordered(1));
        assert_eq!(items[0].id, "a3f2");
        assert_eq!(items[1].marker, PendingListMarker::Ordered(2));
        assert_eq!(items[1].state, PendingState::Done);
    }

    #[test]
    fn strips_redundant_self_id_tag_from_text() {
        // #pending-redundant-self-id-strip: a self-id repeated after a tag is dropped.
        let body = "- [ ] [#stale-x] [recommended] [#stale-x] Evaluate the retire path.\n";
        let (_, items, _) = parse_items(body);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, "stale-x");
        assert_eq!(items[0].text, "[recommended] Evaluate the retire path.");
    }

    #[test]
    fn preserves_cross_reference_ids_in_text() {
        // Only the item's OWN id is stripped; references to other ids stay.
        let body = "- [ ] [#a] depends on [#b] and [#c] downstream.\n";
        let (_, items, _) = parse_items(body);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, "a");
        assert_eq!(items[0].text, "depends on [#b] and [#c] downstream.");
    }

    #[test]
    fn parse_gated_state() {
        let body = "- [/] [#eg0w] CommitLock — gate: v0.32.5\n";
        let (_, items, _) = parse_items(body);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].state, PendingState::Gated);
        assert_eq!(items[0].id, "eg0w");
        assert_eq!(items[0].text, "CommitLock — gate: v0.32.5");
    }

    #[test]
    fn parse_all_three_states() {
        let body = "- [ ] [#a3f2] open\n- [/] [#b1c4] gated\n- [x] [#c9e0] done\n";
        let (_, items, _) = parse_items(body);
        assert_eq!(items[0].state, PendingState::Open);
        assert_eq!(items[1].state, PendingState::Gated);
        assert_eq!(items[2].state, PendingState::Done);
    }

    #[test]
    fn parse_legacy_tilde_checkbox_preserves_hash_id() {
        let body = "- [~] [#q6js] in-progress legacy item\n";
        let (_, items, _) = parse_items(body);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].state, PendingState::Open);
        assert_eq!(items[0].id, "q6js");
        assert_eq!(items[0].text, "in-progress legacy item");
    }

    #[test]
    fn parse_checkbox_only_no_id() {
        let body = "- [ ] just text\n- [x] done item\n";
        let (_, items, _) = parse_items(body);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].id, "");
        assert_eq!(items[0].text, "just text");
        assert_eq!(items[1].state, PendingState::Done);
    }

    #[test]
    fn parse_legacy_no_checkbox() {
        let body = "- legacy one\n- legacy two\n";
        let (_, items, _) = parse_items(body);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].text, "legacy one");
        assert_eq!(items[0].state, PendingState::Open);
        assert_eq!(items[0].id, "");
    }

    #[test]
    fn parse_mixed() {
        let body = "- [ ] [#a3f2] migrated\n- [ ] partial\n- legacy\n";
        let (_, items, _) = parse_items(body);
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].id, "a3f2");
        assert_eq!(items[1].id, "");
        assert_eq!(items[1].text, "partial");
        assert_eq!(items[2].text, "legacy");
    }

    #[test]
    fn parse_nested_lines_attach_to_parent_item() {
        let body = concat!(
            "- [ ] [#a3f2] parent task\n",
            "  - dependency one\n",
            "  - dependency two\n",
            "- [ ] [#b1c4] sibling task\n"
        );
        let (_, items, _) = parse_items(body);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].id, "a3f2");
        assert_eq!(items[0].text, "parent task");
        assert_eq!(
            items[0].continuation,
            "  - dependency one\n  - dependency two\n"
        );
        assert_eq!(items[1].id, "b1c4");
        assert!(items[1].continuation.is_empty());
    }

    #[test]
    fn parse_nested_lines_attach_to_ordered_parent_item() {
        let body = concat!(
            "1. [ ] [#a3f2] parent task\n",
            "   1. dependency one\n",
            "   2. dependency two\n",
            "2. [ ] [#b1c4] sibling task\n"
        );
        let (_, items, _) = parse_items(body);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].marker, PendingListMarker::Ordered(1));
        assert_eq!(
            items[0].continuation,
            "   1. dependency one\n   2. dependency two\n"
        );
        assert_eq!(items[1].marker, PendingListMarker::Ordered(2));
    }

    #[test]
    fn markdown_literal_checklists_are_not_tracked_items() {
        let cases = [
            concat!(
                "```md\n",
                "- [ ] [#fenced] fenced example\n",
                "```\n",
                "- [ ] [#real] real work\n",
            ),
            concat!(
                "~~~md\n",
                "- [ ] [#tilde] tilde example\n",
                "~~~\n",
                "- [ ] [#real] real work\n",
            ),
            concat!(
                "    - [ ] [#indented] indented code example\n",
                "- [ ] [#real] real work\n",
            ),
            concat!(
                "<!--\n",
                "- [ ] [#commented] HTML comment example\n",
                "-->\n",
                "- [ ] [#real] real work\n",
            ),
            concat!(
                "<pre>\n",
                "- [ ] [#html] raw HTML example\n",
                "</pre>\n\n",
                "- [ ] [#real] real work\n",
            ),
        ];

        for body in cases {
            let (_, items, _) = parse_items(body);
            assert_eq!(
                items
                    .iter()
                    .map(|item| item.id.as_str())
                    .collect::<Vec<_>>(),
                vec!["real"],
                "literal checklist escaped into tracked work: {body:?}"
            );
            assert!(
                detect_malformed_item_lines(body).is_empty(),
                "literal checklist escaped into malformed-item detection: {body:?}"
            );
        }
    }

    #[test]
    fn nested_fenced_backlog_examples_stay_on_the_parent() {
        let body = concat!(
            "- [ ] [#report] Run Agent Doc on tools.md duplicated my queue item:\n",
            "  ```\n",
            "  - do - do [#crossplatformmise]\n",
            "  ```\n",
            "  ```\n",
            "  - [ ] [#crossplatformmise-txpw] Re: Cross-platform mise bootstrap\n",
            "  - [ ] [#crossplatformmise] Re: Cross-platform mise bootstrap\n",
            "  ```\n",
            "- [ ] [#real] genuine sibling\n",
        );

        let (_, items, _) = parse_items(body);

        assert_eq!(
            items
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            vec!["report", "real"]
        );
        assert!(items[0].continuation.contains("[#crossplatformmise-txpw]"));

        let (normalized, changed) = backfill(body, "doc-id", &HashSet::new());
        assert!(
            !changed,
            "literal examples must not be normalized as subtasks"
        );
        assert_eq!(normalized, body);
    }

    #[test]
    fn render_roundtrip_canonical() {
        let body = "- [ ] [#a3f2] first\n- [x] [#b1c4] second\n";
        let (p, items, post) = parse_items(body);
        let out = render_items(&p, &items, &post);
        assert_eq!(out, body);
    }

    #[test]
    fn render_roundtrip_all_three_states() {
        let body = "- [ ] [#a3f2] open\n- [/] [#b1c4] gated — gate: v0.32.5\n- [x] [#c9e0] done\n";
        let (p, items, post) = parse_items(body);
        let out = render_items(&p, &items, &post);
        assert_eq!(out, body);
    }

    #[test]
    fn render_roundtrip_ordered_list() {
        let body = "1. [ ] [#a3f2] open\n2. [/] [#b1c4] gated\n3. [x] [#c9e0] done\n";
        let (p, items, post) = parse_items(body);
        let out = render_items(&p, &items, &post);
        assert_eq!(out, body);
    }

    #[test]
    fn render_emits_slash_for_gated() {
        let item = PendingItem {
            marker: PendingListMarker::Bullet,
            id: "eg0w".to_string(),
            state: PendingState::Gated,
            gate_type: None,
            text: "CommitLock".to_string(),
            continuation: String::new(),
        };
        assert_eq!(item.render(), "- [/] [#eg0w] CommitLock");
    }

    #[test]
    fn backfill_adds_hashes() {
        let body = "- legacy one\n- legacy two\n";
        let (new_body, changed) = backfill(body, DOC_ID, &ids());
        assert!(changed);
        let (_, items, _) = parse_items(&new_body);
        assert_eq!(items.len(), 2);
        assert!(!items[0].id.is_empty());
        assert!(!items[1].id.is_empty());
        assert_ne!(items[0].id, items[1].id);
        assert!(new_body.contains("- [ ] [#"));
    }

    #[test]
    fn backfill_idempotent() {
        let body = "- [ ] [#a3f2] first\n";
        let (new_body, changed) = backfill(body, DOC_ID, &ids());
        assert!(!changed, "fully-migrated body should not change");
        assert_eq!(new_body, body);
    }

    #[test]
    fn backfill_normalizes_checkbox_only() {
        let body = "- [ ] no id here\n";
        let (new_body, changed) = backfill(body, DOC_ID, &ids());
        assert!(changed);
        assert!(new_body.contains("[#"));
    }

    #[test]
    fn backfill_rejoins_explicit_id_split_before_closing_bracket() {
        let body = concat!(
            "- [ ] [#preserveoutcome\n",
            "- [ ] ] Preserve one terminal or recoverable outcome\n",
            "  - retain the original prompt revision\n",
            "- [ ] [#keep] another item\n",
        );

        let (new_body, changed) = backfill(body, DOC_ID, &ids());
        assert!(changed);
        assert!(
            new_body.starts_with(
                "- [ ] [#preserveoutcome] Preserve one terminal or recoverable outcome\n"
            ),
            "the explicit id and description must be reconstructed: {new_body:?}"
        );
        assert!(new_body.contains("retain the original prompt revision"));
        assert!(new_body.ends_with("- [ ] [#keep] another item\n"));

        let (_, items, _) = parse_items(&new_body);
        assert_eq!(items.len(), 2, "split row must remain one item: {items:?}");
        assert_eq!(items[0].id, "preserveoutcome");
        assert_eq!(
            items[0].text,
            "Preserve one terminal or recoverable outcome"
        );
        assert!(items[0].continuation.contains("original prompt revision"));

        let (idempotent_body, idempotent_changed) = backfill(&new_body, DOC_ID, &ids());
        assert!(!idempotent_changed);
        assert_eq!(idempotent_body, new_body);
    }

    #[test]
    fn backfill_does_not_join_ambiguous_split_explicit_id_rows() {
        let body = concat!(
            "- [ ] [#preserveoutcome\n",
            "- [x] ] Preserve one terminal or recoverable outcome\n",
        );

        let (new_body, changed) = backfill(body, DOC_ID, &ids());
        assert!(changed);
        let (_, items, _) = parse_items(&new_body);
        assert_eq!(
            items.len(),
            2,
            "different states are not a safe join: {new_body:?}"
        );
        assert!(items.iter().all(|item| item.id != "preserveoutcome"));
        assert_eq!(items[0].text, "[#preserveoutcome");
        assert_eq!(
            items[1].text,
            "] Preserve one terminal or recoverable outcome"
        );
    }

    #[test]
    fn backfill_drops_content_less_empty_bullet() {
        // #icebox-empty-item-phantom-id: a stray empty `- [ ]` must NOT be
        // assigned a phantom hash id; it carries no description and is dropped.
        let body = "- [ ]\n";
        let (new_body, changed) = backfill(body, DOC_ID, &ids());
        assert!(changed);
        assert!(
            !new_body.contains("[#"),
            "empty bullet must not get a phantom id: {new_body:?}"
        );
        let (_, items, _) = parse_items(&new_body);
        assert!(
            items.is_empty(),
            "empty bullet should be dropped: {items:?}"
        );
    }

    #[test]
    fn backfill_drops_spliced_non_item_text_and_reports_what_it_removed() {
        // #adbacklogorphanseg: the exact live shape. A `#capturebacklogatomic`
        // splice left an orphaned exchange heading and a fragment whose leading
        // `- [ ` was eaten, both at column 0. Neither parses as an item, so
        // --backlog-edit/--done could not address them; neither is continuation,
        // so `replace_items` preserved them verbatim; and full-replace is
        // rejected by design. Nothing could remove them.
        //
        // `parse_pending_edit_payload` already REFUSES a payload containing this
        // shape, so the component contract is "a list of items" — it was just
        // enforced on input and not on stored content.
        let body = concat!(
            "### Active\n",
            "- [ ] [#keep] a real item\n",
            "```\n",
            "<dynamic_context_ref contract=\"agent-doc-dynamic-context-manifest-v1\">\n",
            "<context_ref handle=\"tsift://sample/context\" />\n",
            "</dynamic_context_ref>\n",
            "```\n",
            "### Re: #bbpe — gpt-5\n",
            "\n",
            "This remains an operator/live-editor v ] [#fmgc] [focused-cycle] stale duplicate\n",
            "- [ ] [#keep2] another real item\n",
        );
        let (new_body, changed, dropped) = backfill_reporting_dropped_text(body, DOC_ID, &ids());
        assert!(changed);
        assert!(
            dropped.len() >= 3,
            "the context manifest and orphan response fragments must be reported: {dropped:?}"
        );
        assert!(dropped.iter().any(|d| d.contains("<dynamic_context_ref")));
        assert!(dropped.iter().any(|d| d.contains("### Re: #bbpe")));
        assert!(dropped.iter().any(|d| d.contains("[#fmgc]")));
        assert!(!new_body.contains("### Re: #bbpe"));
        assert!(!new_body.contains("operator/live-editor v"));
        assert!(!new_body.contains("<dynamic_context_ref"));
        assert!(!new_body.contains("<context_ref"));

        // The real items either side are untouched — the drop must not take
        // neighbours with it.
        let (_, items, _) = parse_items(&new_body);
        assert_eq!(items.len(), 2, "real items must survive: {items:?}");
        assert_eq!(items[0].id, "keep");
        assert_eq!(items[1].id, "keep2");
        assert!(new_body.contains("a real item") && new_body.contains("another real item"));
        assert!(
            new_body.contains("### Active"),
            "a legitimate section header must survive the splice cleanup: {new_body:?}"
        );
    }

    #[test]
    fn backfill_keeps_indented_continuation_and_blank_spacing() {
        // The guard must distinguish non-item TEXT from an item's continuation
        // and from the blank lines between items. Continuation is indented and
        // belongs to its item; blank segments are spacing, not content. Dropping
        // either would delete real operator text, which is the risk that kept
        // this fix unlanded until it had an audit trail.
        let body = concat!(
            "- [ ] [#parent] parent item\n",
            "  continuation detail that belongs to the parent\n",
            "\n",
            "- [ ] [#next] next item\n",
        );
        let (new_body, _changed, dropped) = backfill_reporting_dropped_text(body, DOC_ID, &ids());
        assert!(
            dropped.is_empty(),
            "nothing legitimate may be dropped: {dropped:?}"
        );
        assert!(
            new_body.contains("continuation detail that belongs to the parent"),
            "indented continuation must survive: {new_body:?}"
        );
        let (_, items, _) = parse_items(&new_body);
        assert_eq!(items.len(), 2);
    }

    #[test]
    fn backfill_drops_complete_fenced_agent_doc_log_but_preserves_other_fences() {
        // #backlogfencedlogcleanup: a captured multi-line terminal transcript
        // is non-item splice debris, while ordinary fenced operator prose is
        // still part of the supported stored-content contract.
        let body = concat!(
            "```text\n",
            "› agent-doc tasks/software/lazily.md\n",
            "• Agent-doc admission still fails because the actor is busy.\n",
            "  I am leaving the session untouched.\n",
            "```\n",
            "```text\n",
            "ordinary operator example\n",
            "```\n",
            "- [ ] [#keep] a real item\n",
        );
        let (new_body, changed, dropped) = backfill_reporting_dropped_text(body, DOC_ID, &ids());
        assert!(changed);
        assert!(!new_body.contains("› agent-doc"));
        assert!(!new_body.contains("Agent-doc admission still fails"));
        assert!(new_body.contains("ordinary operator example"));
        assert!(new_body.contains("[#keep] a real item"));
        assert_eq!(
            dropped.len(),
            5,
            "the complete transcript fence is reported"
        );

        let (second_body, second_changed, second_dropped) =
            backfill_reporting_dropped_text(&new_body, DOC_ID, &ids());
        assert!(!second_changed, "cleanup must be idempotent");
        assert!(second_dropped.is_empty());
        assert_eq!(second_body, new_body);
    }

    #[test]
    fn backfill_drops_complete_absolute_agent_doc_start_transcript() {
        // #componentresidue: exact residue from the live tsift.md incident.
        let body = concat!(
            "```\n",
            "/opt/tools/agent-doc start --route-owned --route-owned-reap-policy keep-alive --resume -- tasks/sample-session.md\n",
            "Error: project controller command `start_session` failed\n",
            "```\n",
            "- [ ] [#keep] a real item\n",
        );

        let (new_body, changed, dropped) = backfill_reporting_dropped_text(body, DOC_ID, &ids());
        assert!(changed);
        assert!(!new_body.contains("agent-doc start"));
        assert!(!new_body.contains("start_session"));
        assert!(new_body.contains("[#keep] a real item"));
        assert_eq!(dropped.len(), 4);
    }

    #[test]
    fn backfill_preserves_unterminated_fenced_agent_doc_log() {
        let body = concat!(
            "```\n",
            "› agent-doc tasks/software/lazily.md\n",
            "captured output without a closing fence\n",
            "- [ ] [#keep] a real item\n",
        );
        let (new_body, changed, dropped) = backfill_reporting_dropped_text(body, DOC_ID, &ids());
        assert!(!changed, "an unmatched fence must fail closed");
        assert!(dropped.is_empty());
        assert_eq!(new_body, body);
    }

    #[test]
    fn backfill_drops_an_absorbed_queue_directive_line_instead_of_minting_an_id() {
        // #adqueuelinephantomid: the wedge of 2026-07-26. An `agent:queue` line
        // spliced into the backlog body (`#capturebacklogatomic`) got a minted
        // id, the `queue` attribute mirrored that id back out as a head, and no
        // response could ever answer it — the agent quotes the *referenced*
        // prompt, so the directive-response materializer logged `found=false`,
        // the reap stranded a retained document-write intent, and preflight
        // refused every cycle while session-check reported ok.
        let body = "- [ ] [#real] a genuine item\n- do [#preflightinbinary]\n- 📌 do [#other]\n";
        let (new_body, changed) = backfill(body, DOC_ID, &ids());
        assert!(changed);
        let (_, items, _) = parse_items(&new_body);
        assert_eq!(
            items.len(),
            1,
            "absorbed queue lines must be dropped, not minted: {items:?}"
        );
        assert_eq!(items[0].id, "real");
        assert!(
            !new_body.contains("do [#preflightinbinary]"),
            "a bare directive reference must not survive backfill: {new_body:?}"
        );
    }

    #[test]
    fn backfill_keeps_a_real_item_that_merely_mentions_a_directive() {
        // The guard is strict on purpose: any prose beyond the directive means
        // the row carries its own content — a genuine item, or a splice that ate
        // a real item's text. Either way dropping it would trade one silent loss
        // for another, so it keeps its id.
        let body = "- do [#alpha] then rebuild the index and verify the gate\n";
        let (new_body, changed) = backfill(body, DOC_ID, &ids());
        assert!(changed, "the row still gains a checkbox and an id");
        let (_, items, _) = parse_items(&new_body);
        assert_eq!(items.len(), 1, "a described item must survive: {items:?}");
        assert!(!items[0].id.is_empty());
        assert!(new_body.contains("then rebuild the index"));
    }

    #[test]
    fn backfill_leaves_a_cemented_directive_row_alone() {
        // Mint-time only. A row that already has an id may be referenced from
        // `agent:done` or a live queue head, so silently dropping it here is a
        // different silent loss. Repair is an explicit edit.
        let body = "- [ ] [#f5gn] do [#sessioncheckturnreactive]\n";
        let (new_body, _) = backfill(body, DOC_ID, &ids());
        let (_, items, _) = parse_items(&new_body);
        assert_eq!(items.len(), 1, "a cemented row must not be dropped");
        assert_eq!(items[0].id, "f5gn");
    }

    #[test]
    fn backfill_drops_id_only_empty_item_self_heal() {
        // Already-cemented phantom (`- [ ] [#1k5y]` with no description) is
        // removed on the next backfill so the bug self-heals.
        let body = "- [ ] [#existing] real item\n- [ ] [#1k5y]\n";
        let (new_body, changed) = backfill(body, DOC_ID, &ids());
        assert!(changed);
        assert!(new_body.contains("[#existing] real item"));
        assert!(
            !new_body.contains("[#1k5y]"),
            "phantom id-only item must be dropped: {new_body:?}"
        );
        let (_, items, _) = parse_items(&new_body);
        assert_eq!(items.len(), 1);
    }

    #[test]
    fn backfill_keeps_empty_text_with_continuation() {
        // Guard against over-dropping: an item with empty header text but a real
        // indented continuation still carries content and must be preserved.
        let body = "- [ ] [#p1]\n  - detail line\n";
        let (new_body, _changed) = backfill(body, DOC_ID, &ids());
        assert!(
            new_body.contains("[#p1]"),
            "item with continuation must survive: {new_body:?}"
        );
        assert!(new_body.contains("detail line"));
    }

    #[test]
    fn backfill_never_inserts_gated() {
        // Legacy items with no checkbox must default to Open `[ ]`,
        // never Gated `[/]`. Gated state is always operator-explicit.
        let body = "- legacy item awaiting v0.32.5\n";
        let (new_body, _) = backfill(body, DOC_ID, &ids());
        assert!(new_body.contains("- [ ] "));
        assert!(!new_body.contains("- [/] "));
    }

    #[test]
    fn backfill_preserves_existing_gated() {
        let body = "- [/] [#eg0w] CommitLock — gate: v0.32.5\n";
        let (new_body, changed) = backfill(body, DOC_ID, &ids());
        assert!(!changed);
        assert_eq!(new_body, body);
    }

    #[test]
    fn backfill_preserves_id_behind_legacy_tilde_checkbox() {
        let body = "- [~] [#q6js] pcpc5e3 08b cut-over proof\n";
        let (new_body, changed) = backfill(body, DOC_ID, &ids());
        assert!(changed);
        assert_eq!(new_body, "- [ ] [#q6js] pcpc5e3 08b cut-over proof\n");
        assert_eq!(new_body.matches("[#").count(), 1);

        let (_, items, _) = parse_items(&new_body);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].state, PendingState::Open);
        assert_eq!(items[0].id, "q6js");
        assert_eq!(items[0].text, "pcpc5e3 08b cut-over proof");
    }

    #[test]
    fn backfill_preserves_interleaved_headers_and_blank_lines() {
        let body = concat!(
            "### Active\n",
            "- legacy one\n",
            "\n",
            "### Later\n",
            "- [ ] [#keep1] keep section\n"
        );
        let (new_body, changed) = backfill(body, DOC_ID, &ids());
        assert!(changed);
        assert!(new_body.contains("### Active"));
        assert!(new_body.contains("\n\n### Later\n"));
        assert!(new_body.contains("[#keep1] keep section"));
        let lines: Vec<&str> = new_body.lines().collect();
        assert_eq!(lines[0], "### Active");
        assert!(lines[1].starts_with("- [ ] [#"));
        assert_eq!(lines[3], "### Later");
    }

    #[test]
    fn backfill_assigns_nested_subtask_ids_prefixed_by_parent() {
        let body = concat!(
            "- parent task\n",
            "  - child dependency\n",
            "  - child subtask\n",
            "- sibling task\n"
        );
        let (new_body, changed) = backfill(body, DOC_ID, &ids());
        assert!(changed);
        assert_eq!(new_body.matches("[#").count(), 4, "got: {new_body}");
        assert!(new_body.contains("  - [ ] [#"));
        let lines: Vec<&str> = new_body.lines().collect();
        let parent_line = lines[0];
        let parent_id = parent_line
            .split("[#")
            .nth(1)
            .and_then(|rest| rest.split(']').next())
            .expect("parent id");
        assert!(
            lines[1].contains(&format!("[#{}-", parent_id)),
            "expected first child id prefixed by parent id, got: {}",
            lines[1]
        );
        assert!(
            lines[2].contains(&format!("[#{}-", parent_id)),
            "expected second child id prefixed by parent id, got: {}",
            lines[2]
        );
    }

    #[test]
    fn backfill_preserves_nested_list_comments_without_tracking_them() {
        let body = concat!(
            "- parent task\n",
            "  - [//]: # (markdown note)\n",
            "  - %%obsidian note%%\n",
            "  - child task\n"
        );
        let (new_body, changed) = backfill(body, DOC_ID, &ids());

        assert!(changed);
        assert!(new_body.contains("  - [//]: # (markdown note)\n"));
        assert!(new_body.contains("  - %%obsidian note%%\n"));
        assert_eq!(new_body.matches("[#").count(), 2, "got: {new_body}");
        assert!(new_body.contains("  - [ ] [#"), "got: {new_body}");
    }

    #[test]
    fn backfill_preserves_existing_nested_subtask_ids() {
        let body = concat!(
            "- [ ] [#tmuxcrash] parent task\n",
            "  - [ ] [#tmuxcrash-abcd] child dependency\n"
        );
        let (new_body, changed) = backfill(body, DOC_ID, &ids());
        assert!(!changed);
        assert_eq!(new_body, body);
    }

    #[test]
    fn backfill_reassigns_duplicate_existing_nested_subtask_ids() {
        let body = concat!(
            "- [ ] [#tmuxcrash] parent task\n",
            "  - [ ] [#tmuxcrash-abcd] child dependency\n",
            "  - [ ] [#tmuxcrash-abcd] child subtask\n"
        );
        let (new_body, changed) = backfill(body, DOC_ID, &ids());
        assert!(changed);
        let lines: Vec<&str> = new_body.lines().collect();
        assert_eq!(lines.len(), 3, "got: {new_body}");
        assert!(lines[1].contains("[#tmuxcrash-abcd]"));
        let second_child_id = lines[2]
            .split("[#")
            .nth(1)
            .and_then(|rest| rest.split(']').next())
            .expect("second child id");
        assert_ne!(second_child_id, "tmuxcrash-abcd");
        assert!(second_child_id.starts_with("tmuxcrash-"));
    }

    #[test]
    fn backfill_preserves_ordered_parent_items() {
        let body = concat!("1. legacy one\n", "2. [ ] [#keep1] keep section\n");
        let (new_body, changed) = backfill(body, DOC_ID, &ids());
        assert!(changed);
        assert!(new_body.starts_with("1. [ ] [#"));
        assert!(new_body.contains("2. [ ] [#keep1] keep section"));
    }

    #[test]
    fn reap_skips_gated() {
        let body = "- [/] [#eg0w] gated\n- [x] [#c9e0] done\n";
        let (new_body, removed) = reap(body).unwrap();
        assert_eq!(removed, vec!["c9e0"]);
        assert!(new_body.contains("[#eg0w]"));
        assert!(!new_body.contains("[#c9e0]"));
    }

    #[test]
    fn reap_removes_checked() {
        let body = "- [ ] [#a3f2] keep\n- [x] [#b1c4] drop\n- [ ] [#c5d6] keep2\n";
        let (new_body, removed) = reap(body).unwrap();
        assert_eq!(removed, vec!["b1c4"]);
        assert!(new_body.contains("a3f2"));
        assert!(!new_body.contains("b1c4"));
        assert!(new_body.contains("c5d6"));
    }

    #[test]
    fn reap_removes_flush_left_spill_with_completed_parent() {
        let body = concat!(
            "- [x] [#b1c4] drop\n",
            "Commands:\n",
            "  cargo test -p agent-doc backlog::\n",
            "Diff:\n",
            "@@ -1 +1 @@\n",
            "- [ ] [#c5d6] keep\n"
        );
        let (new_body, removed) = reap(body).unwrap();
        assert_eq!(removed, vec!["b1c4"]);
        assert!(!new_body.contains("[#b1c4]"));
        assert!(!new_body.contains("Commands:"));
        assert!(!new_body.contains("@@ -1 +1 @@"));
        assert!(new_body.contains("- [ ] [#c5d6] keep"));
    }

    #[test]
    fn reap_preserves_following_heading_text() {
        let body = concat!(
            "- [x] [#b1c4] drop\n",
            "\n",
            "## Next Group\n",
            "- [ ] [#c5d6] keep\n"
        );
        let (new_body, removed) = reap(body).unwrap();
        assert_eq!(removed, vec!["b1c4"]);
        assert!(!new_body.contains("[#b1c4]"));
        assert!(new_body.contains("## Next Group"));
        assert!(new_body.contains("- [ ] [#c5d6] keep"));
    }

    #[test]
    fn reap_noop_when_none_checked() {
        let body = "- [ ] [#a3f2] keep\n";
        let (new_body, removed) = reap(body).unwrap();
        assert!(removed.is_empty());
        assert_eq!(new_body, body);
    }

    #[test]
    fn reap_errors_when_completed_item_is_missing_id() {
        let body = "- [x] legacy done without id\n- [ ] [#keep1] keep\n";
        let err = reap(body).unwrap_err();
        assert!(
            err.to_string()
                .contains("pending reap requires ids for completed items"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn reap_with_items_archives_malformed_flush_left_spill_with_parent() {
        let body = concat!(
            "- [x] [#b1c4] drop\n",
            "Commands:\n",
            "  cargo test -p agent-doc backlog::\n"
        );
        let (_new_body, removed) = reap_with_items(body).unwrap();
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].id, "b1c4");
        assert_eq!(
            removed[0].continuation,
            "Commands:\n  cargo test -p agent-doc backlog::\n"
        );
    }

    #[test]
    fn detect_reorder_same_set_different_order() {
        let snap = "- [ ] [#a1b2] one\n- [ ] [#c3d4] two\n";
        let cur = "- [ ] [#c3d4] two\n- [ ] [#a1b2] one\n";
        let result = detect_reorder(snap, cur);
        assert_eq!(result, Some(vec!["c3d4".to_string(), "a1b2".to_string()]));
    }

    #[test]
    fn detect_reorder_none_when_sets_differ() {
        let snap = "- [ ] [#a1b2] one\n";
        let cur = "- [ ] [#a1b2] one\n- [ ] [#c3d4] two\n";
        assert_eq!(detect_reorder(snap, cur), None);
    }

    #[test]
    fn detect_reorder_none_when_same_order() {
        let snap = "- [ ] [#a1b2] one\n- [ ] [#c3d4] two\n";
        assert_eq!(detect_reorder(snap, snap), None);
    }

    #[test]
    fn op_add_inserts_new_item_with_hash() {
        let body = "";
        let (new_body, id) = op_add(body, "first task", DOC_ID, false).unwrap();
        assert!(new_body.contains("- [ ] [#"));
        assert!(new_body.contains("first task"));
        assert!(!id.is_empty());
    }

    #[test]
    fn op_add_prepends_before_existing_items() {
        let body = "- [ ] [#a1b2] existing task\n- [ ] [#c3d4] later task\n";
        let (new_body, _id) = op_add(body, "new first task", DOC_ID, false).unwrap();
        let lines: Vec<&str> = new_body.lines().collect();
        assert!(
            lines[0].contains("new first task"),
            "expected new item first, got: {}",
            new_body
        );
        assert!(
            lines[1].contains("existing task"),
            "expected previous first item second, got: {}",
            new_body
        );
    }

    #[test]
    fn op_add_identical_active_item_is_idempotent() {
        let body = "- [ ] [#a1b2] deploy\n";
        let outcome = op_add_with_outcome(body, "deploy", DOC_ID, false).unwrap();

        assert_eq!(outcome.body, body);
        assert_eq!(outcome.id, "a1b2");
        assert!(!outcome.inserted);
        assert!(outcome.deduped_key.is_none());
    }

    #[test]
    fn op_add_at_after_inserts_immediately_after_anchor() {
        // #ah0s: --pending-add-after lands directly below the anchor.
        let body = "- [ ] [#a1b2] first\n- [ ] [#c3d4] third\n";
        let (new_body, _id) =
            op_add_at(body, "second", DOC_ID, false, AddPosition::After("a1b2")).unwrap();
        let lines: Vec<&str> = new_body.lines().collect();
        assert!(lines[0].contains("first"), "{new_body}");
        assert!(lines[1].contains("second"), "{new_body}");
        assert!(lines[2].contains("third"), "{new_body}");
    }

    #[test]
    fn op_add_at_before_inserts_immediately_before_anchor() {
        let body = "- [ ] [#a1b2] first\n- [ ] [#c3d4] third\n";
        let (new_body, _id) =
            op_add_at(body, "zeroth", DOC_ID, false, AddPosition::Before("a1b2")).unwrap();
        let lines: Vec<&str> = new_body.lines().collect();
        assert!(lines[0].contains("zeroth"), "{new_body}");
        assert!(lines[1].contains("first"), "{new_body}");
    }

    #[test]
    fn op_add_at_last_appends_at_tail() {
        // #ah0s: --pending-add-back lands at the tail without disturbing the head.
        let body = "- [ ] [#a1b2] first\n- [ ] [#c3d4] second\n";
        let (new_body, _id) =
            op_add_at(body, "tail item", DOC_ID, false, AddPosition::Last).unwrap();
        let lines: Vec<&str> = new_body.lines().collect();
        assert!(lines[0].contains("first"), "{new_body}");
        assert!(lines[2].contains("tail item"), "{new_body}");
    }

    #[test]
    fn op_add_at_after_chains_build_deterministic_order() {
        // #ah0s: chaining after A then after B builds A→B→C with no reorder pass.
        let body = "- [ ] [#a1b2] A\n";
        let (b1, _) =
            op_add_at(body, "id=bbbb B", DOC_ID, false, AddPosition::After("a1b2")).unwrap();
        let (b2, _) = op_add_at(&b1, "C", DOC_ID, false, AddPosition::After("bbbb")).unwrap();
        let lines: Vec<&str> = b2.lines().collect();
        assert!(lines[0].contains(" A"), "{b2}");
        assert!(lines[1].contains(" B"), "{b2}");
        assert!(lines[2].contains(" C"), "{b2}");
    }

    #[test]
    fn op_add_at_unknown_anchor_errors() {
        let body = "- [ ] [#a1b2] first\n";
        let err = op_add_at(body, "x", DOC_ID, false, AddPosition::After("nope")).unwrap_err();
        assert!(err.to_string().contains("anchor id not found"), "{err}");
    }

    #[test]
    fn op_add_preserves_section_headers() {
        let body = concat!(
            "### Active\n",
            "- [ ] [#a1b2] existing task\n",
            "### Later\n",
            "- [ ] [#c3d4] later task\n"
        );
        let (new_body, _id) = op_add(body, "new first task", DOC_ID, false).unwrap();
        let lines: Vec<&str> = new_body.lines().collect();
        assert_eq!(lines[0], "### Active");
        assert!(lines[1].contains("new first task"), "got: {}", new_body);
        assert!(lines[2].contains("existing task"), "got: {}", new_body);
        assert_eq!(lines[3], "### Later");
        assert!(lines[4].contains("later task"), "got: {}", new_body);
    }

    #[test]
    fn op_append_items_preserves_order_after_existing_items() {
        let body = concat!(
            "### Active\n",
            "- [ ] [#a1b2] existing task\n",
            "\n",
            "### Notes\n",
            "Keep this note.\n",
        );
        let appended = vec![
            PendingItem {
                marker: PendingListMarker::Bullet,
                id: "b2c3".to_string(),
                state: PendingState::Open,
                gate_type: None,
                text: "first appended task".to_string(),
                continuation: String::new(),
            },
            PendingItem {
                marker: PendingListMarker::Bullet,
                id: "d4e5".to_string(),
                state: PendingState::Gated,
                gate_type: Some("release".to_string()),
                text: "second appended task".to_string(),
                continuation: String::new(),
            },
        ];

        let new_body = op_append_items(body, &appended);

        assert_eq!(
            new_body,
            concat!(
                "### Active\n",
                "- [ ] [#a1b2] existing task\n",
                "- [ ] [#b2c3] first appended task\n",
                "- [/release] [#d4e5] second appended task\n",
                "\n",
                "### Notes\n",
                "Keep this note.\n",
            )
        );
    }

    #[test]
    fn op_add_renumbers_ordered_lists() {
        let body = "1. [ ] [#a1b2] existing task\n2. [ ] [#c3d4] later task\n";
        let (new_body, _id) = op_add(body, "new first task", DOC_ID, false).unwrap();
        let lines: Vec<&str> = new_body.lines().collect();
        assert!(lines[0].starts_with("1. "), "got: {}", new_body);
        assert!(lines[0].contains("new first task"), "got: {}", new_body);
        assert!(lines[1].starts_with("2. "), "got: {}", new_body);
        assert!(lines[1].contains("existing task"), "got: {}", new_body);
        assert!(lines[2].starts_with("3. "), "got: {}", new_body);
        assert!(lines[2].contains("later task"), "got: {}", new_body);
    }

    #[test]
    fn op_add_accepts_custom_id_prefix() {
        let (new_body, id) = op_add("", "id=ship1 release checklist", DOC_ID, false).unwrap();
        assert_eq!(id, "ship1");
        assert!(new_body.contains("- [ ] [#ship1] release checklist"));
    }

    #[test]
    fn op_add_accepts_custom_id_prefix_with_hash_marker() {
        let (new_body, id) = op_add("", "id=#ship1 release checklist", DOC_ID, false).unwrap();
        assert_eq!(id, "ship1");
        assert!(new_body.contains("- [ ] [#ship1] release checklist"));
    }

    #[test]
    fn op_add_accepts_bracketed_custom_id_prefix() {
        let (new_body, id) = op_add("", "[#ship1] release checklist", DOC_ID, false).unwrap();
        assert_eq!(id, "ship1");
        assert!(new_body.contains("- [ ] [#ship1] release checklist"));
    }

    #[test]
    fn op_add_accepts_long_bracketed_custom_id_prefix() {
        let (new_body, id) = op_add("", "[#sdig2matrix] release checklist", DOC_ID, false).unwrap();
        assert_eq!(id, "sdig2matrix");
        assert!(new_body.contains("- [ ] [#sdig2matrix] release checklist"));
    }

    #[test]
    fn op_add_accepts_hyphenated_custom_id_prefix() {
        let (new_body, id) =
            op_add("", "id=tmuxcrash-abcd release checklist", DOC_ID, false).unwrap();
        assert_eq!(id, "tmuxcrash-abcd");
        assert!(new_body.contains("- [ ] [#tmuxcrash-abcd] release checklist"));
    }

    #[test]
    fn op_add_accepts_hyphenated_bracketed_custom_id_prefix() {
        let (new_body, id) =
            op_add("", "[#tmuxcrash-abcd] release checklist", DOC_ID, false).unwrap();
        assert_eq!(id, "tmuxcrash-abcd");
        assert!(new_body.contains("- [ ] [#tmuxcrash-abcd] release checklist"));
    }

    #[test]
    fn op_add_rejects_bare_bracket_placeholder_prefix() {
        let err = op_add("", "[#] release checklist", DOC_ID, false).unwrap_err();
        assert!(format!("{}", err).contains("bare `[#]` placeholder"));
    }

    #[test]
    fn op_add_rejects_empty_explicit_custom_id_prefix() {
        let err = op_add("", "id=  release checklist", DOC_ID, false).unwrap_err();
        assert!(format!("{}", err).contains("empty custom id"));
    }

    #[test]
    fn op_add_rejects_duplicate_custom_id_prefix() {
        let body = "- [ ] [#ship1] existing task\n";
        let err = op_add(body, "id=ship1 new task", DOC_ID, false).unwrap_err();
        assert!(format!("{}", err).contains("custom id already exists"));
    }

    #[test]
    fn op_add_rejects_missing_text_after_custom_id_prefix() {
        let err = op_add("", "id=ship1", DOC_ID, false).unwrap_err();
        assert!(format!("{}", err).contains("custom id prefix must be followed by item text"));
    }

    #[test]
    fn op_add_rejects_missing_text_after_bracketed_custom_id_prefix() {
        let err = op_add("", "[#ship1]", DOC_ID, false).unwrap_err();
        assert!(
            format!("{}", err).contains("bracketed custom id prefix must be followed by item text")
        );
    }

    #[test]
    fn op_add_rejects_stacked_bracketed_custom_id_prefixes() {
        let err = op_add("", "[#ship1] [#ship2] release checklist", DOC_ID, false).unwrap_err();
        assert!(
            format!("{}", err).contains("duplicate leading custom id prefix"),
            "unexpected error: {}",
            err
        );
    }

    #[test]
    fn op_add_rejects_stacked_mixed_custom_id_prefixes() {
        let err = op_add("", "id=ship1 [#ship2] release checklist", DOC_ID, false).unwrap_err();
        assert!(
            format!("{}", err).contains("duplicate leading custom id prefix"),
            "unexpected error: {}",
            err
        );
    }

    #[test]
    fn op_add_rejects_empty() {
        assert!(op_add("", "   ", DOC_ID, false).is_err());
    }

    #[test]
    fn op_add_rejects_state_marker_prefix() {
        for marker in &["[ ] task", "[/] task", "[x] task", "[X] task"] {
            let err = op_add("", marker, DOC_ID, false).unwrap_err();
            let msg = format!("{}", err);
            assert!(
                msg.contains("state marker"),
                "expected state marker error for '{}', got: {}",
                marker,
                msg
            );
        }
    }

    #[test]
    fn op_add_duplicate_text_is_idempotent() {
        let (body, id) = op_add("", "Wire Sift into corky", DOC_ID, false).unwrap();
        let outcome = op_add_with_outcome(&body, "Wire Sift into corky", DOC_ID, false).unwrap();

        assert_eq!(outcome.body, body);
        assert_eq!(outcome.id, id);
        assert!(!outcome.inserted);
        assert!(outcome.deduped_key.is_none());
    }

    #[test]
    fn op_add_multiline_prompt_keeps_every_line_inside_the_item() {
        // #componentresidue: a captured prompt used to put the full payload in
        // PendingItem::text. Rendering made every line after the title a
        // flush-left Text segment, so same-cycle completion could reap the item
        // while leaving the fenced terminal transcript behind forever.
        let prompt = concat!(
            "id=fixsampleissue Fix sample-session.md issue:\n",
            "```\n",
            "/opt/tools/agent-doc start --route-owned --resume -- tasks/sample-session.md\n",
            "Error: controller generation compare-and-swap failed\n",
            "```",
        );

        let (body, id) = op_add("", prompt, DOC_ID, false).unwrap();
        assert_eq!(id, "fixsampleissue");
        assert!(body.starts_with("- [ ] [#fixsampleissue] Fix sample-session.md issue:\n"));
        assert!(body.contains("  ```\n"));
        assert!(body.contains("  /opt/tools/agent-doc start"));
        assert!(body.contains("  Error: controller generation compare-and-swap failed\n"));

        let (_, items, _) = parse_items(&body);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].text, "Fix sample-session.md issue:");
        assert!(items[0].continuation.contains("/agent-doc start"));

        let done = op_done(&body, "fixsampleissue").unwrap();
        let (reaped, removed) = reap_with_items(&done).unwrap();
        assert_eq!(removed.len(), 1);
        assert!(
            reaped.trim().is_empty(),
            "completion left residue: {reaped:?}"
        );
    }

    #[test]
    fn op_prepend_many_preserves_sequence_order_at_front() {
        let body = "- [ ] [#abcd] existing item\n";
        let outcome = op_prepend_many_with_outcomes(
            body,
            &["first new".to_string(), "second new".to_string()],
            DOC_ID,
            false,
        )
        .unwrap();
        let lines: Vec<&str> = outcome.body.lines().collect();
        assert!(lines[0].contains("first new"), "{}", outcome.body);
        assert!(lines[1].contains("second new"), "{}", outcome.body);
        assert!(lines[2].contains("existing item"), "{}", outcome.body);
        assert_eq!(outcome.outcomes.len(), 2);
        assert!(outcome.outcomes.iter().all(|item| item.inserted));
        assert!(outcome.failures.is_empty());
    }

    #[test]
    fn reserved_batch_keeps_midline_id_as_text_and_skips_only_invalid_sibling() {
        let body = "- [ ] [#existing] Existing work\n";
        let reserved = HashSet::from(["existing".to_string()]);
        let outcome = op_prepend_many_with_outcomes_reserved(
            body,
            &[
                "verify [#existing] yourself".to_string(),
                "[ ] invalid state marker".to_string(),
                "plain sibling work".to_string(),
            ],
            DOC_ID,
            false,
            &reserved,
        )
        .unwrap();

        assert_eq!(outcome.outcomes.len(), 2, "{outcome:?}");
        assert_eq!(outcome.failures.len(), 1, "{outcome:?}");
        assert_eq!(outcome.failures[0].text, "[ ] invalid state marker");
        assert!(outcome.body.contains("verify [#existing] yourself"));
        assert!(outcome.body.contains("plain sibling work"));
        assert!(outcome.body.contains("[#existing] Existing work"));
        assert_eq!(
            outcome
                .outcomes
                .iter()
                .filter(|item| item.id == "existing")
                .count(),
            0,
            "the mention must receive a fresh identity: {outcome:?}"
        );
    }

    #[test]
    fn op_prepend_many_returns_inserted_ids_in_caller_order() {
        let outcome = op_prepend_many_with_outcomes(
            "",
            &[
                "id=first01 first item".to_string(),
                "second auto item".to_string(),
                "[#third03] third item".to_string(),
            ],
            DOC_ID,
            false,
        )
        .unwrap();
        let ids: Vec<&str> = outcome
            .outcomes
            .iter()
            .map(|item| item.id.as_str())
            .collect();
        assert_eq!(ids[0], "first01");
        assert!(!ids[1].is_empty());
        assert_eq!(ids[2], "third03");
        let lines: Vec<&str> = outcome.body.lines().collect();
        assert!(
            lines[0].contains("[#first01] first item"),
            "{}",
            outcome.body
        );
        assert!(lines[1].contains("second auto item"), "{}", outcome.body);
        assert!(
            lines[2].contains("[#third03] third item"),
            "{}",
            outcome.body
        );
    }

    #[test]
    fn op_prepend_many_reports_deduped_symptom_outcomes() {
        let key = SymptomDedupeKey::new("stale_queue_pause", "doc-abc", "queue", "sha256:feedface")
            .unwrap();
        let first = format!("stale queue pause {}", key.marker());
        let first_outcome = op_add_with_outcome("", &first, DOC_ID, false).unwrap();
        let repeat = format!("stale queue pause observed again {}", key.marker());
        let outcome = op_prepend_many_with_outcomes(
            &first_outcome.body,
            &["new regular task".to_string(), repeat],
            DOC_ID,
            false,
        )
        .unwrap();
        assert_eq!(outcome.outcomes.len(), 2);
        assert!(outcome.outcomes[0].inserted);
        assert!(!outcome.outcomes[1].inserted);
        assert_eq!(outcome.outcomes[1].id, first_outcome.id);
        assert_eq!(outcome.outcomes[1].deduped_key.as_ref(), Some(&key));
        assert!(
            outcome.body.contains("new regular task"),
            "{}",
            outcome.body
        );
        assert!(
            outcome
                .body
                .contains("  evidence: stale queue pause observed again"),
            "{}",
            outcome.body
        );
    }

    #[test]
    fn op_add_dedupes_symptom_key_by_attaching_evidence() {
        let key = SymptomDedupeKey::new("stale_queue_pause", "doc-abc", "queue", "sha256:feedface")
            .unwrap();
        let first = format!("stale queue pause {}", key.marker());
        let first_outcome = op_add_with_outcome("", &first, DOC_ID, false).unwrap();
        assert!(first_outcome.inserted);

        let repeat = format!("stale queue pause observed again {}", key.marker());
        let repeat_outcome =
            op_add_with_outcome(&first_outcome.body, &repeat, DOC_ID, false).unwrap();

        assert!(!repeat_outcome.inserted);
        assert_eq!(repeat_outcome.id, first_outcome.id);
        assert_eq!(repeat_outcome.deduped_key.as_ref(), Some(&key));
        assert_eq!(repeat_outcome.body.matches("[#").count(), 1);
        assert!(repeat_outcome.body.contains("stale queue pause "));
        assert!(
            repeat_outcome
                .body
                .contains("  evidence: stale queue pause observed again")
        );
    }

    #[test]
    fn parse_bare_hash_placeholder_strips_marker() {
        let item = parse_item_line("- [ ] [#] Wire Sift into corky").unwrap();
        assert_eq!(item.id, "");
        assert_eq!(item.text, "Wire Sift into corky");
    }

    #[test]
    fn backfill_strips_bare_hash_placeholder() {
        let body = "- [ ] [#] task with placeholder\n";
        let (new_body, changed) = backfill(body, DOC_ID, &ids());
        assert!(changed);
        assert!(new_body.contains("[#"), "should have a hash id");
        // The bare [#] should be consumed — only one [# in the output
        let hash_count = new_body.matches("[#").count();
        assert_eq!(hash_count, 1, "expected exactly one [# in: {}", new_body);
        assert!(new_body.contains("task with placeholder"));
        assert!(
            !new_body.contains("[#] task"),
            "bare [#] should not survive in text"
        );
    }

    #[test]
    fn parse_bare_hash_placeholder_no_checkbox() {
        // `- [#] text` — no checkbox, bare placeholder
        let item = parse_item_line("- [#] no checkbox").unwrap();
        assert_eq!(item.id, "");
        assert_eq!(item.state, PendingState::Open);
        assert_eq!(item.text, "no checkbox");
    }

    #[test]
    fn parse_bare_hash_placeholder_gated() {
        // `- [/] [#] gated task` — gated with bare placeholder
        let item = parse_item_line("- [/] [#] gated task").unwrap();
        assert_eq!(item.id, "");
        assert_eq!(item.state, PendingState::Gated);
        assert_eq!(item.text, "gated task");
    }

    #[test]
    fn backfill_strips_multiple_bare_placeholders() {
        // Multiple items each with bare [#] — all should get real IDs
        let body = "- [ ] [#] first task\n- [ ] [#] second task\n";
        let (new_body, changed) = backfill(body, DOC_ID, &ids());
        assert!(changed);
        let (_, items, _) = parse_items(&new_body);
        assert_eq!(items.len(), 2);
        assert!(!items[0].id.is_empty(), "first should have id");
        assert!(!items[1].id.is_empty(), "second should have id");
        assert_ne!(items[0].id, items[1].id, "ids should be unique");
        // No residual [#] in text
        assert!(
            !items[0].text.contains("[#]"),
            "first text has residual [#]: {}",
            items[0].text
        );
        assert!(
            !items[1].text.contains("[#]"),
            "second text has residual [#]: {}",
            items[1].text
        );
    }

    #[test]
    fn backfill_preserves_long_custom_id() {
        let body = "- [ ] [#sdig2matrix] Fixture evidence matrix\n";
        let (new_body, changed) = backfill(body, DOC_ID, &ids());
        assert!(!changed);
        assert_eq!(new_body, body);
    }

    #[test]
    fn canonicalize_tracked_work_body_backfills_missing_id() {
        let body = "- write focused extraction tests\n";

        let canonical = canonicalize_tracked_work_body(body, DOC_ID);

        assert!(canonical.starts_with("- [ ] [#"), "{canonical}");
        assert!(canonical.contains("write focused extraction tests"));
    }

    #[test]
    fn backfill_idempotent_after_placeholder_strip() {
        // After stripping [#] and assigning ID, second backfill should be a no-op
        let body = "- [ ] [#] task\n";
        let (first_pass, _) = backfill(body, DOC_ID, &ids());
        let (second_pass, changed) = backfill(&first_pass, DOC_ID, &ids());
        assert!(
            !changed,
            "second backfill should be no-op, got: {}",
            second_pass
        );
        assert_eq!(first_pass, second_pass);
    }

    #[test]
    fn op_add_dedup_case_sensitive() {
        // Different casing should NOT be considered duplicate
        let (body, _) = op_add("", "Wire Sift", DOC_ID, false).unwrap();
        let result = op_add(&body, "wire sift", DOC_ID, false);
        assert!(result.is_ok(), "different case should not be duplicate");
    }

    #[test]
    fn op_add_dedup_across_states() {
        // Item exists as gated; adding same text as open is still an active
        // duplicate and should return the existing row idempotently.
        let (body, id) = op_add("", "deploy to prod", DOC_ID, true).unwrap();
        let outcome = op_add_with_outcome(&body, "deploy to prod", DOC_ID, false).unwrap();

        assert_eq!(outcome.body, body);
        assert_eq!(outcome.id, id);
        assert!(!outcome.inserted);
        assert!(outcome.deduped_key.is_none());
    }

    #[test]
    fn op_add_gated_produces_gated_item() {
        let (new_body, id) = op_add("", "gated task", DOC_ID, true).unwrap();
        assert!(new_body.contains("[/]"), "expected [/] in: {}", new_body);
        assert!(new_body.contains(&format!("[#{}]", id)));
        assert!(new_body.contains("gated task"));
    }

    #[test]
    fn op_add_returns_assigned_id() {
        let (body, id1) = op_add("", "task one", DOC_ID, false).unwrap();
        assert!(!id1.is_empty());
        assert!(body.contains(&format!("[#{}]", id1)));
        let (body2, id2) = op_add(&body, "task two", DOC_ID, false).unwrap();
        assert_ne!(id1, id2);
        assert!(body2.contains(&format!("[#{}]", id2)));
    }

    #[test]
    fn op_add_extracts_inline_tag_as_id() {
        let (new_body, id) = op_add(
            "",
            "2026-05-11 [#nopatchbackopencode] OpenCode agent-doc turn completed",
            DOC_ID,
            false,
        )
        .unwrap();
        assert_eq!(id, "nopatchbackopencode");
        assert!(
            new_body.contains(
                "- [ ] [#nopatchbackopencode] 2026-05-11 OpenCode agent-doc turn completed"
            ),
            "got: {}",
            new_body
        );
    }

    #[test]
    fn op_add_inline_tag_strips_from_text() {
        let (new_body, id) = op_add("", "fix [#mybug] the thing", DOC_ID, false).unwrap();
        assert_eq!(id, "mybug");
        assert!(
            new_body.contains("- [ ] [#mybug] fix the thing"),
            "got: {}",
            new_body
        );
    }

    #[test]
    fn op_add_inline_tag_at_end() {
        let (new_body, id) = op_add("", "deploy the thing [#deploy1]", DOC_ID, false).unwrap();
        assert_eq!(id, "deploy1");
        assert!(
            new_body.contains("- [ ] [#deploy1] deploy the thing"),
            "got: {}",
            new_body
        );
    }

    #[test]
    fn op_add_inline_tag_dedup_uses_cleaned_text() {
        let (body, _) = op_add("", "fix [#mybug] the thing", DOC_ID, false).unwrap();
        let outcome = op_add_with_outcome(&body, "fix [#mybug] the thing", DOC_ID, false).unwrap();

        assert_eq!(outcome.body, body);
        assert_eq!(outcome.id, "mybug");
        assert!(!outcome.inserted);
        assert!(outcome.deduped_key.is_none());
    }

    #[test]
    fn op_add_inline_tag_rejects_existing_id() {
        let body = "- [ ] [#mybug] existing task\n";
        let err = op_add(body, "fix [#mybug] new task", DOC_ID, false).unwrap_err();
        assert!(
            format!("{}", err).contains("inline tag id already exists"),
            "expected inline tag id already exists, got: {}",
            err
        );
    }

    #[test]
    fn op_add_inline_tag_ignores_invalid_tag() {
        let (new_body, id) =
            op_add("", "see [#not-a-valid tag] because spaces", DOC_ID, false).unwrap();
        assert_ne!(id, "not-a-valid");
        assert!(
            new_body.contains("see [#not-a-valid tag] because spaces"),
            "got: {}",
            new_body
        );
    }

    #[test]
    fn op_add_leading_prefix_takes_precedence_over_inline() {
        let (new_body, id) =
            op_add("", "[#myid] text with [#other] inline", DOC_ID, false).unwrap();
        assert_eq!(id, "myid");
        assert!(
            new_body.contains("- [ ] [#myid] text with [#other] inline"),
            "got: {}",
            new_body
        );
    }

    #[test]
    fn op_add_promotes_leading_bare_tag_to_id() {
        // Operator-reported gap (#qexplicitid): an agent that adds
        // `#mergestatemachine3 JB+VSCode report…` must get
        // `[#mergestatemachine3] JB+VSCode report…`, not a generated hash with
        // the tag left dangling in the text.
        let (new_body, id) = op_add(
            "",
            "#mergestatemachine3 JB+VSCode report attach/detach through SM",
            DOC_ID,
            false,
        )
        .unwrap();
        assert_eq!(id, "mergestatemachine3");
        assert!(
            new_body
                .contains("- [ ] [#mergestatemachine3] JB+VSCode report attach/detach through SM"),
            "got: {}",
            new_body
        );
    }

    #[test]
    fn op_add_leading_bare_tag_with_trailing_equals_keeps_auto_hash() {
        // A compound topic label like `#lazilyspecpin=Pin …` is NOT an id
        // request — the `=` terminator disqualifies promotion, so the item
        // keeps an auto hash id and the full text is preserved.
        let (new_body, id) =
            op_add("", "#lazilyspecpin=Pin the vocabulary", DOC_ID, false).unwrap();
        assert_ne!(id, "lazilyspecpin");
        assert!(
            new_body.contains("#lazilyspecpin=Pin the vocabulary"),
            "got: {}",
            new_body
        );
    }

    /// A derived id should read like the work it names, not like `#0dsr`.
    #[test]
    fn derive_representative_id_uses_the_items_own_keywords() {
        assert_eq!(
            derive_representative_id(
                "The free text queue items were not immediately replaced by a new backlog item."
            )
            .as_deref(),
            Some("freetextqueue")
        );
        assert_eq!(
            derive_representative_id("We should immediately self-heal, in real time.").as_deref(),
            Some("immediatelyselfheal")
        );
    }

    /// Structural noise must not leak into an id: fenced logs, quoted context,
    /// inline code spans, stopwords, and bare numbers all carry no selectivity.
    #[test]
    fn derive_representative_id_ignores_structural_noise() {
        let text = concat!(
            "Replace the 10 second TTL with a witness.\n",
            "> quoted prior response about caching\n",
            "```\nERROR nonrepresentative log line\n```\n",
        );
        let id = derive_representative_id(text).expect("directive yields an id");
        assert_eq!(id, "replacesecondttl");
        assert!(!id.contains("quoted"), "blockquote context leaked: {id}");
        assert!(!id.contains("error"), "fenced log leaked: {id}");

        let with_code = derive_representative_id("Promote heads using `do [#task-id]` syntax.")
            .expect("directive yields an id");
        assert!(
            !with_code.contains("task"),
            "inline code span leaked: {with_code}"
        );
    }

    /// `#tag` references name OTHER work. Minting one as this item's identity
    /// would invent an id the operator never assigned and collide with the
    /// referenced item — the same invariant `op_add` enforces for bare tags.
    #[test]
    fn derive_representative_id_never_mints_a_referenced_tag_as_the_id() {
        assert_eq!(derive_representative_id("#somereference"), None);
        let id = derive_representative_id("Verify the fix from #somereference regressed nothing.")
            .expect("surrounding prose still yields an id");
        assert!(
            !id.contains("somereference"),
            "referenced tag leaked into the id: {id}"
        );
    }

    /// `#operatorverifyliveid`: the SKILL tells agents to tag operator-gated
    /// follow-ups `[operator-verify]`. That tag used to push an explicit `#id`
    /// out of leading position, so the id was discarded and a slug was minted
    /// from the tag's OWN words — meaning every `[operator-verify]` item derived
    /// `operatorverifylive` and collided. Observed live on
    /// tasks/agent-doc/agent-doc-bugs2.md, where the collision blocked queue
    /// dispatch with `preset_item_id_collision`.
    #[test]
    fn a_leading_state_tag_does_not_swallow_the_explicit_id() {
        assert_eq!(
            leading_bare_tag_id("[operator-verify] #panewindowdriftverify Live-pane proof"),
            Some((
                "panewindowdriftverify".to_string(),
                "[operator-verify] Live-pane proof".to_string()
            )),
            "the explicit id wins and the tag stays on the item text"
        );
        assert_eq!(
            leading_bare_tag_id("[operator-verify] [clean-session] #someid text"),
            Some((
                "someid".to_string(),
                "[operator-verify] [clean-session] text".to_string()
            )),
            "several stacked tags"
        );
        assert_eq!(
            leading_bare_tag_id("#someid text"),
            Some(("someid".to_string(), "text".to_string())),
            "no tag: unchanged"
        );
    }

    /// Two `[operator-verify]` items about different things must not derive the
    /// same id. Identity comes from what the item is ABOUT, not its state tag.
    #[test]
    fn a_leading_state_tag_does_not_contribute_id_words() {
        assert_eq!(
            derive_representative_id("[operator-verify] Live-pane proof for stashed columns")
                .as_deref(),
            Some("livepaneproof")
        );
        assert_ne!(
            derive_representative_id("[operator-verify] Live-pane proof for stashed columns"),
            derive_representative_id("[operator-verify] Live replica panic proof"),
            "distinct subjects must derive distinct ids"
        );
    }

    /// The state-tag split must not eat a bracketed custom id or ordinary
    /// bracketed prose, and must leave non-tag text alone.
    #[test]
    fn state_tag_split_is_narrow() {
        assert_eq!(
            split_leading_state_tags("[#customid] text"),
            ("", "[#customid] text")
        );
        assert_eq!(split_leading_state_tags("plain text"), ("", "plain text"));
        assert_eq!(
            split_leading_state_tags("[not closed text"),
            ("", "[not closed text")
        );
        assert_eq!(
            split_leading_state_tags("[has space] text"),
            ("", "[has space] text"),
            "a tag is a single alphanumeric/hyphen token"
        );
        assert_eq!(
            split_leading_state_tags("[operator-verify] rest"),
            ("[operator-verify]", "rest")
        );
    }

    /// `#idcollisionnamespace`: the live shape. A derived id that duplicates an
    /// id active in `agent:review` (or a prompt preset) used to be emitted
    /// as-is, because `taken` only covered the list being added to. The
    /// resulting two-active-meanings ambiguity blocked queue dispatch.
    /// `#baretagidcollide`: a leading bare `#tag` is an INFERENCE, not a
    /// request, so an already-taken tag means "this is a classification tag,
    /// not an id" — the add takes a generated id and keeps the tag in the text.
    ///
    /// Treating the inference as an explicit request made a document-wide tag
    /// single-use: the first `--backlog-add "#agent-doc-bug ..."` claimed the
    /// id and every later one failed the whole turn closed. Observed twice on
    /// `tasks/agent-doc/agent-doc-bugs2.md`, the second time while closing out
    /// an unrelated item.
    #[test]
    fn a_taken_bare_tag_becomes_body_text_instead_of_failing_the_add() {
        let doc = concat!(
            "---\nprompt_presets:\n  '#agent-doc-bug': x\n---\n\n",
            "<!-- agent:backlog -->\n<!-- /agent:backlog -->\n"
        );
        let reserved = document_reserved_identity_ids(doc);
        assert!(reserved.contains("agent-doc-bug"), "precondition");

        let text = "#agent-doc-bug plan reports an undrainable queue head";
        // The enforcement layer must not see this as an explicit request.
        assert_eq!(
            explicit_custom_id(text),
            None,
            "an inferred bare tag is not an explicit id request"
        );
        assert!(
            explicit_new_item_id_collision(doc, text).is_none(),
            "so it must not fail closed on collision"
        );

        let outcome = op_add_with_outcome_reserved("", text, DOC_ID, false, &reserved).unwrap();
        assert_ne!(outcome.id, "agent-doc-bug", "the taken id is not claimed");
        assert!(
            outcome.body.contains("#agent-doc-bug"),
            "the tag stays in the item text: {}",
            outcome.body
        );

        // The same holds when the tag is taken by an active BACKLOG item rather
        // than a preset — that is the shape a second `#agent-doc-bug` add hits.
        let doc_with_item = concat!(
            "<!-- agent:backlog -->\n",
            "- [ ] [#agent-doc-bug] the first tagged item\n",
            "<!-- /agent:backlog -->\n"
        );
        let reserved = document_reserved_identity_ids(doc_with_item);
        let body = "- [ ] [#agent-doc-bug] the first tagged item\n";
        let outcome = op_add_with_outcome_reserved(body, text, DOC_ID, false, &reserved).unwrap();
        assert_ne!(outcome.id, "agent-doc-bug");
    }

    /// GH #306: todo rows share the tracked-work id namespace. A free-text add
    /// that cites a todo id must keep the citation as prose and coin a new id.
    #[test]
    fn a_todo_id_is_reserved_from_inferred_inline_identity() {
        let doc = concat!(
            "<!-- agent:todo -->\n",
            "- [ ] [#draftreview] Review the draft MR\n",
            "<!-- /agent:todo -->\n\n",
            "<!-- agent:backlog -->\n",
            "<!-- /agent:backlog -->\n",
        );
        let reserved = document_reserved_identity_ids(doc);
        assert!(reserved.contains("draftreview"), "todo id must be reserved");

        let text = "Why is [#draftreview] still in the todo?";
        let outcome = op_add_with_outcome_reserved("", text, DOC_ID, false, &reserved).unwrap();
        assert_ne!(outcome.id, "draftreview");
        assert!(outcome.body.contains(text), "citation must remain in prose");
    }

    /// The inference still applies when the tag is free — this is the behavior
    /// `leading_bare_tag_id` exists for, and the collision guard must not
    /// disable it.
    #[test]
    fn a_free_bare_tag_is_still_promoted_to_the_item_id() {
        let doc = "<!-- agent:backlog -->\n<!-- /agent:backlog -->\n";
        let reserved = document_reserved_identity_ids(doc);
        let outcome = op_add_with_outcome_reserved(
            "",
            "[operator-verify] #panewindowdriftverify Live-pane proof",
            DOC_ID,
            false,
            &reserved,
        )
        .unwrap();
        assert_eq!(outcome.id, "panewindowdriftverify");
    }

    /// `#respondcloseoutbacklog`: applying the SAME bare-tag add a second time
    /// is the same mutation, not a new item.
    ///
    /// Observed live 2026-10-11 on `tasks/agent-doc/agent-doc-bugs.md`: a
    /// `respond --backlog-add "#loadbudgettests [agent-doc] ..."` closeout was
    /// applied by the retained foreground write AND by the captured-finalize
    /// resume. The first application promoted the tag to the id; the second
    /// saw that id already taken, fell into the `#baretagidcollide` degrade
    /// path, and filed `[#wallclockbudget] #loadbudgettests [agent-doc] ...` —
    /// a coined id with the given id left in the text. Four adds became eight
    /// backlog items and eight queue heads.
    /// `#nestedtodoadd`: canonicalization turns an add's `  - child` lines
    /// into tracked subtasks, so a replay compares them as replay identity.
    #[test]
    fn a_replayed_add_with_nested_sub_items_is_a_no_op_after_canonicalization() {
        let text = "Sync PM state\n  - GitHub issues\n  - Jira tickets";
        let first = op_add_with_outcome_reserved("", text, DOC_ID, false, &HashSet::new()).unwrap();
        assert!(first.inserted);
        let canonical = canonicalize_tracked_work_body(&first.body, DOC_ID);
        assert!(
            canonical.contains(&format!("  - [ ] [#{}-", first.id)),
            "precondition: sub-items become tracked subtasks: {canonical}"
        );
        // The operator checks one subtask off; the replay is still the same item.
        let checked = canonical.replacen("  - [ ] [#", "  - [x] [#", 1);
        for body in [&canonical, &checked] {
            let replay =
                op_add_with_outcome_reserved(body, text, DOC_ID, false, &HashSet::new()).unwrap();
            assert!(
                !replay.inserted,
                "the replay must not insert: {}",
                replay.body
            );
            assert_eq!(replay.id, first.id);
            assert_eq!(&replay.body, body);
        }
        // An explicit-id replay is satisfied by the canonical item.
        let doc = format!(
            "<!-- agent:backlog -->\n{}<!-- /agent:backlog -->\n",
            canonicalize_tracked_work_body(
                &op_add_with_outcome_reserved(
                    "",
                    "id=pmsync Sync\n  - one",
                    DOC_ID,
                    false,
                    &HashSet::new()
                )
                .unwrap()
                .body,
                DOC_ID
            )
        );
        assert!(doc.contains("  - [ ] [#pmsync-"), "{doc}");
        assert!(explicit_add_already_satisfied(&doc, "id=pmsync Sync\n  - one").is_some());
        // Different sub-items are a different add.
        assert!(explicit_add_already_satisfied(&doc, "id=pmsync Sync\n  - two").is_none());
    }

    #[test]
    fn a_replayed_bare_tag_add_is_a_no_op_not_a_coined_duplicate() {
        let text = "#loadbudgettests [agent-doc] Wall-clock budget tests fail under load";
        let first = op_add_with_outcome_reserved("", text, DOC_ID, false, &HashSet::new()).unwrap();
        assert_eq!(first.id, "loadbudgettests");
        assert!(first.inserted);

        let doc = format!(
            "<!-- agent:backlog -->\n{}<!-- /agent:backlog -->\n",
            first.body
        );
        let reserved = document_reserved_identity_ids(&doc);
        assert!(reserved.contains("loadbudgettests"), "precondition");

        let replay = op_add_with_outcome_reserved(&first.body, text, DOC_ID, false, &reserved)
            .expect("replaying the same add must not fail");
        assert!(
            !replay.inserted,
            "the replay must not insert: {}",
            replay.body
        );
        assert_eq!(
            replay.id, "loadbudgettests",
            "the replay names the given id"
        );
        assert_eq!(
            replay.body, first.body,
            "the replay leaves the body untouched"
        );

        // The full-document witness agrees, so the io layer and the resume can
        // skip the write entirely.
        let satisfied = add_already_satisfied(&doc, text).expect("inferred add is satisfied");
        assert_eq!(satisfied.id, "loadbudgettests");
        assert_eq!(satisfied.component, "backlog");
        // Line wrapping is the only difference a replay can introduce.
        assert!(
            add_already_satisfied(
                &doc,
                "#loadbudgettests [agent-doc] Wall-clock budget\n  tests fail under load"
            )
            .is_some()
        );
    }

    /// The idempotent replay must not weaken `#baretagidcollide`: a taken tag
    /// carrying DIFFERENT text is still a classification tag, so it keeps its
    /// tag in the text and takes a generated id.
    #[test]
    fn a_taken_bare_tag_with_different_text_still_takes_a_generated_id() {
        let body = "- [ ] [#agent-doc-bug] the first tagged item\n";
        let doc = format!("<!-- agent:backlog -->\n{body}<!-- /agent:backlog -->\n");
        let reserved = document_reserved_identity_ids(&doc);
        let text = "#agent-doc-bug plan reports an undrainable queue head";
        assert!(add_already_satisfied(&doc, text).is_none());
        let outcome = op_add_with_outcome_reserved(body, text, DOC_ID, false, &reserved).unwrap();
        assert!(outcome.inserted);
        assert_ne!(outcome.id, "agent-doc-bug");
        assert!(outcome.body.contains("#agent-doc-bug plan reports"));
    }

    /// An EXPLICIT request keeps failing closed — `id=` / `[#id]` really is an
    /// unambiguous ask, so a collision there is a genuine conflict.
    #[test]
    fn an_explicit_id_collision_still_fails_closed() {
        let doc = concat!(
            "---\nprompt_presets:\n  '#agent-doc-bug': x\n---\n\n",
            "<!-- agent:backlog -->\n<!-- /agent:backlog -->\n"
        );
        for form in ["id=agent-doc-bug some text", "[#agent-doc-bug] some text"] {
            assert_eq!(
                explicit_custom_id(form).as_deref(),
                Some("agent-doc-bug"),
                "{form} is an explicit request"
            );
            assert!(
                explicit_new_item_id_collision(doc, form).is_some(),
                "{form} must still be refused"
            );
        }
    }

    /// `#todoaddidhijack`: the tracked-work add paths share the todo rule —
    /// an explicit `id=` always wins over a `#<id>` citation in the text, even one
    /// naming an open item in another component, and an explicit id an open
    /// item in ANOTHER component owns is refused (the review/icebox/backlog
    /// guard every add path runs).
    #[test]
    fn todoaddidhijack_explicit_tracked_id_wins_and_never_takes_an_open_id() {
        let doc = concat!(
            "<!-- agent:backlog -->\n",
            "- [/] [#jbshrinkrestarts] Shrink JetBrains restarts\n",
            "<!-- /agent:backlog -->\n",
            "<!-- agent:review -->\n",
            "- [/] [#gatex] launcher policy decision\n",
            "<!-- /agent:review -->\n",
            "<!-- agent:icebox -->\n<!-- /agent:icebox -->\n",
        );
        let live = "id=jb339r1decision Decide R1 once #jbshrinkrestarts reports its benchmark";
        assert_eq!(explicit_custom_id(live).as_deref(), Some("jb339r1decision"));
        assert!(explicit_new_item_id_collision(doc, live).is_none());
        let (body, id) = op_add("", live, DOC_ID, false).unwrap();
        assert_eq!(id, "jb339r1decision");
        assert!(
            body.contains("[#jb339r1decision] Decide R1 once #jbshrinkrestarts reports"),
            "{body}"
        );
        for (form, owner) in [
            ("id=jbshrinkrestarts icebox copy", "agent:backlog"),
            ("[#jbshrinkrestarts] review copy", "agent:backlog"),
            ("id=gatex backlog copy", "agent:review"),
        ] {
            let collision = explicit_new_item_id_collision(doc, form)
                .unwrap_or_else(|| panic!("{form} must be refused"));
            assert_eq!(collision.sources, vec![owner.to_string()], "{form}");
            let err = ensure_new_item_explicit_id_available(doc, form).unwrap_err();
            assert!(
                err.to_string()
                    .contains("refusing to add item with explicit id"),
                "{err}"
            );
        }
    }

    #[test]
    fn a_derived_id_dodges_ids_reserved_by_other_sources() {
        let doc = concat!(
            "---\nprompt_presets:\n  '#next-steps': x\n---\n\n",
            "<!-- agent:review -->\n",
            "- [/] [#livepaneproof] Live-pane proof for the replica panic\n",
            "<!-- /agent:review -->\n",
            "<!-- agent:backlog -->\n<!-- /agent:backlog -->\n"
        );
        let reserved = document_reserved_identity_ids(doc);
        assert!(reserved.contains("livepaneproof"));
        assert!(
            reserved.contains("next-steps"),
            "presets are identities too"
        );

        let text = "Live-pane proof for stashed columns";
        assert_eq!(
            derive_representative_id(text).as_deref(),
            Some("livepaneproof"),
            "precondition: this text derives the id already held by review"
        );

        let outcome = op_add_with_outcome_reserved("", text, DOC_ID, false, &reserved).unwrap();
        assert_ne!(
            outcome.id, "livepaneproof",
            "a derived id must not duplicate an id active in another source"
        );
        assert!(
            outcome.id.starts_with("livepaneproof"),
            "readability is kept"
        );
    }

    /// GH #289: completed identities are historical names, not free names. A
    /// second URL-led item (or any other text deriving the same slug) must not
    /// reuse an id merely because the first item moved to `agent:done`.
    #[test]
    fn a_derived_id_dodges_completed_and_inline_done_ids() {
        let doc = concat!(
            "<!-- agent:backlog -->\n",
            "- [x] [#completedrow] Completed but not reaped\n",
            "<!-- /agent:backlog -->\n",
            "<!-- agent:done -->\n",
            "- 2026-10-17 [#livepaneproof] Live-pane proof for the first case; cites [#notowned]\n",
            "<!-- /agent:done -->\n"
        );
        let reserved = document_reserved_identity_ids(doc);
        assert!(reserved.contains("completedrow"));
        assert!(reserved.contains("livepaneproof"));
        assert!(
            !reserved.contains("notowned"),
            "a prose citation is not an archived item's identity"
        );

        let text = "Live-pane proof for the second case";
        assert_eq!(
            derive_representative_id(text).as_deref(),
            Some("livepaneproof"),
            "precondition: the new text derives the archived id"
        );
        let outcome = op_add_with_outcome_reserved("", text, DOC_ID, false, &reserved).unwrap();
        assert_ne!(outcome.id, "livepaneproof");
        assert!(outcome.id.starts_with("livepaneproof"));
    }

    /// Without the reserved set the old behavior is reproduced exactly — the
    /// guard above is doing the work, not incidental slug drift.
    #[test]
    fn an_empty_reserved_set_reproduces_the_collision() {
        let outcome = op_add_with_outcome_reserved(
            "",
            "Live-pane proof for stashed columns",
            DOC_ID,
            false,
            &HashSet::new(),
        )
        .unwrap();
        assert_eq!(outcome.id, "livepaneproof");
    }

    /// No distinctive keywords means a surrogate hash is the honest answer.
    #[test]
    fn derive_representative_id_declines_when_text_has_no_keywords() {
        assert_eq!(derive_representative_id(""), None);
        assert_eq!(derive_representative_id("the and but for not"), None);
        assert_eq!(derive_representative_id("agent doc"), None);
    }

    /// Readability must never cost uniqueness.
    #[test]
    fn assign_unique_id_disambiguates_a_taken_representative_id() {
        let mut taken = HashSet::new();
        let text = "Replace the TTL with a liveness witness";
        let first = assign_unique_id(text, DOC_ID, &taken);
        assert_eq!(first, "replacettlliveness");
        taken.insert(first.clone());

        let second = assign_unique_id(text, DOC_ID, &taken);
        assert_ne!(second, first, "a taken id must not be reused");
        assert!(
            second.starts_with("replacettlliveness-"),
            "disambiguation should stay readable: {second}"
        );
    }

    /// Text with no keywords still gets a working surrogate id.
    #[test]
    fn assign_unique_id_falls_back_to_the_surrogate_hash() {
        let taken = HashSet::new();
        let id = assign_unique_id("the and but", DOC_ID, &taken);
        assert_eq!(id, assign_unique_hash("the and but", DOC_ID, &taken));
        assert!(is_valid_pending_id(&id));
    }

    #[test]
    fn op_add_leading_bare_tag_alone_is_reference_not_id() {
        // A bare `#tag` that IS the whole line is a reference, not an id
        // request: it must be left untouched and get an auto hash id.
        let (new_body, id) = op_add("", "#somereference", DOC_ID, false).unwrap();
        assert_ne!(id, "somereference");
        assert!(new_body.contains("#somereference"), "got: {}", new_body);
    }

    #[test]
    fn op_add_leading_bare_tag_rejects_existing_id() {
        let body = "- [ ] [#mergestatemachine3] existing task\n";
        let err = op_add(body, "#mergestatemachine3 new task", DOC_ID, false).unwrap_err();
        assert!(
            format!("{}", err).contains("inline tag id already exists"),
            "expected inline tag id already exists, got: {}",
            err
        );
    }

    #[test]
    fn op_done_marks_checked() {
        let body = "- [ ] [#a1b2] task\n";
        let new_body = op_done(body, "a1b2").unwrap();
        assert!(new_body.contains("[x]"));
    }

    #[test]
    fn op_done_accepts_hash_prefixed_id() {
        let body = "- [ ] [#a1b2] task\n";
        let new_body = op_done(body, "#a1b2").unwrap();
        assert!(new_body.contains("- [x] [#a1b2] task"));
    }

    #[test]
    fn op_done_unknown_id_errors() {
        let body = "- [ ] [#a1b2] task\n";
        assert!(op_done(body, "zzzz").is_err());
    }

    #[test]
    fn op_edit_preserves_hash() {
        let body = "- [ ] [#a1b2] original\n";
        let new_body = op_edit(body, "a1b2", "updated").unwrap();
        assert!(new_body.contains("[#a1b2]"));
        assert!(new_body.contains("updated"));
        assert!(!new_body.contains("original"));
    }

    #[test]
    fn op_edit_many_applies_edits_in_order() {
        let body = "- [ ] [#a1b2] original one\n- [ ] [#c3d4] original two\n";

        let new_body = op_edit_many(
            body,
            &[
                ("a1b2".to_string(), "updated one".to_string()),
                (
                    "c3d4".to_string(),
                    "updated two\n  - retained detail".to_string(),
                ),
            ],
        )
        .unwrap();

        assert!(new_body.contains("- [ ] [#a1b2] updated one"));
        assert!(new_body.contains("- [ ] [#c3d4] updated two\n  - retained detail"));
        assert!(!new_body.contains("original one"));
        assert!(!new_body.contains("original two"));
    }

    #[test]
    fn op_edit_multiline_replaces_existing_continuation() {
        let body = concat!(
            "- [ ] [#tmuxcrash] parent task\n",
            "  - [ ] [#tmuxcrash-old1] stale child\n",
            "  - [ ] [#tmuxcrash-old2] stale child two\n",
            "- [ ] [#keep1] sibling task\n"
        );
        let new_body = op_edit(
            body,
            "tmuxcrash",
            "parent task revised\n  - fresh child\n  - fresh child two",
        )
        .unwrap();
        assert!(new_body.contains("[#tmuxcrash] parent task revised"));
        assert!(new_body.contains("  - fresh child\n"));
        assert!(new_body.contains("  - fresh child two"));
        assert!(!new_body.contains("stale child"));
        assert!(!new_body.contains("stale child two"));
        assert!(new_body.contains("  - fresh child two\n- [ ] [#keep1] sibling task"));
    }

    #[test]
    fn op_edit_rejects_unindented_multiline_follow_up() {
        let body = "- [ ] [#a1b2] original\n";
        let err = op_edit(body, "a1b2", "updated\nsecond parent").unwrap_err();
        assert!(
            format!("{}", err)
                .contains("multiline text may only contain indented continuation lines"),
            "got: {err}"
        );
    }

    #[test]
    fn op_clear_empties_items() {
        let body = "- [ ] [#a1b2] one\n- [ ] [#c3d4] two\n";
        let new_body = op_clear(body).unwrap();
        assert!(!new_body.contains("[#"));
    }

    #[test]
    fn op_clear_preserves_headers_and_spacing() {
        let body = concat!(
            "### Active\n",
            "- [ ] [#a1b2] one\n",
            "\n",
            "### Later\n",
            "- [ ] [#c3d4] two\n"
        );
        let new_body = op_clear(body).unwrap();
        assert_eq!(new_body, "### Active\n\n### Later\n");
    }

    #[test]
    fn op_clear_discards_orphaned_flush_left_spill_and_fenced_cruft() {
        let body = concat!(
            "6local-splice-batch 3 splices 34346->34137 chars, then 00:40:03 exact inverse back to 25509a1e\n",
            "```text\n",
            "captured command output\n",
            "```\n",
            "\n",
            "### Operator notes\n",
            "- [ ] [#c3d4] tracked item\n",
        );

        let new_body = op_clear(body).unwrap();

        assert_eq!(new_body, "\n### Operator notes\n");
    }

    #[test]
    fn op_reorder_reorders_by_id() {
        let body = "- [ ] [#a1b2] first\n- [ ] [#c3d4] second\n- [ ] [#e5f6] third\n";
        let new_body = op_reorder(body, &["e5f6".to_string(), "a1b2".to_string()]).unwrap();
        let (_, items, _) = parse_items(&new_body);
        assert_eq!(items[0].id, "e5f6");
        assert_eq!(items[1].id, "a1b2");
        assert_eq!(items[2].id, "c3d4");
    }

    #[test]
    fn op_reorder_keeps_headers_in_place() {
        let body = concat!(
            "### Active\n",
            "- [ ] [#a1b2] first\n",
            "### Later\n",
            "- [ ] [#c3d4] second\n",
            "- [ ] [#e5f6] third\n"
        );
        let new_body = op_reorder(body, &["e5f6".to_string(), "a1b2".to_string()]).unwrap();
        let lines: Vec<&str> = new_body.lines().collect();
        assert_eq!(lines[0], "### Active");
        assert!(lines[1].contains("[#e5f6] third"), "got: {}", new_body);
        assert_eq!(lines[2], "### Later");
        assert!(lines[3].contains("[#a1b2] first"), "got: {}", new_body);
        assert!(lines[4].contains("[#c3d4] second"), "got: {}", new_body);
    }

    #[test]
    fn op_reorder_moves_nested_subtasks_with_parent_item() {
        let body = concat!(
            "- [ ] [#a1b2] first\n",
            "  - child a\n",
            "- [ ] [#c3d4] second\n",
            "  - child b\n"
        );
        let new_body = op_reorder(body, &["c3d4".to_string()]).unwrap();
        assert_eq!(
            new_body,
            concat!(
                "- [ ] [#c3d4] second\n",
                "  - child b\n",
                "- [ ] [#a1b2] first\n",
                "  - child a\n"
            )
        );
    }

    #[test]
    fn op_reorder_renumbers_ordered_lists() {
        let body = "1. [ ] [#a1b2] first\n2. [ ] [#c3d4] second\n3. [ ] [#e5f6] third\n";
        let new_body = op_reorder(body, &["e5f6".to_string(), "a1b2".to_string()]).unwrap();
        let lines: Vec<&str> = new_body.lines().collect();
        assert_eq!(lines[0], "1. [ ] [#e5f6] third");
        assert_eq!(lines[1], "2. [ ] [#a1b2] first");
        assert_eq!(lines[2], "3. [ ] [#c3d4] second");
    }

    #[test]
    fn op_reorder_unknown_id_errors() {
        let body = "- [ ] [#a1b2] one\n";
        assert!(op_reorder(body, &["zzzz".to_string()]).is_err());
    }

    // ---- Phase 2: state matrix + gate/ungate ----

    #[test]
    fn validate_transition_full_matrix() {
        use PendingOp::*;
        use PendingState::*;
        use TransitionResult::*;

        // Open
        assert_eq!(validate_transition(Open, Gate).unwrap(), Transition(Gated));
        assert!(validate_transition(Open, Ungate).is_err());
        assert_eq!(
            validate_transition(Open, MarkDone).unwrap(),
            Transition(Done)
        );

        // Gated
        assert_eq!(validate_transition(Gated, Gate).unwrap(), NoOp);
        assert_eq!(
            validate_transition(Gated, Ungate).unwrap(),
            Transition(Open)
        );
        assert_eq!(
            validate_transition(Gated, MarkDone).unwrap(),
            Transition(Done)
        );

        // Done
        assert!(validate_transition(Done, Gate).is_err());
        assert!(validate_transition(Done, Ungate).is_err());
        assert_eq!(validate_transition(Done, MarkDone).unwrap(), NoOp);
    }

    #[test]
    fn op_gate_open_to_gated() {
        let body = "- [ ] [#a1b2] task\n";
        let new_body = op_gate(body, "a1b2").unwrap();
        assert!(new_body.contains("- [/] [#a1b2]"));
    }

    #[test]
    fn op_gate_gated_is_noop() {
        let body = "- [/] [#a1b2] task\n";
        let new_body = op_gate(body, "a1b2").unwrap();
        // No-op: body unchanged byte-for-byte.
        assert_eq!(new_body, body);
    }

    #[test]
    fn op_gate_done_errors() {
        let body = "- [x] [#a1b2] task\n";
        let err = op_gate(body, "a1b2").unwrap_err();
        let msg = format!("{}", err);
        assert!(msg.contains("cannot gate Done item"), "got: {}", msg);
    }

    #[test]
    fn op_gate_unknown_id_errors() {
        let body = "- [ ] [#a1b2] task\n";
        assert!(op_gate(body, "zzzz").is_err());
    }

    #[test]
    fn op_ungate_gated_to_open() {
        let body = "- [/] [#a1b2] task\n";
        let new_body = op_ungate(body, "a1b2").unwrap();
        assert!(new_body.contains("- [ ] [#a1b2]"));
    }

    #[test]
    fn op_ungate_open_errors() {
        let body = "- [ ] [#a1b2] task\n";
        let err = op_ungate(body, "a1b2").unwrap_err();
        let msg = format!("{}", err);
        assert!(msg.contains("cannot ungate Open"), "got: {}", msg);
    }

    #[test]
    fn op_ungate_done_errors() {
        let body = "- [x] [#a1b2] task\n";
        let err = op_ungate(body, "a1b2").unwrap_err();
        let msg = format!("{}", err);
        assert!(msg.contains("cannot ungate Done"), "got: {}", msg);
    }

    #[test]
    fn op_ungate_unknown_id_errors() {
        let body = "- [/] [#a1b2] task\n";
        assert!(op_ungate(body, "zzzz").is_err());
    }

    #[test]
    fn op_gate_preserves_other_items_and_text() {
        let body = "- [ ] [#a1b2] one\n- [ ] [#c3d4] two — gate: v0.32.6\n- [x] [#e5f6] three\n";
        let new_body = op_gate(body, "c3d4").unwrap();
        let (_, items, _) = parse_items(&new_body);
        assert_eq!(items[0].state, PendingState::Open);
        assert_eq!(items[1].state, PendingState::Gated);
        assert_eq!(items[1].text, "two — gate: v0.32.6");
        assert_eq!(items[2].state, PendingState::Done);
    }

    #[test]
    fn generate_hash_n_width4_deterministic_and_short() {
        let h = generate_hash_n("text", "doc", 0, 4);
        assert_eq!(h.len(), 4);
        assert_eq!(h, generate_hash_n("text", "doc", 0, 4));
        assert_ne!(h, generate_hash_n("text", "doc", 1, 4));
    }

    #[test]
    fn generate_hash_n_width4_matches_pre_extension_formula() {
        // Width-4 output must be bit-identical to the pre-#14z4 formula so
        // existing docs don't churn their IDs on re-backfill.
        let cases = [
            ("text", "doc", 0u64, "he5f"),
            ("refactor preflight", "abc123", 7, "wkvb"),
            ("", "", 42, "ywpk"),
            ("long text with spaces", "doc_id_long", 99, "mpy2"),
        ];
        for (t, d, c, expected) in cases {
            assert_eq!(generate_hash_n(t, d, c, 4), expected);
        }
    }

    #[test]
    fn generate_hash_n_widths_have_correct_length() {
        for w in 4..=8 {
            let h = generate_hash_n("text", "doc", 0, w);
            assert_eq!(h.len(), w, "width {} produced len {}", w, h.len());
        }
        // Out-of-range widths clamp to [4, 8].
        assert_eq!(generate_hash_n("x", "y", 0, 1).len(), 4);
        assert_eq!(generate_hash_n("x", "y", 0, 20).len(), 8);
    }

    #[test]
    fn generate_hash_n_wider_extends_shorter() {
        // A wider hash must start with the shorter hash as a prefix so
        // visible widening is explainable to humans.
        let h4 = generate_hash_n("text", "doc", 0, 4);
        let h5 = generate_hash_n("text", "doc", 0, 5);
        let h8 = generate_hash_n("text", "doc", 0, 8);
        assert!(h5.starts_with(&h4), "h5={} h4={}", h5, h4);
        assert!(h8.starts_with(&h4), "h8={} h4={}", h8, h4);
        assert!(h8.starts_with(&h5), "h8={} h5={}", h8, h5);
    }

    #[test]
    fn assign_unique_hash_extends_on_collision() {
        // Pre-populate `taken` with the width-4 hash of "item". The next
        // assignment for the same text must either reuse the width-4 slot
        // with a different counter OR widen. Either way the result must
        // differ from the pre-populated value and be valid.
        let h4 = generate_hash_n("item", "doc", 0, 4);
        let mut taken = HashSet::new();
        taken.insert(h4.clone());
        let id = assign_unique_hash("item", "doc", &taken);
        assert_ne!(id, h4);
        assert!((4..=8).contains(&id.len()));
    }

    #[test]
    fn assign_unique_hash_widens_when_counter_exhausted_at_width4() {
        // Pre-populate `taken` with EVERY width-4 hash the retry loop would
        // try at counters 0..=3. Assignment must widen to 5 chars.
        let mut taken = HashSet::new();
        for c in 0..=3u64 {
            taken.insert(generate_hash_n("x", "d", c, 4));
        }
        let id = assign_unique_hash("x", "d", &taken);
        assert!(!taken.contains(&id));
        // Either width-4 (an untried counter) or width-5+. Accept both —
        // the important invariant is uniqueness, not forced widening.
        assert!((4..=8).contains(&id.len()));
    }

    #[test]
    fn backfill_assigns_collision_free_ids_under_pressure() {
        // Stress test: backfill 50 items. All must get unique 4..=8-char ids.
        let mut body = String::new();
        for i in 0..50 {
            body.push_str(&format!("- item {}\n", i));
        }
        let (out, changed) = backfill(&body, "doc", &HashSet::new());
        assert!(changed);
        let (_, items, _) = parse_items(&out);
        assert_eq!(items.len(), 50);
        let ids: HashSet<String> = items.iter().map(|i| i.id.clone()).collect();
        assert_eq!(ids.len(), 50, "ids must be unique");
        for id in &ids {
            assert!(
                (4..=8).contains(&id.len()),
                "id {} has width {}",
                id,
                id.len()
            );
        }
    }

    // ---- Typed gates ----

    #[test]
    fn parse_typed_gate_release() {
        let body = "- [/release] [#a1b2] Release v0.32.4\n";
        let (_, items, _) = parse_items(body);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].state, PendingState::Gated);
        assert_eq!(items[0].gate_type, Some("release".to_string()));
        assert_eq!(items[0].text, "Release v0.32.4");
    }

    #[test]
    fn parse_typed_gate_deploy() {
        let body = "- [/deploy] [#c3d4] Push CDN config\n";
        let (_, items, _) = parse_items(body);
        assert_eq!(items[0].state, PendingState::Gated);
        assert_eq!(items[0].gate_type, Some("deploy".to_string()));
    }

    #[test]
    fn parse_untyped_gate_has_no_gate_type() {
        let body = "- [/] [#a1b2] waiting\n";
        let (_, items, _) = parse_items(body);
        assert_eq!(items[0].state, PendingState::Gated);
        assert_eq!(items[0].gate_type, None);
    }

    #[test]
    fn parse_open_has_no_gate_type() {
        let body = "- [ ] [#a1b2] task\n";
        let (_, items, _) = parse_items(body);
        assert_eq!(items[0].gate_type, None);
    }

    #[test]
    fn render_typed_gate() {
        let item = PendingItem {
            marker: PendingListMarker::Bullet,
            id: "a1b2".to_string(),
            state: PendingState::Gated,
            gate_type: Some("release".to_string()),
            text: "Release v0.32.4".to_string(),
            continuation: String::new(),
        };
        assert_eq!(item.render(), "- [/release] [#a1b2] Release v0.32.4");
    }

    #[test]
    fn render_roundtrip_typed_gate() {
        let body = "- [/release] [#a1b2] Release v0.32.4\n- [/deploy] [#c3d4] Push\n- [/] [#e5f6] Generic\n";
        let (p, items, post) = parse_items(body);
        let out = render_items(&p, &items, &post);
        assert_eq!(out, body);
    }

    #[test]
    fn op_resolve_gate_flips_matching() {
        let body = "- [/release] [#a1b2] Release v0.32.4\n- [/deploy] [#c3d4] Deploy\n- [/] [#e5f6] Generic gate\n";
        let (new_body, resolved) = op_resolve_gate(body, "release");
        assert_eq!(resolved, vec!["a1b2"]);
        let (_, items, _) = parse_items(&new_body);
        assert_eq!(items[0].state, PendingState::Done); // was [/release]
        assert_eq!(items[0].gate_type, None); // cleared
        assert_eq!(items[1].state, PendingState::Gated); // [/deploy] untouched
        assert_eq!(items[1].gate_type, Some("deploy".to_string()));
        assert_eq!(items[2].state, PendingState::Gated); // [/] untouched
        assert_eq!(items[2].gate_type, None);
    }

    #[test]
    fn op_resolve_gate_no_match() {
        let body = "- [/release] [#a1b2] Release\n- [/] [#c3d4] Generic\n";
        let (new_body, resolved) = op_resolve_gate(body, "deploy");
        assert!(resolved.is_empty());
        assert_eq!(new_body, body);
    }

    #[test]
    fn op_resolve_gate_ignores_untyped() {
        let body = "- [/] [#a1b2] Generic gate\n";
        let (_, resolved) = op_resolve_gate(body, "release");
        assert!(resolved.is_empty());
    }

    #[test]
    fn op_resolve_gate_multiple_same_type() {
        let body = "- [/release] [#a1b2] First\n- [/release] [#c3d4] Second\n";
        let (_, resolved) = op_resolve_gate(body, "release");
        assert_eq!(resolved, vec!["a1b2", "c3d4"]);
    }

    #[test]
    fn op_set_gate_type_on_gated() {
        let body = "- [/] [#a1b2] Release v0.32.4\n";
        let new_body = op_set_gate_type(body, "a1b2", "release").unwrap();
        assert!(new_body.contains("[/release]"));
        let (_, items, _) = parse_items(&new_body);
        assert_eq!(items[0].gate_type, Some("release".to_string()));
    }

    #[test]
    fn op_set_gate_type_errors_on_open() {
        let body = "- [ ] [#a1b2] task\n";
        assert!(op_set_gate_type(body, "a1b2", "release").is_err());
    }

    #[test]
    fn op_set_gate_verify_round_trips_predicate() {
        let body = "- [/] [#saev] early receipt live verify\n";
        let new_body = op_set_gate_verify(
            body,
            "saev",
            "verify=ops_log:early_receipt_accepted;disproof=false receipt-timeout",
            1749526200,
        )
        .unwrap();
        let (_, items, _) = parse_items(&new_body);
        // Still gated, untyped checkbox preserved.
        assert_eq!(items[0].state, PendingState::Gated);
        assert_eq!(items[0].gate_type, None);
        let pred = crate::gate_verify::parse_gate_predicate(&items[0].text).unwrap();
        assert_eq!(pred.verify.as_deref(), Some("early_receipt_accepted"));
        assert_eq!(pred.disproof.as_deref(), Some("false receipt-timeout"));
        assert_eq!(pred.set_at, Some(1749526200));
    }

    #[test]
    fn op_set_gate_verify_errors_on_open() {
        let body = "- [ ] [#a1b2] task\n";
        assert!(op_set_gate_verify(body, "a1b2", "verify=ops_log:m", 1).is_err());
    }

    #[test]
    fn op_set_gate_verify_errors_on_empty_spec() {
        let body = "- [/] [#a1b2] task\n";
        assert!(op_set_gate_verify(body, "a1b2", "noop=1", 1).is_err());
    }

    #[test]
    fn op_set_gate_type_errors_on_done() {
        let body = "- [x] [#a1b2] task\n";
        assert!(op_set_gate_type(body, "a1b2", "release").is_err());
    }

    #[test]
    fn op_set_gate_type_replaces_existing() {
        let body = "- [/release] [#a1b2] task\n";
        let new_body = op_set_gate_type(body, "a1b2", "deploy").unwrap();
        assert!(new_body.contains("[/deploy]"));
        assert!(!new_body.contains("[/release]"));
    }

    #[test]
    fn parse_typed_gate_case_insensitive() {
        let body = "- [/Release] [#a1b2] task\n";
        let (_, items, _) = parse_items(body);
        assert_eq!(items[0].gate_type, Some("release".to_string()));
    }

    #[test]
    fn parse_typed_gate_with_hyphens_underscores() {
        let body =
            "- [/code-review] [#a1b2] Review PR\n- [/pre_release] [#c3d4] Pre-release check\n";
        let (_, items, _) = parse_items(body);
        assert_eq!(items[0].gate_type, Some("code-review".to_string()));
        assert_eq!(items[1].gate_type, Some("pre_release".to_string()));
    }

    #[test]
    fn detect_shadow_open_items_classifies_duplicate_and_shadow_only_ids() {
        let doc = concat!(
            "## Pending / Not Built\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#live1] Keep in backlog\n",
            "- [/] [#gate1] Gated live item\n",
            "<!-- /agent:backlog -->\n\n",
            "<!-- parked copy\n",
            "- [ ] [#live1] Keep in backlog\n",
            "- [ ] [#lost1] Drifted out of backlog\n",
            "- [x] [#done1] Already done\n",
            "-->\n"
        );

        let report = detect_shadow_open_items(doc).unwrap();
        assert_eq!(
            report
                .duplicated_in_live_backlog
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            vec!["live1"]
        );
        assert_eq!(
            report
                .shadow_only
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            vec!["lost1"]
        );
    }

    #[test]
    fn detect_shadow_open_items_ignores_agent_queue_id_heads() {
        // #qheadsync orphan-shadow: a reaped id's lingering queue head (`[#id]: note`
        // form) or any #mirrorall-mirrored `do [#id]` head must NOT be classified as
        // a shadow "open backlog item outside the live backlog" — the queue is a
        // legitimate component, not stray prose. A genuine shadow item in a commented
        // section is still caught.
        let doc = concat!(
            "<!-- agent:backlog -->\n",
            "- [ ] [#live1] Keep in backlog\n",
            "<!-- /agent:backlog -->\n\n",
            "<!-- agent:queue -->\n",
            "- do [#live1]\n",
            "- [#reaped1]: 0.2.170 installed\n",
            "- do [#reaped2]\n",
            "<!-- /agent:queue -->\n\n",
            "<!-- parked copy\n",
            "- [ ] [#lost1] Drifted out of backlog\n",
            "-->\n",
        );

        let report = detect_shadow_open_items(doc).unwrap();
        // No queue head — reaped or mirrored — is flagged.
        assert!(
            report
                .shadow_only
                .iter()
                .all(|item| item.id != "reaped1" && item.id != "reaped2"),
            "reaped/mirrored queue id heads must not be shadow_only: {:?}",
            report.shadow_only
        );
        assert!(
            report.duplicated_in_live_backlog.is_empty(),
            "queue is excluded from the scan, so the mirrored do [#live1] head is not a duplicate: {:?}",
            report.duplicated_in_live_backlog
        );
        // The genuine commented-out shadow item is still caught.
        assert_eq!(
            report
                .shadow_only
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            vec!["lost1"]
        );
    }

    /// The `tasks/sdk.md` shape that wedged a live session: ~21 open
    /// `agent:todo` items carrying their own `[#id]` (the `--todo-add` form),
    /// queue lines citing two of them, plus one genuinely orphaned backlog row
    /// parked in a comment.
    fn todo_ids_document(with_orphan: bool) -> String {
        let mut doc = String::from(concat!(
            "<!-- agent:exchange -->\n### Re: prior\n\nDone.\n<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue go -->\n",
            "- [#tdsdkdevrename]: rename to sdk-dev\n",
            "- [#tdue427go]: go ahead\n",
            "<!-- /agent:queue -->\n\n",
            "## Todo\n\n<!-- agent:todo -->\n",
            "- [ ] [#tdsdkdevrename] Rename the repo to sdk-dev\n",
            "- [ ] [#tdue427go] Approve the go-ahead\n",
            "- [x] [#tddone1] Already finished operator action\n",
            "- [ ] Legacy todo without an id\n",
        ));
        for n in 0..19 {
            doc.push_str(&format!("- [ ] [#tditem{n}] Operator action {n}\n"));
        }
        doc.push_str(concat!(
            "<!-- /agent:todo -->\n\n",
            "## Backlog\n\n<!-- agent:backlog priority queue -->\n",
            "- [ ] [#live1] Real backlog work\n",
            "<!-- /agent:backlog -->\n\n",
            "<!-- agent:review -->\n<!-- /agent:review -->\n",
        ));
        if with_orphan {
            doc.push_str("\n<!-- parked copy\n- [ ] [#lost1] Drifted out of backlog\n-->\n");
        }
        doc
    }

    #[test]
    fn detect_shadow_open_items_ignores_agent_todo_own_ids() {
        let doc = todo_ids_document(false);
        let report = detect_shadow_open_items(&doc).unwrap();
        assert!(
            report.shadow_only.is_empty(),
            "open agent:todo [#id] items are tracked, not shadow backlog: {:?}",
            report.shadow_only
        );
        assert!(
            report.duplicated_in_live_backlog.is_empty(),
            "{:?}",
            report.duplicated_in_live_backlog
        );
    }

    #[test]
    fn detect_shadow_open_items_still_refuses_orphan_beside_todo_ids() {
        let doc = todo_ids_document(true);
        let report = detect_shadow_open_items(&doc).unwrap();
        assert_eq!(
            report
                .shadow_only
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            vec!["lost1"],
            "only the genuinely orphaned backlog row is shadow_only"
        );
    }

    #[test]
    fn dropped_from_history_counts_a_backlog_row_moved_into_agent_todo() {
        // Moving an open backlog row into the operator checklist keeps its id
        // in the project: the historical-loss guard must not call it dropped.
        let baseline = concat!(
            "<!-- agent:backlog -->\n- [ ] [#moved1] Needs the operator\n<!-- /agent:backlog -->\n\n",
            "<!-- agent:todo -->\n<!-- /agent:todo -->\n",
        );
        let current = concat!(
            "<!-- agent:backlog -->\n<!-- /agent:backlog -->\n\n",
            "<!-- agent:todo -->\n- [ ] [#moved1] Needs the operator\n<!-- /agent:todo -->\n",
        );
        let report = detect_dropped_from_history_with_extra_current_ids(
            current,
            baseline,
            &HashSet::new(),
            &HashSet::new(),
        )
        .unwrap();
        assert!(report.dropped.is_empty(), "{:?}", report.dropped);
    }

    #[test]
    fn detect_shadow_open_items_ignores_indented_nested_ids() {
        let doc = concat!(
            "<!-- agent:backlog -->\n",
            "- [ ] [#live1] Parent task\n",
            "  - [ ] [#nested1] Nested checklist item\n",
            "<!-- /agent:backlog -->\n"
        );

        let report = detect_shadow_open_items(doc).unwrap();
        assert!(report.duplicated_in_live_backlog.is_empty());
        assert!(report.shadow_only.is_empty());
    }

    #[test]
    fn extract_items_by_id_preserves_nested_subtasks() {
        let body = concat!(
            "### Active\n",
            "- [ ] [#move1] Parent task\n",
            "  - child dependency\n",
            "- [ ] [#keep1] Keep task\n"
        );
        let (remaining, moved, matched) =
            extract_items_by_id(body, &["move1".to_string()]).unwrap();
        assert_eq!(matched, vec!["move1".to_string()]);
        assert!(remaining.contains("### Active\n"));
        assert!(!remaining.contains("[#move1]"));
        assert!(remaining.contains("[#keep1] Keep task"));
        assert_eq!(
            moved,
            concat!("- [ ] [#move1] Parent task\n", "  - child dependency\n")
        );
    }

    #[test]
    fn extract_items_by_id_preserves_ordered_list_style() {
        let body = concat!(
            "1. [ ] [#move1] Parent task\n",
            "2. [ ] [#keep1] Keep task\n",
            "3. [ ] [#keep2] Keep task two\n"
        );
        let (remaining, moved, matched) =
            extract_items_by_id(body, &["move1".to_string()]).unwrap();
        assert_eq!(matched, vec!["move1".to_string()]);
        assert_eq!(moved, "1. [ ] [#move1] Parent task\n");
        assert_eq!(
            remaining,
            concat!(
                "1. [ ] [#keep1] Keep task\n",
                "2. [ ] [#keep2] Keep task two\n"
            )
        );
    }

    #[test]
    fn detect_shadow_open_items_ignores_icebox_and_code_blocks() {
        let doc = concat!(
            "## Pending / Not Built\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#live1] Keep in backlog\n",
            "<!-- /agent:backlog -->\n\n",
            "<!-- agent:icebox -->\n",
            "- [ ] [#cold1] Intentionally parked\n",
            "<!-- /agent:icebox -->\n\n",
            "```md\n",
            "- [ ] [#code1] Example only\n",
            "```\n"
        );

        let report = detect_shadow_open_items(doc).unwrap();
        assert!(report.duplicated_in_live_backlog.is_empty());
        assert!(report.shadow_only.is_empty());
    }

    #[test]
    fn detect_shadow_open_items_ignores_exchange_transcript_items() {
        let doc = concat!(
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ What are #next-steps to implement the planned ipc features?\n\n",
            "### Re: What are #next-steps to implement the planned ipc features?\n\n",
            "1. [#ipc1] finalize the lazily-serde contract so message shapes are stable.\n\n",
            "### Session Summary\n\n",
            "*Compacted.*\n\n",
            "Icebox:\n",
            "- [ ] [#cold1] Intentionally parked\n",
            "- [ ] [#cold2] Still parked\n\n",
            "❯ #code-review\n",
            "<!-- agent:boundary:test -->\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:backlog -->\n",
            "<!-- /agent:backlog -->\n\n",
            "<!-- agent:icebox -->\n",
            "- [ ] [#ipc2] Live backlog item\n",
            "- [ ] [#cold1] Intentionally parked\n",
            "- [ ] [#cold2] Still parked\n",
            "<!-- /agent:icebox -->\n"
        );

        let report = detect_shadow_open_items(doc).unwrap();
        assert!(report.duplicated_in_live_backlog.is_empty());
        assert!(report.shadow_only.is_empty());
    }

    /// GH #275: `agent:todo` rows have the open-backlog-row shape
    /// `- [ ] [#id] <action>` but their `[#id]` is the todo item's own id. They
    /// must never count as shadow backlog items, with or without an inline code
    /// span on the row, while a genuine stray row is still caught.
    #[test]
    fn detect_shadow_open_items_ignores_agent_todo_rows() {
        let doc = concat!(
            "<!-- agent:backlog -->\n",
            "- [ ] [#live1] Keep in backlog\n",
            "<!-- /agent:backlog -->\n\n",
            "## Todo\n\n",
            "<!-- agent:todo -->\n",
            "- [ ] [#952f] Approve or decline the draft reply\n",
            "- [ ] [#s26h] Verify [#live1] in a live pane\n",
            "- [ ] [#nw30] Approve the `## Needs a rebase` section\n",
            "- [x] [#k9wf] Already done by the operator\n",
            "- [ ] Operator-authored item without an own id\n",
            "<!-- /agent:todo -->\n\n",
            "<!-- parked copy\n",
            "- [ ] [#lost1] Drifted out of backlog\n",
            "-->\n",
        );

        // Non-vacuity: each todo row parses as an open tracked-work row, so only
        // the component exclusion keeps it out of the report.
        for row in [
            "- [ ] [#952f] Approve or decline the draft reply",
            "- [ ] [#s26h] Verify [#live1] in a live pane",
        ] {
            let item = parse_item_line(row).expect("todo row has the backlog-row shape");
            assert!(!item.is_done(), "{row}");
        }

        let report = detect_shadow_open_items(doc).unwrap();
        assert!(
            report.duplicated_in_live_backlog.is_empty(),
            "{:?}",
            report.duplicated_in_live_backlog
        );
        assert_eq!(
            report
                .shadow_only
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            vec!["lost1"],
            "only the genuine stray row is a shadow item"
        );
    }

    /// The same backtick-free rows OUTSIDE `agent:todo` are still shadow items:
    /// the exclusion is the component, not the row text.
    #[test]
    fn detect_shadow_open_items_flags_todo_shaped_rows_outside_todo_component() {
        let doc = concat!(
            "<!-- agent:backlog -->\n",
            "<!-- /agent:backlog -->\n\n",
            "## Todo\n\n",
            "- [ ] [#952f] Approve or decline the draft reply\n",
            "- [ ] [#s26h] Verify a live pane\n",
        );

        let report = detect_shadow_open_items(doc).unwrap();
        assert_eq!(
            report
                .shadow_only
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            vec!["952f", "s26h"]
        );
    }

    /// GH #275 reproduction: a document with no `agent:todo` gains one through
    /// `--todo-add` (seven backtick-free actions, as in the report). The shadow
    /// scan of the result is empty and the session-check guard passes.
    #[test]
    fn todo_add_result_passes_shadow_backlog_guard() {
        let mut doc = concat!(
            "<!-- agent:exchange -->\n",
            "<!-- /agent:exchange -->\n\n",
            "## Backlog\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#open1] Still open\n",
            "<!-- /agent:backlog -->\n",
        )
        .to_string();
        assert!(!doc.contains("agent:todo"));

        let id_for = |action: &str, counter: u64| {
            let mut hash = counter.wrapping_add(0xcbf2_9ce4_8422_2325);
            for byte in action.bytes() {
                hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
            }
            format!("{:04x}", hash & 0xffff)
        };
        let reserved: HashSet<String> = ["open1".to_string()].into_iter().collect();
        let actions = [
            "Approve or decline the draft reply",
            "Open the preview in MS Edge",
            "Reply to the reviewer",
            "Merge the release branch",
            "Rotate the deploy key",
            "Confirm the invoice total",
            "Schedule the follow-up call",
        ];
        let mut ids = Vec::new();
        for action in actions {
            let outcome = agent_doc_element::todo::add_todo_item_to_document(
                &doc,
                action,
                &id_for,
                &reserved,
                &agent_doc_element::todo::TodoLinkIndex::default(),
            )
            .unwrap();
            assert!(outcome.inserted, "{action}");
            ids.push(outcome.id.unwrap());
            doc = outcome.content;
        }
        assert_eq!(
            doc.matches("<!-- agent:todo priority -->").count(),
            1,
            "{doc}"
        );
        for (id, action) in ids.iter().zip(actions) {
            assert!(doc.contains(&format!("- [ ] [#{id}] {action}\n")), "{doc}");
        }

        let report = detect_shadow_open_items(&doc).unwrap();
        assert!(report.shadow_only.is_empty(), "{:?}", report.shadow_only);
        assert!(
            report.duplicated_in_live_backlog.is_empty(),
            "{:?}",
            report.duplicated_in_live_backlog
        );
        assert_eq!(
            crate::guard_policy::shadow_backlog_guard(&doc).unwrap(),
            crate::guard_policy::BacklogGuardOutcome::Pass
        );
    }

    fn shadow_only_ids(doc: &str) -> Vec<String> {
        detect_shadow_open_items(doc)
            .unwrap()
            .shadow_only
            .into_iter()
            .map(|item| item.id)
            .collect()
    }

    /// `#shadowbacklogscan`: a drifted open row whose description carries an
    /// inline code span is still a drifted open row. The scan used to skip any
    /// line overlapping inline code, so this exact shape (found during the GH
    /// 275 fix) was never caught, in a parked HTML comment or in a bare
    /// non-component section.
    #[test]
    fn detect_shadow_open_items_flags_drifted_row_with_inline_code_after_id() {
        let doc = concat!(
            "<!-- agent:backlog -->\n",
            "- [ ] [#live1] Keep `live` in backlog\n",
            "<!-- /agent:backlog -->\n\n",
            "<!-- parked copy\n",
            "- [ ] [#lost1] Fix `detect_shadow_open_items` skipping code\n",
            "- [ ] [#live1] Keep `live` in backlog\n",
            "-->\n\n",
            "## Notes\n\n",
            "- [ ] [#lost2] Handle ``a ` b`` spans and `<!-- /agent:backlog -->` prose\n",
            "- [/] [#lost3] Gated `release` follow-up\n",
        );
        let report = detect_shadow_open_items(doc).unwrap();
        assert_eq!(
            report
                .shadow_only
                .iter()
                .map(|item| (item.id.as_str(), item.line))
                .collect::<Vec<_>>(),
            vec![("lost1", 6), ("lost2", 12), ("lost3", 13)]
        );
        assert_eq!(
            report
                .duplicated_in_live_backlog
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            vec!["live1"]
        );
        assert!(matches!(
            crate::guard_policy::shadow_backlog_guard(doc).unwrap(),
            crate::guard_policy::BacklogGuardOutcome::Interrupt(message)
                if message.contains("#lost1 (line 6)")
        ));
    }

    /// An id quoted inside a backtick span, or a whole row shown inside one,
    /// is prose citing the id, not a tracked row, and stays unflagged.
    #[test]
    fn detect_shadow_open_items_ignores_ids_and_rows_inside_backtick_spans() {
        let doc = concat!(
            "<!-- agent:backlog -->\n",
            "<!-- /agent:backlog -->\n\n",
            "## Notes\n\n",
            "The drifted shape is `- [ ] [#quoted1] Fix the scan`, see `[#quoted2]`.\n",
            "- [ ] `[#quoted3]` cited in code, not a row id\n",
            "- see `[#quoted4]` for details\n",
            "- `- [ ] [#quoted5] row shown as code`\n",
            "<!-- parked\n",
            "Example: `- [ ] [#quoted6] Example row`\n",
            "-->\n",
        );
        assert!(
            shadow_only_ids(doc).is_empty(),
            "{:?}",
            shadow_only_ids(doc)
        );
    }

    /// Rows inside fenced or indented code blocks are examples even when the
    /// row also carries inline code: the block covers the row head.
    #[test]
    fn detect_shadow_open_items_ignores_code_block_rows_with_inline_code() {
        let doc = concat!(
            "<!-- agent:backlog -->\n",
            "<!-- /agent:backlog -->\n\n",
            "```md\n",
            "- [ ] [#fence1] Example with `code`\n",
            "- [ ] [#fence2] Plain example\n",
            "```\n\n",
            "~~~\n",
            "- [ ] [#tilde1] Tilde fence with `code`\n",
            "~~~\n\n",
            "Paragraph.\n\n",
            "    - [ ] [#indent1] Indented code block with `code`\n",
        );
        // Non-vacuity: the fenced rows parse as open id rows, so only the
        // code-block skip keeps them out.
        let item = parse_item_line("- [ ] [#fence1] Example with `code`").unwrap();
        assert_eq!(item.id, "fence1");
        assert!(
            shadow_only_ids(doc).is_empty(),
            "{:?}",
            shadow_only_ids(doc)
        );
    }

    /// GH #275 shapes with inline code: `agent:todo` and `agent:queue` rows
    /// stay excluded by component, while a drifted backtick row beside them is
    /// caught.
    #[test]
    fn detect_shadow_open_items_gh275_shapes_with_inline_code() {
        let doc = concat!(
            "<!-- agent:queue -->\n",
            "- do [#live1] with `--force`\n",
            "- [#reaped1]: fixed in `0.35.1`\n",
            "<!-- /agent:queue -->\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#live1] Keep in backlog\n",
            "<!-- /agent:backlog -->\n\n",
            "<!-- agent:todo -->\n",
            "- [ ] [#nw30] Approve the `## Needs a rebase` section\n",
            "- [ ] [#s26h] Run `make install` then verify [#live1]\n",
            "<!-- /agent:todo -->\n\n",
            "<!-- agent:exchange -->\n",
            "- [ ] [#xchg1] Transcript row with `code`\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- parked copy\n",
            "- [ ] [#lost1] Restore `agent:todo` exclusion\n",
            "-->\n",
        );
        assert_eq!(shadow_only_ids(doc), vec!["lost1".to_string()]);
    }

    #[test]
    fn shadow_row_head_len_ends_after_the_id_token() {
        let row = "- [ ] [#abc] Fix `code`";
        assert_eq!(&row[..shadow_row_head_len(row, "abc")], "- [ ] [#abc]");
        let gated = "- [/release] 🚧 [#AbC] text";
        assert_eq!(
            &gated[..shadow_row_head_len(gated, "abc")],
            "- [/release] 🚧 [#AbC]"
        );
        // An unlocatable token falls back to the whole line.
        assert_eq!(shadow_row_head_len("- [ ] text", "abc"), "- [ ] text".len());
    }

    #[test]
    fn detect_dropped_from_history_catches_missing_item() {
        let baseline = concat!(
            "<!-- agent:backlog -->\n",
            "- [ ] [#keep1] Still here\n",
            "- [ ] [#gone1] Was open in baseline\n",
            "- [ ] [#gone2] Also open in baseline\n",
            "<!-- /agent:backlog -->\n"
        );
        let current = concat!(
            "<!-- agent:backlog -->\n",
            "- [ ] [#keep1] Still here\n",
            "<!-- /agent:backlog -->\n"
        );
        let report = detect_dropped_from_history(current, baseline, &HashSet::new()).unwrap();
        let ids: Vec<&str> = report.dropped.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids, vec!["gone1", "gone2"]);
    }

    #[test]
    fn detect_dropped_from_history_allows_done_in_live() {
        let baseline = concat!(
            "<!-- agent:backlog -->\n",
            "- [ ] [#item1] Was open\n",
            "<!-- /agent:backlog -->\n"
        );
        let current = concat!(
            "<!-- agent:backlog -->\n",
            "- [x] [#item1] Now done\n",
            "<!-- /agent:backlog -->\n"
        );
        let report = detect_dropped_from_history(current, baseline, &HashSet::new()).unwrap();
        assert!(report.dropped.is_empty());
    }

    #[test]
    fn detect_dropped_from_history_allows_done_ids() {
        let baseline = concat!(
            "<!-- agent:backlog -->\n",
            "- [ ] [#item1] Was open\n",
            "<!-- /agent:backlog -->\n"
        );
        let current = concat!("<!-- agent:backlog -->\n", "<!-- /agent:backlog -->\n");
        let mut done = HashSet::new();
        done.insert("item1".to_string());
        let report = detect_dropped_from_history(current, baseline, &done).unwrap();
        assert!(report.dropped.is_empty());
    }

    #[test]
    fn detect_dropped_from_history_allows_completed_archive_id() {
        let baseline = concat!(
            "<!-- agent:backlog -->\n",
            "- [ ] [#item1] Was open\n",
            "<!-- /agent:backlog -->\n"
        );
        let current = concat!(
            "<!-- agent:backlog -->\n",
            "<!-- /agent:backlog -->\n\n",
            "<!-- agent:done -->\n",
            "- 2026-05-10 [#item1] Was open\n",
            "<!-- /agent:done -->\n"
        );
        let report = detect_dropped_from_history(current, baseline, &HashSet::new()).unwrap();
        assert!(report.dropped.is_empty());
    }

    #[test]
    fn detect_dropped_from_history_rejects_removed_completed_archive_alias() {
        let baseline = concat!(
            "<!-- agent:backlog -->\n",
            "- [ ] [#item1] Was open\n",
            "<!-- /agent:backlog -->\n"
        );
        let current = concat!(
            "<!-- agent:backlog -->\n",
            "<!-- /agent:backlog -->\n\n",
            "<!-- agent:pending-done -->\n",
            "- 2026-05-10 [#item1] Was open\n",
            "<!-- /agent:pending-done -->\n"
        );
        let report = detect_dropped_from_history(current, baseline, &HashSet::new()).unwrap();
        assert_eq!(report.dropped.len(), 1);
        assert_eq!(report.dropped[0].id, "item1");
    }

    #[test]
    fn detect_dropped_from_history_allows_icebox() {
        let baseline = concat!(
            "<!-- agent:backlog -->\n",
            "- [ ] [#item1] Was open\n",
            "<!-- /agent:backlog -->\n"
        );
        let current = concat!(
            "<!-- agent:backlog -->\n",
            "<!-- /agent:backlog -->\n",
            "<!-- agent:icebox -->\n",
            "- [ ] [#item1] Archived\n",
            "<!-- /agent:icebox -->\n"
        );
        let report = detect_dropped_from_history(current, baseline, &HashSet::new()).unwrap();
        assert!(report.dropped.is_empty());
    }

    #[test]
    fn detect_dropped_from_history_allows_shadow() {
        let baseline = concat!(
            "<!-- agent:backlog -->\n",
            "- [ ] [#item1] Was open\n",
            "<!-- /agent:backlog -->\n"
        );
        let current = concat!(
            "<!-- agent:backlog -->\n",
            "<!-- /agent:backlog -->\n\n",
            "<!-- parked\n",
            "- [ ] [#item1] Drifted to shadow\n",
            "-->\n"
        );
        let report = detect_dropped_from_history(current, baseline, &HashSet::new()).unwrap();
        assert!(report.dropped.is_empty());
    }

    #[test]
    fn detect_dropped_from_history_ignores_baseline_done_items() {
        let baseline = concat!(
            "<!-- agent:backlog -->\n",
            "- [x] [#done1] Already done in baseline\n",
            "- [/] [#gate1] Gated in baseline\n",
            "<!-- /agent:backlog -->\n"
        );
        let current = concat!("<!-- agent:backlog -->\n", "<!-- /agent:backlog -->\n");
        let report = detect_dropped_from_history(current, baseline, &HashSet::new()).unwrap();
        let ids: Vec<&str> = report.dropped.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids, vec!["gate1"]);
    }

    #[test]
    fn detect_dropped_from_history_no_baseline_backlog() {
        let baseline = "# Just a document\nNo backlog here.\n";
        let current = concat!(
            "<!-- agent:backlog -->\n",
            "- [ ] [#item1] New item\n",
            "<!-- /agent:backlog -->\n"
        );
        let report = detect_dropped_from_history(current, baseline, &HashSet::new()).unwrap();
        assert!(report.dropped.is_empty());
    }

    #[test]
    fn detect_dropped_from_history_ignores_code_blocks_in_current() {
        let baseline = concat!(
            "<!-- agent:backlog -->\n",
            "- [ ] [#item1] Was open\n",
            "<!-- /agent:backlog -->\n"
        );
        let current = concat!(
            "<!-- agent:backlog -->\n",
            "<!-- /agent:backlog -->\n\n",
            "```md\n",
            "- [ ] [#item1] In code block only\n",
            "```\n"
        );
        let report = detect_dropped_from_history(current, baseline, &HashSet::new()).unwrap();
        let ids: Vec<&str> = report.dropped.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids, vec!["item1"]);
    }

    #[test]
    fn remove_matching_tracked_line_uses_parent_prefix_for_exact_match() {
        let body = "1. [ ] [#one] First\n- [ ] [#two] Second\n  - child detail";

        let (updated, removed) = op_remove_matching_tracked_line(body, "[ ] [#one] First", false);

        assert!(removed);
        assert_eq!(updated, "- [ ] [#two] Second\n  - child detail");
    }

    #[test]
    fn remove_matching_tracked_line_supports_contains_match() {
        let body = "- [ ] [#one] First\n- [ ] [#two] Second";

        let (updated, removed) = op_remove_matching_tracked_line(body, "#two", true);

        assert!(removed);
        assert_eq!(updated, "- [ ] [#one] First");
    }

    /// `#backlogclosemarkeroffbyone`: the removal result is spliced back between
    /// the component's markers, so a dropped trailing newline welds the closing
    /// marker onto the last item line and the structural-target guard rejects
    /// the write. Cover the first item, the last item, and a no-match target.
    #[test]
    fn remove_matching_tracked_line_preserves_body_newline_shape() {
        let body = "\n- [ ] [#one] First\n- [ ] [#two] Second\n- [ ] [#three] Third\n";

        for target in ["one", "three"] {
            let (updated, removed) = op_remove_matching_tracked_line(body, target, false);
            assert!(removed, "expected {target} to match");
            assert!(
                updated.ends_with('\n'),
                "removing {target} dropped the trailing newline: {updated:?}"
            );
        }

        let (unchanged, removed) = op_remove_matching_tracked_line(body, "nosuchid", false);
        assert!(!removed);
        assert_eq!(unchanged, body);
    }

    #[test]
    fn remove_matching_tracked_line_matches_the_rendered_identity() {
        let body = "- [ ] [#one] First\n- [ ] [#two] Second\n";

        // The identity `backlog list` renders, bare and hash-prefixed.
        for target in [
            "two",
            "#two",
            "- [ ] [#two] Second",
            "[ ] [#two] Second",
            "Second",
        ] {
            let (updated, removed) = op_remove_matching_tracked_line(body, target, false);
            assert!(removed, "expected {target:?} to match");
            assert_eq!(updated, "- [ ] [#one] First\n", "target {target:?}");
        }
    }

    #[test]
    fn remove_matching_tracked_line_takes_continuation_lines_with_the_item() {
        let body = "- [ ] [#one] First\n  - child of first\n- [ ] [#two] Second\n";

        let (updated, removed) = op_remove_matching_tracked_line(body, "one", false);

        assert!(removed);
        assert_eq!(updated, "- [ ] [#two] Second\n");
    }

    #[test]
    fn remove_matching_tracked_line_takes_flush_left_spill_with_the_item() {
        let body = concat!(
            "- [ ] [#one] First issue:\n",
            "`quoted text from the issue`\n",
            "```\n",
            "captured command output\n",
            "```\n",
            "- [ ] [#two] Second\n",
        );

        let (updated, removed) = op_remove_matching_tracked_line(body, "one", false);

        assert!(removed);
        assert_eq!(updated, "- [ ] [#two] Second\n");
    }

    #[test]
    fn remove_matching_tracked_line_preserves_structural_postlude_after_spill() {
        let body = concat!(
            "- [ ] [#one] First issue:\n",
            "orphaned command output\n",
            "### Operator notes\n",
            "Keep this prose.\n",
            "- [ ] [#two] Second\n",
        );

        let (updated, removed) = op_remove_matching_tracked_line(body, "one", false);

        assert!(removed);
        assert_eq!(
            updated,
            "### Operator notes\nKeep this prose.\n- [ ] [#two] Second\n"
        );
    }

    #[test]
    fn printable_tracked_work_lines_trims_and_skips_blanks() {
        let body = "\n  - [ ] [#one] First  \n\n  - child detail\n";

        let lines = printable_tracked_work_lines(body);

        assert_eq!(lines, vec!["- [ ] [#one] First", "- child detail"]);
    }

    #[test]
    fn tracked_work_component_lookup_finds_requested_list() {
        let content = concat!(
            "<!-- agent:backlog -->\n",
            "- [ ] [#live1] Live\n",
            "<!-- /agent:backlog -->\n\n",
            "<!-- agent:icebox -->\n",
            "- [ ] [#cold1] Parked\n",
            "<!-- /agent:icebox -->\n"
        );

        let component =
            find_tracked_work_component_in_content(content, TrackedWorkList::Icebox).unwrap();

        assert_eq!(component.name, "icebox");
        assert!(component.content(content).contains("[#cold1]"));
    }

    #[test]
    fn open_tracked_work_component_name_ignores_done_items() {
        let content = concat!(
            "<!-- agent:backlog -->\n",
            "- [x] [#same1] Done in backlog\n",
            "<!-- /agent:backlog -->\n\n",
            "<!-- agent:icebox -->\n",
            "- [ ] [#same1] Open in icebox\n",
            "<!-- /agent:icebox -->\n"
        );

        let component = open_tracked_work_component_name_in_content(content, "same1").unwrap();

        assert_eq!(component.as_deref(), Some("icebox"));
    }

    #[test]
    fn active_identities_include_prompt_presets_and_active_tracked_items() {
        let content = concat!(
            "---\n",
            "prompt_presets:\n",
            "  '#Next-Steps': Any follow-up items?\n",
            "---\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#alpha] Active backlog item\n",
            "- [x] [#done1] Finished backlog item\n",
            "<!-- /agent:backlog -->\n\n",
            "<!-- agent:review -->\n",
            "- [/] [#review1] Active review item\n",
            "<!-- /agent:review -->\n\n",
            "<!-- agent:icebox -->\n",
            "- [ ] [#cold1] Parked item\n",
            "<!-- /agent:icebox -->\n\n",
            "<!-- agent:done -->\n",
            "- 2026-06-30 [#arch1] Archived\n",
            "<!-- /agent:done -->\n"
        );

        let sources = document_active_identities(content);

        assert_eq!(sources.get("next-steps").unwrap(), &vec!["macros"]);
        assert_eq!(sources.get("alpha").unwrap(), &vec!["agent:backlog"]);
        assert_eq!(sources.get("review1").unwrap(), &vec!["agent:review"]);
        assert_eq!(sources.get("cold1").unwrap(), &vec!["agent:icebox"]);
        assert!(!sources.contains_key("done1"), "{sources:?}");
        assert!(!sources.contains_key("arch1"), "{sources:?}");
    }

    #[test]
    fn detect_identity_collisions_flags_preset_and_tracked_item_ambiguity() {
        let content = concat!(
            "---\n",
            "prompt_presets:\n",
            "  '#next-steps': Any follow-up items?\n",
            "---\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#next-steps] Active backlog item\n",
            "<!-- /agent:backlog -->\n\n",
            "<!-- agent:review -->\n",
            "- [/] [#dup7] Active review item\n",
            "<!-- /agent:review -->\n\n",
            "<!-- agent:icebox -->\n",
            "- [ ] [#dup7] Parked item\n",
            "<!-- /agent:icebox -->\n"
        );

        let collisions = detect_identity_collisions(content);

        assert_eq!(collisions.len(), 2, "{collisions:?}");
        assert!(
            collisions
                .iter()
                .any(|collision| collision.contains("#dup7")
                    && collision.contains("agent:review + agent:icebox")),
            "{collisions:?}"
        );
        assert!(
            collisions
                .iter()
                .any(|collision| collision.contains("#next-steps")
                    && collision.contains("macros + agent:backlog")),
            "{collisions:?}"
        );
    }

    #[test]
    fn identity_collision_for_new_id_reports_existing_sources() {
        let content = concat!(
            "---\nprompt_presets:\n  '#next-steps': x\n---\n\n",
            "<!-- agent:backlog -->\n- [ ] [#alpha] active\n<!-- /agent:backlog -->\n"
        );

        assert_eq!(
            identity_collision_for_new_id(content, "next-steps"),
            Some(vec!["macros".to_string()])
        );
        assert_eq!(
            identity_collision_for_new_id(content, "#ALPHA"),
            Some(vec!["agent:backlog".to_string()])
        );
        assert_eq!(identity_collision_for_new_id(content, "fresh01"), None);
        assert_eq!(identity_collision_for_new_id(content, ""), None);
    }

    #[test]
    fn explicit_new_item_id_collision_reports_existing_active_sources() {
        let content = concat!(
            "---\nprompt_presets:\n  '#next-steps': x\n---\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#alpha] Active backlog item\n",
            "<!-- /agent:backlog -->\n"
        );

        assert_eq!(
            explicit_new_item_id_collision(content, "id=NEXT-STEPS add follow-up"),
            Some(ExplicitIdCollision {
                candidate_id: "next-steps".to_string(),
                sources: vec!["macros".to_string()],
            })
        );
        assert_eq!(
            explicit_new_item_id_collision(content, "[#ALPHA] duplicate"),
            Some(ExplicitIdCollision {
                candidate_id: "alpha".to_string(),
                sources: vec!["agent:backlog".to_string()],
            })
        );
        assert_eq!(
            explicit_new_item_id_collision(content, "mention #alpha without explicit prefix"),
            None
        );
    }

    /// `#captureresumereplaynotidempotent`: replaying a recorded add must be a
    /// no-op, and must stay narrow enough that a real collision still fails.
    #[test]
    fn an_explicit_add_is_satisfied_only_by_the_same_id_and_the_same_text() {
        let content = concat!(
            "<!-- agent:backlog -->\n",
            "- [ ] [#newwork] follow up on the wedge\n",
            "- [ ] [#multiline] capture the terminal failure\n",
            "  ```\n",
            "  /opt/bin/agent-doc start --resume -- tasks/example.md\n",
            "  ```\n",
            "- [x] [#reaped] finished long ago\n",
            "<!-- /agent:backlog -->\n"
        );

        // Same id, same text, still active — the add already happened.
        assert_eq!(
            explicit_add_already_satisfied(content, "[#newwork] follow up on the wedge"),
            Some("backlog".to_string()),
        );
        assert_eq!(
            explicit_add_already_satisfied(
                content,
                "id=multiline capture the terminal failure\n```\n/opt/bin/agent-doc start --resume -- tasks/example.md\n```"
            ),
            Some("backlog".to_string()),
        );
        // Whitespace is the only difference a replay can introduce.
        assert_eq!(
            explicit_add_already_satisfied(content, "id=newwork follow up\n  on the wedge"),
            Some("backlog".to_string()),
        );

        // Same id, DIFFERENT text: two meanings, which is what the guard is for.
        assert_eq!(
            explicit_add_already_satisfied(content, "[#newwork] something else entirely"),
            None,
        );
        // A reaped id is a real request for new work, not a satisfied add.
        assert_eq!(
            explicit_add_already_satisfied(content, "[#reaped] finished long ago"),
            None,
        );
        // No explicit id at all: the derived-id path owns this, not the guard.
        assert_eq!(
            explicit_add_already_satisfied(content, "follow up on the wedge"),
            None,
        );
        // An unrelated id is simply absent.
        assert_eq!(
            explicit_add_already_satisfied(content, "[#other] follow up on the wedge"),
            None,
        );
    }

    /// The narrow no-op must not weaken the collision guard it sits in front of.
    #[test]
    fn a_same_id_different_text_add_still_fails_the_collision_guard() {
        let content = concat!(
            "<!-- agent:backlog -->\n",
            "- [ ] [#newwork] follow up on the wedge\n",
            "<!-- /agent:backlog -->\n"
        );
        let err = ensure_new_item_explicit_id_available(content, "[#newwork] a different meaning")
            .unwrap_err();
        assert!(format!("{err:#}").contains("#preset-item-id-collision-enforce"));
    }

    #[test]
    fn ensure_new_item_explicit_id_available_rejects_ambiguous_insert() {
        let content = concat!(
            "---\nprompt_presets:\n  '#deploy': x\n---\n\n",
            "<!-- agent:icebox -->\n",
            "- [ ] [#deploy] Already active in icebox\n",
            "<!-- /agent:icebox -->\n"
        );

        let err =
            ensure_new_item_explicit_id_available(content, "id=deploy add duplicate").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("#deploy"), "{msg}");
        assert!(msg.contains("macros + agent:icebox"), "{msg}");
        assert!(msg.contains("#preset-item-id-collision-enforce"), "{msg}");
    }

    #[test]
    fn resolved_tracked_work_id_detects_done_component_and_checked_items() {
        let archive_content = concat!(
            "<!-- agent:done -->\n",
            "- 2026-06-30 [#arch1] Archived\n",
            "<!-- /agent:done -->\n"
        );
        assert!(content_has_resolved_tracked_work_id(archive_content, "ARCH1").unwrap());

        let checked_content = concat!(
            "<!-- agent:backlog -->\n",
            "- [x] [#done1] Done inline\n",
            "<!-- /agent:backlog -->\n"
        );
        assert!(content_has_resolved_tracked_work_id(checked_content, "done1").unwrap());
    }

    /// `#untilcondition`: an upstream reference in `after=` is not an id.
    /// Before, `after=https://…` read as the fake id `https` and
    /// `after=o/r#5` as `o`.
    #[test]
    fn item_after_deps_skips_upstream_references() {
        let pr = "https://github.com/o/r/pull/5";
        assert!(item_after_deps(&format!("ship after={pr}")).is_empty());
        assert!(item_after_deps("ship after=github.com/o/r/issues/7").is_empty());
        assert!(item_after_deps("ship after=o/r#5").is_empty());
        assert!(item_after_deps("ship after=https://example.com/x").is_empty());
        assert_eq!(
            item_after_deps(&format!("ship after=#a,{pr},#b after=#c")),
            vec!["a".to_string(), "b".to_string(), "c".to_string()]
        );
        // An id list stays exactly as before.
        assert_eq!(
            item_after_deps("x after=#a,#b.more after=[#c]/d"),
            vec!["a".to_string(), "b".to_string(), "c".to_string()]
        );
        assert_eq!(
            after_upstream_ref_len(&format!("{pr} next")),
            Some(pr.len())
        );
        assert_eq!(after_upstream_ref_len("o/r#5,#a"), Some(5));
        assert_eq!(after_upstream_ref_len("#a"), None);
        assert_eq!(after_upstream_ref_len("foo/bar"), None);
        assert_eq!(after_upstream_ref_len("o/r#x"), None);
    }
}
