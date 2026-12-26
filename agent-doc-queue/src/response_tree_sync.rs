//! A struck row's response tree stays short and in sync with its queue tree
//! (`#guidancescope`, `#handbackrowstructure`).
//!
//! Two things made a finished nested row's response tree mislead the
//! operator:
//!
//! - **Stale, parent-blind guidance.** A struck row's `**Guidance:**` was
//!   rendered once, when the row was struck, from the queue tree of that
//!   moment. Later the operator deleted a sibling, struck another row, or an
//!   agent placed follow-up rows, and the Guidance still named rows that were
//!   gone or closed. A finished second-level row also led with "Safe to delete
//!   this completed row" while its root item was still open, so it read as if
//!   the whole item were done.
//!   [`crate::queue_consume::completed_row_deletion_guidance`] now says first
//!   that the row is done but its root item is still open (and how many rows
//!   keep it open), and [`reconcile_tree_scoped_guidance`] re-renders every
//!   struck row's generated deletion guidance from the current tree. Preflight
//!   queue maintenance, `queue sync`, and every strike run it, so the
//!   guidance follows the tree as it changes.
//! - **Verbose hand-back copies.** A strike copied the whole worker hand-back
//!   (What changed, Verification, Notes, Next actions) under the struck row,
//!   often dozens of lines per row. The row now carries only the salient part
//!   (Summary lead, State, Guidance, the action items that live only there)
//!   and a `**Details:**` row naming the sections that stay in
//!   `agent:exchange`. [`slim_handback_response_details`] slims trees written
//!   before this rule, only when the hand-back's completion cell is still in
//!   the document and only for sections whose bytes are exactly what the
//!   strike rendered from that hand-back, so operator text is never removed.
//!
//! Both passes are idempotent and touch only binary-owned response rows of
//! struck queue rows.
//!
//! `#treefinish` replaced the long deletion sentence with one indicator
//! (`🗑️ Safe to delete this tree.` / `🔒 Keep: N open — <row>.` on a root,
//! `✅ Done.` on a nested row), and [`sync_response_trees_striking`] also
//! strikes every finished tree from the root down
//! ([`crate::finished_tree`]).

use agent_doc_document::worker_handback::SectionKind;
use agent_doc_markdown_ast::overlay::ItemSurface;

use crate::followup_moved_state::{
    FOLLOW_UP_MOVED_GUIDANCE_LEAD, FOLLOW_UP_MOVED_GUIDANCE_NOTE, moved_followup_note,
    strip_moved_followup_note,
};
use crate::queue_consume::{
    RESPONSE_STATE_COMPLETE, ROW_DONE_GUIDANCE, TREE_DELETE_GUIDANCE, TREE_KEEP_LEAD,
    completed_row_deletion_guidance,
};

/// The response-structure label of the row that points at the hand-back
/// sections left in `agent:exchange`.
pub const DETAILS_LABEL: &str = "**Details:**";

/// The longest Summary lead a slim tree carries before it is cut at a
/// sentence end.
const SUMMARY_LEAD_LIMIT: usize = 400;

/// The generated deletion-guidance openings
/// ([`completed_row_deletion_guidance`]), current (`#treefinish`) and
/// earlier wordings.
const GENERATED_GUIDANCE_OPENINGS: [&str; 10] = [
    TREE_DELETE_GUIDANCE,
    TREE_KEEP_LEAD,
    // `#treetopglyph`: the keep lead before it took the row's `🔒` glyph.
    "📌 Keep: ",
    ROW_DONE_GUIDANCE,
    "Safe to delete this completed row; ",
    "Safe to delete this row and its ",
    "Safe to delete the whole tree under ",
    "More work remains beneath this row. This item is complete, but keep this row and its ",
    "This row is complete; the item is complete and has no remaining tracked or unpublished work.",
    "This row is done, but its root item ",
];

/// The text a `**Details:**` row carries for `owner`'s hand-back; retiring
/// that hand-back's completion cell keeps the cell as a record while a queue
/// row still shows this token
/// ([`crate::queue_consume::retire_consumed_completion_feedback`]).
pub fn handback_details_token(owner: &str) -> String {
    format!(
        "`{}` hand-back in agent:exchange",
        owner.replace('`', "'").replace('—', "-")
    )
}

/// The `**Details:**` value naming the hand-back sections a slim tree leaves
/// in `agent:exchange`, and the markdown files What changed names (a created
/// plan file stays visible on the row). `None` when nothing was left out.
pub(crate) fn details_value(
    owner: &str,
    response_id: Option<&str>,
    summary_trimmed: bool,
    omitted: &[&str],
    what_changed: &str,
) -> Option<String> {
    let mut sections = Vec::new();
    if summary_trimmed {
        sections.push("The full Summary");
    }
    sections.extend_from_slice(omitted);
    if sections.is_empty() {
        return None;
    }
    let list = match sections.as_slice() {
        [one] => (*one).to_string(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
        [] => unreachable!("sections is not empty"),
    };
    let verb = if sections.len() == 1 { "is" } else { "are" };
    let mut value = format!("{list} {verb} in the {}", handback_details_token(owner));
    // `#exchangeresponseid`: name the exact exchange entry, whose heading
    // carries this tree's id.
    if let Some(response_id) = response_id {
        value.push_str(" under ");
        value.push_str(response_id);
    }
    value.push('.');
    let files = markdown_files(what_changed);
    if !files.is_empty() {
        value.push_str(" What changed names ");
        value.push_str(&files.join(", "));
        value.push('.');
    }
    Some(value)
}

/// A unique local link and code spans that name other Markdown files.
fn markdown_files(markdown: &str) -> Vec<String> {
    let linked = salient_markdown_destination(markdown);
    let mut files = linked
        .iter()
        .map(|path| markdown_artifact_link(path))
        .collect::<Vec<_>>();
    for (index, span) in markdown.split('`').enumerate() {
        let span = span.trim();
        if index % 2 == 1
            && span.ends_with(".md")
            && !span.contains(char::is_whitespace)
            && linked.as_deref() != Some(span)
            && !files
                .iter()
                .any(|have: &String| have.trim_matches('`') == span)
        {
            files.push(format!("`{span}`"));
        }
    }
    files
}

/// A unique local markdown artifact linked by the coordinator's response.
///
/// Worker hand-backs can finish before the coordinator creates the artifact
/// they planned (for example, a plan file). The later response is then the
/// first durable text that names the artifact. Keep that link in the compact
/// response tree instead of leaving the requested deliverable only in
/// `agent:exchange` (`#latersalientartifact`). Remote links are excluded: they
/// commonly cite evidence rather than the locally-created result. Ambiguous
/// responses with several local markdown links fail closed.
pub(crate) fn salient_markdown_destination(markdown: &str) -> Option<String> {
    use pulldown_cmark::{Event, Parser, Tag};

    let mut destinations = Vec::<String>::new();
    for event in Parser::new(markdown) {
        let Event::Start(Tag::Link { dest_url, .. }) = event else {
            continue;
        };
        let destination = dest_url.trim();
        let path = destination
            .split_once(['#', '?'])
            .map_or(destination, |(path, _)| path);
        if destination.is_empty()
            || destination.starts_with('#')
            || destination.contains(['\n', '\r'])
            || destination.contains("://")
            || !path.to_ascii_lowercase().ends_with(".md")
        {
            continue;
        }
        if !destinations.iter().any(|have| have == destination) {
            destinations.push(destination.to_string());
        }
    }
    match destinations.len() {
        1 => destinations.pop(),
        _ => None,
    }
}

/// Render the destination in angle brackets when Markdown's bare form would
/// treat spaces or punctuation as part of the link syntax.
pub(crate) fn markdown_artifact_link(destination: &str) -> String {
    let label = destination
        .replace('&', "&amp;")
        .replace('\\', "\\\\")
        .replace('[', "\\[")
        .replace(']', "\\]")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    let target = destination
        .replace('&', "&amp;")
        .replace('\\', "\\\\")
        .replace('<', "\\<")
        .replace('>', "\\>");
    if destination.contains(|ch: char| ch.is_whitespace() || "()<>".contains(ch)) {
        format!("[{label}](<{target}>)")
    } else {
        format!("[{label}]({target})")
    }
}

/// The lead of a hand-back Summary for a slim tree: its first paragraph,
/// with line breaks collapsed, cut after the last whole sentence that fits
/// [`SUMMARY_LEAD_LIMIT`]. A coordinator-added artifact link stays whole and
/// uses the budget before the prose. The flag says whether anything was left
/// out. With no artifact and no prose lead, the caller renders the Summary whole.
pub(crate) fn summary_lead(markdown: &str, artifact: Option<&str>) -> Option<(String, bool)> {
    let mut paragraphs = markdown
        .split("\n\n")
        .map(str::trim)
        .filter(|paragraph| !paragraph.is_empty());
    let first = paragraphs.next()?;
    let more = paragraphs.next().is_some();
    let opener = first.trim_start();
    if ["- ", "* ", "+ ", "```", "~~~", "> ", "|", "#"]
        .iter()
        .any(|lead| opener.starts_with(lead))
        || opener
            .split_once(". ")
            .is_some_and(|(digits, _)| digits.chars().all(|c| c.is_ascii_digit()))
    {
        return artifact.map(|link| (format!("{link}."), true));
    }
    // Whitespace within a line can be part of a Markdown link's destination.
    let collapsed = first.lines().map(str::trim).collect::<Vec<_>>().join(" ");
    let budget =
        SUMMARY_LEAD_LIMIT.saturating_sub(artifact.map_or(0, |link| link.chars().count() + 2));
    let (prose, trimmed) = if collapsed.chars().count() <= budget {
        (collapsed.as_str(), more)
    } else if let Some(end) = last_sentence_end_within(&collapsed, budget) {
        (&collapsed[..end], true)
    } else if artifact.is_some() {
        ("", true)
    } else {
        (collapsed.as_str(), more)
    };
    let lead = match artifact {
        Some(link) if prose.is_empty() => format!("{link}."),
        Some(link) => format!("{link}. {prose}"),
        None => prose.to_string(),
    };
    Some((lead, trimmed))
}

/// Byte offset just past the last sentence end (`.`, `?`, `!` followed by a
/// space and a capital, digit, `*` or backtick) within the first `limit`
/// characters, outside code spans.
fn last_sentence_end_within(text: &str, limit: usize) -> Option<usize> {
    let mut in_code = false;
    let mut best = None;
    let mut count = 0;
    for (at, ch) in text.char_indices() {
        count += 1;
        if count > limit {
            break;
        }
        if ch == '`' {
            in_code = !in_code;
            continue;
        }
        if in_code || !matches!(ch, '.' | '?' | '!') {
            continue;
        }
        let rest = &text[at + ch.len_utf8()..];
        let Some(after) = rest.strip_prefix(' ') else {
            continue;
        };
        if after
            .chars()
            .next()
            .is_some_and(|next| next.is_uppercase() || next.is_ascii_digit() || "*`".contains(next))
        {
            best = Some(at + ch.len_utf8());
        }
    }
    best
}

/// Whether a Guidance value is one the binary rendered as completed-row
/// deletion guidance; `Some(true)` when it carries the moved-action-items
/// note ([`crate::followup_moved_state::moved_followup_guidance`]), or the earlier lead sentence.
pub(crate) fn generated_completed_guidance(value: &str) -> Option<bool> {
    let (moved, rest) = match value.strip_prefix(FOLLOW_UP_MOVED_GUIDANCE_LEAD) {
        Some(rest) => (true, rest.trim_start()),
        None => match strip_moved_followup_note(value) {
            Some(rest) => (true, rest),
            None => (false, value),
        },
    };
    GENERATED_GUIDANCE_OPENINGS
        .iter()
        .any(|opening| rest.starts_with(opening))
        .then_some(moved)
}

/// Whether all of `value` is one current completed-row deletion guidance
/// rendering ([`completed_row_deletion_guidance`], optionally with the
/// moved-action-items note). It returns `Some(true)` when the note is there.
/// A stale tree count or row label still matches; any other text, even after
/// a generated opening, does not. A live row's Guidance is re-rendered only
/// under this rule, so operator text the operator added after it on the same
/// line stays (`#guidancescope`).
fn whole_generated_completed_guidance(value: &str) -> Option<bool> {
    let (moved, rest) = match value.strip_prefix(FOLLOW_UP_MOVED_GUIDANCE_LEAD) {
        Some(rest) => (true, rest.trim_start()),
        None => match strip_moved_followup_note(value) {
            Some(rest) => (true, rest),
            None => (false, value),
        },
    };
    let after_done = rest.strip_prefix(ROW_DONE_GUIDANCE).map(str::trim_start);
    let indicator = after_done.unwrap_or(rest);
    let whole = indicator == TREE_DELETE_GUIDANCE
        || is_tree_keep_indicator(indicator)
        || (after_done.is_some() && indicator.is_empty())
        || rest == completed_row_deletion_guidance(None);
    whole.then_some(moved)
}

/// The moved-action-items note a generated Guidance `value` ends with, as
/// written; the earlier lead sentence reads as
/// [`FOLLOW_UP_MOVED_GUIDANCE_NOTE`].
fn existing_moved_note(value: &str) -> String {
    match strip_moved_followup_note(value) {
        Some(rest) => value[rest.len()..].trim_start().to_string(),
        None => FOLLOW_UP_MOVED_GUIDANCE_NOTE.to_string(),
    }
}

/// `🔒 Keep: N open — <label>.` exactly, the label being one row label
/// (`` `text` `` or `[#id]`, see [`crate::queue_tree::RowRef::label`]).
fn is_tree_keep_indicator(text: &str) -> bool {
    let Some(rest) = text
        .strip_prefix(TREE_KEEP_LEAD)
        .or_else(|| text.strip_prefix("📌 Keep: "))
    else {
        return false;
    };
    let Some((count, label)) = rest.split_once(" open — ") else {
        return false;
    };
    if count.is_empty() || !count.bytes().all(|byte| byte.is_ascii_digit()) {
        return false;
    }
    let Some(label) = label.strip_suffix('.') else {
        return false;
    };
    if let Some(id) = label
        .strip_prefix("[#")
        .and_then(|label| label.strip_suffix(']'))
    {
        return !id.is_empty() && !id.contains([']', '[', ' ', '`']);
    }
    label
        .strip_prefix('`')
        .and_then(|label| label.strip_suffix('`'))
        .is_some_and(|text| !text.contains('`'))
}

/// One document line: its start offset, its indent, and its trimmed text.
pub(crate) struct Line<'a> {
    pub(crate) start: usize,
    pub(crate) end: usize,
    pub(crate) indent: usize,
    pub(crate) text: &'a str,
}

fn lines_from(document: &str, from: usize) -> Vec<Line<'_>> {
    line_iter(document, from).collect()
}

/// [`lines_from`], lazily: a reader that stops at the end of a row's scope
/// never splits the rest of the document (`#incrementalreconcile`).
fn line_iter(document: &str, from: usize) -> impl Iterator<Item = Line<'_>> {
    let mut cursor = from;
    document[from..].split_inclusive('\n').map(move |raw| {
        let start = cursor;
        cursor += raw.len();
        let body = raw.trim_end_matches(['\n', '\r']);
        let text = body.trim_start_matches([' ', '\t']);
        Line {
            start,
            end: cursor,
            indent: body.len() - text.len(),
            text: text.trim_end(),
        }
    })
}

/// The struck row's own `**Response [#r-…]**` child: the lines beneath it
/// and the indent of its direct children. A response under a nested row
/// belongs to that row.
pub(crate) struct OwnResponse<'a> {
    /// Every line beneath the Response row, blank lines included.
    pub(crate) block: Vec<Line<'a>>,
    pub(crate) detail_indent: usize,
    /// The tree's public response id (`[#r-…]`).
    pub(crate) id: Option<&'a str>,
}

impl OwnResponse<'_> {
    /// The byte range and text of a direct child's value (`- <label> value`).
    fn value(&self, label: &str) -> Option<(std::ops::Range<usize>, &str)> {
        let lead = format!("- {label} ");
        self.block.iter().find_map(|line| {
            if line.indent != self.detail_indent {
                return None;
            }
            let value = line.text.strip_prefix(lead.as_str())?;
            let offset = line.start + line.indent + lead.len();
            Some((offset..offset + value.len(), value))
        })
    }

    fn has_label(&self, label: &str) -> bool {
        self.block.iter().any(|line| {
            line.indent == self.detail_indent
                && line
                    .text
                    .strip_prefix("- ")
                    .is_some_and(|text| text.starts_with(label))
        })
    }
}

/// `#guidancescope`, `#queuecruft`: true when `line`, directly under a row's head
/// and before any child, is operator text that continues that row.
///
/// A struck row keeps a bullet-less line written beneath it as separate
/// residue (`#queuecruft`), so the row's item span ends at its head. A line
/// at or left of the row's own indent then ended the row's scope, and every
/// response-tree pass skipped the row: its Guidance stayed as rendered at the
/// strike, still counting the row itself as open.
///
/// Such a line is skipped when reading the row's scope, never read as part of
/// the response, and never edited: every pass rewrites only bytes inside the
/// response block beneath it, so the line survives byte for byte. Only a
/// non-blank line that is prompt content
/// ([`agent_doc_markdown_ast::overlay::queue_bare_prompt_continuation_line`]:
/// no list marker, fence, heading, component marker, directive or `[#id]`
/// lead) and that starts no queue item of its own counts. Anything else ends
/// the row's scope as before.
fn is_row_head_residue(document: &str, line: &Line<'_>, item_indent: usize) -> bool {
    if line.text.is_empty()
        || line.indent > item_indent
        || !agent_doc_markdown_ast::overlay::queue_bare_prompt_continuation_line(line.text)
    {
        return false;
    }
    !crate::derived_memo::queue_items(document).is_some_and(|items| {
        items
            .iter()
            .any(|item| line.start <= item.start_byte && item.start_byte < line.end)
    })
}

pub(crate) fn own_response(
    document: &str,
    item_start: usize,
    item_end: usize,
) -> Option<OwnResponse<'_>> {
    let line_start = document[..item_start].rfind('\n').map_or(0, |at| at + 1);
    let item_indent = document[line_start..]
        .chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .count();
    let after_item = if document[..item_end].ends_with('\n') {
        item_end
    } else {
        document[item_end..]
            .find('\n')
            .map_or(document.len(), |at| item_end + at + 1)
    };
    let mut scope = Vec::new();
    // `#guidancescope`, `#queuecruft`: operator lines directly under the head, before
    // any child, belong to the row, not to its response.
    let mut head_residue = true;
    for line in line_iter(document, after_item) {
        if head_residue && is_row_head_residue(document, &line, item_indent) {
            continue;
        }
        head_residue = false;
        if !line.text.is_empty() && line.indent <= item_indent {
            break;
        }
        scope.push(line);
    }
    let child_indent = scope
        .iter()
        .filter(|line| !line.text.is_empty())
        .map(|line| line.indent)
        .min()?;
    let response_at = scope.iter().position(|line| {
        line.indent == child_indent && line.text.starts_with("- **Response [#r-")
    })?;
    let response_indent = scope[response_at].indent;
    // The current `**Response [#r-…]**` marker or the legacy
    // `**Response [#r-…]:** summary` row.
    let id = scope[response_at]
        .text
        .strip_prefix("- **Response ")
        .and_then(|rest| rest.find(']').map(|end| &rest[..=end]))
        .filter(|id| agent_doc_markdown_ast::exchange_tree::is_compact_response_id(id));
    let mut block: Vec<Line<'_>> = scope
        .into_iter()
        .skip(response_at + 1)
        .take_while(|line| line.text.is_empty() || line.indent > response_indent)
        .collect();
    while block.last().is_some_and(|line| line.text.is_empty()) {
        block.pop();
    }
    let detail_indent = block
        .iter()
        .filter(|line| !line.text.is_empty())
        .map(|line| line.indent)
        .min()?;
    Some(OwnResponse {
        block,
        detail_indent,
        id,
    })
}

/// The struck, single-line queue items of `document`, from the shared
/// per-revision derivation ([`crate::derived_memo::queue_items`]).
fn struck_rows(document: &str) -> Vec<agent_doc_markdown_ast::overlay::Item> {
    crate::derived_memo::queue_items(document)
        .map(|items| {
            items
                .iter()
                .filter(|item| item.struck && item.surface != ItemSurface::MultilinePrompt)
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

/// Every queue row, struck or live, that is not a multiline prompt.
fn single_line_rows(document: &str) -> Vec<agent_doc_markdown_ast::overlay::Item> {
    crate::derived_memo::queue_items(document)
        .map(|items| {
            items
                .iter()
                .filter(|item| item.surface != ItemSurface::MultilinePrompt)
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

fn apply_edits(document: &str, mut edits: Vec<(std::ops::Range<usize>, String)>) -> String {
    edits.sort_by_key(|(range, _)| std::cmp::Reverse(range.start));
    let mut out = document.to_string();
    for (range, value) in edits {
        out.replace_range(range, &value);
    }
    out
}

/// Re-render the generated deletion guidance of every row whose own
/// response is complete, from the current queue tree (`#guidancescope`).
///
/// A live row counts too, unless the row itself is its tree's open work.
/// Report-complete gives a reported row the same
/// Complete response and deletion guidance a strike would
/// (`#reportedrowresponse`), and that guidance names the open rows beneath
/// it (`🔒 Keep: 1 open — <question>`). When a nested question under it is
/// struck and answered, the live parent's guidance must follow its tree, as
/// a struck parent's does (`#struckquestionprose`).
///
/// Only a Guidance value the binary rendered
/// ([`completed_row_deletion_guidance`], optionally led by the
/// moved-action-items sentence) under `**State:** Complete.` is rewritten.
/// Other states are never touched. On a live row the whole value must be one
/// rendering ([`whole_generated_completed_guidance`]), so operator text after
/// it on the same line stays. Returns the updated
/// document and how many rows changed, or `None` when every guidance already
/// matches its tree. A second pass changes nothing.
pub fn reconcile_tree_scoped_guidance(document: &str) -> Option<(String, usize)> {
    let mut tree = None;
    let mut handbacks = None;
    let line_index = crate::queue_tree::LineIndex::new(document);
    let mut edits = Vec::new();
    for node in single_line_rows(document) {
        let Some(response) = own_response(document, node.start_byte, node.end_byte) else {
            continue;
        };
        if response.value("**State:**").map(|(_, value)| value) != Some(RESPONSE_STATE_COMPLETE) {
            continue;
        }
        let Some((range, value)) = response.value("**Guidance:**") else {
            continue;
        };
        // A live row's Guidance is rewritten only when all of it is generated:
        // an operator may have typed after it on the same line.
        let generated = if node.struck {
            generated_completed_guidance(value)
        } else {
            whole_generated_completed_guidance(value)
        };
        let Some(moved) = generated else {
            continue;
        };
        let tree = tree.get_or_insert_with(|| {
            crate::queue_tree::queue_tree(document, &crate::queue_tree::QueueTreeOptions::default())
                .ok()
        });
        let Some(closure) = tree.as_ref().and_then(|tree| {
            crate::queue_tree::row_closure_at_indexed_offset(tree, &line_index, node.start_byte)
        }) else {
            continue;
        };
        // A live row that is itself the open work of its tree (an operator
        // follow-up still waiting) keeps the deletion guidance it was given:
        // the tree pass reads that row's own open state, not its Guidance.
        // `#losefollowrows`: its moved-action-items note is still re-derived. A
        // reported row is open until its closeout, and a write that dropped its
        // follow-up rows left the note naming rows that do not exist.
        let keeps_deletion_guidance = !node.struck && closure.own_open.is_some();
        if keeps_deletion_guidance && !moved {
            continue;
        }
        let guidance = if moved {
            // `#followupmovedrows`: the note names where the action items
            // are now, read from the row's hand-back, so a row deleted or
            // added since the strike is reflected. Without a hand-back in
            // the document the note already written stays.
            let note = match handbacks
                .get_or_insert_with(|| crate::queue_consume::DocumentHandbacks::new(document))
                .for_row(&node.text, node.start_byte)
                .map(|found| found.handback.action_items())
                .filter(|items| !items.is_empty())
            {
                Some(items) => {
                    match crate::followup_moved_state::action_item_placement(
                        document, &node.text, &items,
                    ) {
                        Some(placement) => moved_followup_note(Some(&placement)),
                        None => {
                            crate::followup_moved_state::FOLLOW_UP_LOST_GUIDANCE_NOTE.to_string()
                        }
                    }
                }
                None => existing_moved_note(value),
            };
            match strip_moved_followup_note(value) {
                Some(kept) if keeps_deletion_guidance => format!("{kept} {note}"),
                None if keeps_deletion_guidance => continue,
                _ => format!("{} {note}", completed_row_deletion_guidance(Some(&closure))),
            }
        } else {
            completed_row_deletion_guidance(Some(&closure))
        };
        if guidance != value {
            edits.push((range, guidance));
        }
    }
    let rows = edits.len();
    (rows > 0).then(|| (apply_edits(document, edits), rows))
}

/// `#treefinish`: every struck operator row inside a response tree says
/// what became of it.
///
/// An operator row nested in a response (an answer under an action item,
/// `~~Do the next actions.~~` under a Next actions entry, a question under
/// either) is struck when the work it asked for is done, but nothing beneath
/// it said so: no Response, no State, no Guidance. The response's tally
/// already counts it as done; the row itself read as an unexplained strike,
/// and the operator could not tell whether it, or its tree, could go.
///
/// Each such row gets one generated child, first among its children:
/// `- **Guidance:** ✅ Done.`, the nested-row indicator
/// ([`completed_row_deletion_guidance`]: `🔒 Keep: …` when an open row sits
/// beneath it, `🗑️ Safe to delete this tree.` once its whole tree is
/// finished). A row is covered already, and left alone, when it has its own
/// `**Response [#r-…]**`, `**Closed by:**` or `**State:**` child, or when a
/// struck operator row above it (below the response) is covered: that row's
/// Guidance speaks for its subtree. A row in a finished tree gets no new
/// line; the root's `🗑️ Safe to delete this tree.` covers it. Only a Guidance
/// value this pass (or the deletion guidance) rendered is re-rendered, so an
/// operator's own Guidance stays. Returns the document and how many rows
/// changed, or `None`; a second pass changes nothing.
pub fn guide_bare_struck_rows(document: &str) -> Option<(String, usize)> {
    if !document.contains("**Response [#r-") {
        return None;
    }
    let is_generated = agent_doc_markdown_ast::overlay::is_generated_response_structure_row;
    let is_struck = |item: &str| {
        let item = item.strip_prefix("### ").unwrap_or(item);
        let item = agent_doc_element_queue::strip_attempt_projection_prefix(item).trim_start();
        item.starts_with("~~") && item.len() > 4 && item[2..].contains("~~")
    };
    let lines = lines_from(document, 0);
    let line_at = |offset: usize| lines.partition_point(|line| line.end <= offset);
    let mut tree = None;
    let line_index = crate::queue_tree::LineIndex::new(document);
    let mut edits = Vec::new();
    for node in struck_rows(document) {
        let at = line_at(node.start_byte);
        let Some(row) = lines.get(at) else {
            continue;
        };
        let Some(content) = row.text.strip_prefix("- ") else {
            continue;
        };
        if is_generated(content) {
            continue;
        }
        // Its ancestors, nearest first, up to the response that holds it.
        let mut indent = row.indent;
        let mut in_response = false;
        for prior in lines[..at].iter().rev() {
            if prior.text.is_empty() || prior.indent >= indent {
                continue;
            }
            let Some(item) = prior.text.strip_prefix("- ") else {
                break;
            };
            indent = prior.indent;
            if item.starts_with("**Response [#r-") {
                in_response = true;
                break;
            }
            if !is_generated(item) && is_struck(item) {
                // A struck operator row above speaks for this one.
                break;
            }
            if indent == 0 {
                break;
            }
        }
        if !in_response {
            continue;
        }
        let mut scope_end = at + 1;
        while scope_end < lines.len()
            && (lines[scope_end].text.is_empty() || lines[scope_end].indent > row.indent)
        {
            scope_end += 1;
        }
        let children = lines[at + 1..scope_end]
            .iter()
            .filter(|line| line.text.starts_with("- "))
            .collect::<Vec<_>>();
        let child_indent = children.iter().map(|line| line.indent).min();
        let direct = children
            .iter()
            .filter(|line| Some(line.indent) == child_indent)
            .collect::<Vec<_>>();
        if direct.iter().any(|line| {
            ["- **Response [#r-", "- **Closed by:** ", "- **State:** "]
                .iter()
                .any(|lead| line.text.starts_with(lead))
        }) {
            continue;
        }
        let tree = tree.get_or_insert_with(|| {
            crate::queue_tree::queue_tree(document, &crate::queue_tree::QueueTreeOptions::default())
                .ok()
        });
        let Some(closure) = tree.as_ref().and_then(|tree| {
            crate::queue_tree::row_closure_at_indexed_offset(tree, &line_index, node.start_byte)
        }) else {
            continue;
        };
        let want = completed_row_deletion_guidance(Some(&closure));
        const LEAD: &str = "- **Guidance:** ";
        if let Some(line) = direct.iter().find(|line| line.text.starts_with(LEAD)) {
            let value = &line.text[LEAD.len()..];
            if generated_completed_guidance(value) == Some(false) && value != want {
                let start = line.start + line.indent + LEAD.len();
                edits.push((start..start + value.len(), want));
            }
            continue;
        }
        if closure.tree_closed() {
            continue;
        }
        let insert_at = match children.first() {
            Some(first) => first.start,
            None => lines[at + 1..scope_end]
                .iter()
                .rev()
                .find(|line| !line.text.is_empty())
                .map_or(row.end, |line| line.end),
        };
        let indent = " ".repeat(child_indent.unwrap_or(row.indent + 2));
        let newline = if document[..insert_at].ends_with('\n') {
            ""
        } else {
            "\n"
        };
        edits.push((
            insert_at..insert_at,
            format!("{newline}{indent}{LEAD}{want}\n"),
        ));
    }
    let rows = edits.len();
    (rows > 0).then(|| (apply_edits(document, edits), rows))
}

/// Slim the copied hand-back sections out of struck rows' response trees
/// written before the slim shape (`#handbackrowstructure`).
///
/// For a struck row whose hand-back completion cell is still in the document,
/// each What changed / Verification / Notes / Next actions section whose
/// bytes are exactly what the strike rendered from that hand-back is removed,
/// and one `**Details:**` row naming them takes the first one's place. Under
/// `**State:** Complete.`, an Action items section whose items all have their
/// own follow-up rows is removed too; those rows hold the work. A section an
/// operator edited, or one under a row with no matching cell, stays. The
/// Summary is never changed: it is the projection's response evidence. A
/// second pass changes nothing.
pub fn slim_handback_response_details(document: &str) -> Option<(String, usize)> {
    const DETAIL_KINDS: [SectionKind; 4] = [
        SectionKind::WhatChanged,
        SectionKind::Verification,
        SectionKind::Notes,
        SectionKind::NextActions,
    ];
    let mut edits = Vec::new();
    let mut rows = 0;
    let mut handbacks = None;
    for node in struck_rows(document) {
        let Some(response) = own_response(document, node.start_byte, node.end_byte) else {
            continue;
        };
        let copied = DETAIL_KINDS
            .iter()
            .chain([&SectionKind::ActionItems])
            .any(|kind| response.has_label(&format!("**{}:**", kind.heading())));
        if !copied {
            continue;
        }
        let handbacks =
            handbacks.get_or_insert_with(|| crate::queue_consume::DocumentHandbacks::new(document));
        let Some(found) = handbacks.for_row(&node.text, node.start_byte) else {
            continue;
        };
        let complete =
            response.value("**State:**").map(|(_, value)| value) == Some(RESPONSE_STATE_COMPLETE);
        let action_items = found.handback.action_items();
        let placement = complete
            .then(|| {
                crate::followup_moved_state::action_item_placement(
                    document,
                    &node.text,
                    &action_items,
                )
            })
            .flatten();
        let action_items_moved = placement.is_some();
        let indent = " ".repeat(response.detail_indent);
        let mut removed = Vec::new();
        let mut omitted = Vec::new();
        let mut what_changed = String::new();
        // `#selfcontainedresponse`: the removed What changed / Verification
        // still name the work on the row.
        let mut work_sources = vec![crate::queue_consume::handback_section_markdown(
            &found.handback,
            SectionKind::Summary,
        )];
        for kind in DETAIL_KINDS
            .iter()
            .copied()
            .chain(action_items_moved.then_some(SectionKind::ActionItems))
        {
            let markdown = crate::queue_consume::handback_section_markdown(&found.handback, kind);
            if markdown.is_empty() {
                continue;
            }
            let Some(range) =
                crate::queue_consume::handback_section_renders(&indent, kind, &markdown)
                    .iter()
                    .find_map(|expected| exact_section(&response, kind, expected))
            else {
                continue;
            };
            if kind != SectionKind::ActionItems {
                omitted.push(kind.heading());
                if matches!(kind, SectionKind::WhatChanged | SectionKind::Verification) {
                    work_sources.push(markdown.clone());
                }
                if kind == SectionKind::WhatChanged {
                    what_changed = markdown;
                }
            }
            removed.push(range);
        }
        if removed.is_empty() {
            continue;
        }
        removed.sort_by_key(|range| range.start);
        let details = (!response.has_label(DETAILS_LABEL))
            .then(|| details_value(&found.owner, response.id, false, &omitted, &what_changed))
            .flatten();
        let kept: String = response
            .block
            .iter()
            .filter(|line| !removed.iter().any(|range| range.contains(&line.start)))
            .map(|line| format!("{}{}\n", " ".repeat(line.indent), line.text))
            .collect();
        let work = crate::response_work_refs::work_row(
            &indent,
            &work_sources.iter().map(String::as_str).collect::<Vec<_>>(),
            &kept,
        );
        let action_items_removed = removed.iter().any(|range| {
            document[range.clone()]
                .trim_start()
                .starts_with("- **Action items:**")
        });
        // `#followupmovedstate`: the removed action items live in their own
        // follow-up rows; the Guidance says so, as a fresh strike's would.
        if action_items_removed
            && let Some((guidance, value)) = response.value("**Guidance:**")
            && generated_completed_guidance(value) == Some(false)
        {
            edits.push((
                guidance.end..guidance.end,
                format!(" {}", moved_followup_note(placement.as_ref())),
            ));
        }
        let first_detail = removed
            .iter()
            .filter(|range| {
                !document[(*range).clone()]
                    .trim_start()
                    .starts_with("- **Action items:**")
            })
            .map(|range| range.start)
            .next();
        for range in removed {
            let replacement = match (&details, first_detail) {
                (Some(details), Some(at)) if at == range.start => {
                    format!("{work}{indent}- {DETAILS_LABEL} {details}\n")
                }
                (None, Some(at)) if at == range.start => work.clone(),
                _ => String::new(),
            };
            edits.push((range, replacement));
        }
        rows += 1;
    }
    (rows > 0).then(|| (apply_edits(document, edits), rows))
}

/// `#selfcontainedresponse`: give a slim hand-back tree written before the
/// `**Work:**` row its work references.
///
/// For each queue row whose response tree has a binary `**Details:**` row
/// pointing at `<owner>`'s hand-back in `agent:exchange` and no Work row, the
/// hand-back is read from the row's completion cell, else from the hand-back
/// record the strike retired it to. The link is proven, never guessed: the
/// tree's id must be the record's id or the id recomputed from that hand-back
/// and the row's scope. The pull requests, branch and commits its Summary,
/// What changed and Verification name, minus what the tree already shows,
/// become one Work row just above the Details row. Nothing else changes; a
/// second pass changes nothing. Once the exchange is compacted no hand-back
/// is found and the tree stays as it is.
pub fn name_handback_work(document: &str) -> Option<(String, usize)> {
    let items = crate::derived_memo::queue_items(document)?;
    let mut edits = Vec::new();
    let mut handbacks = None;
    for item in items.iter() {
        let Some(response) = own_response(document, item.start_byte, item.end_byte) else {
            continue;
        };
        let (Some(id), Some((details, value))) = (response.id, response.value(DETAILS_LABEL))
        else {
            continue;
        };
        if response.has_label(crate::response_work_refs::WORK_LABEL)
            || !value.contains(" hand-back in agent:exchange")
        {
            continue;
        }
        let handbacks =
            handbacks.get_or_insert_with(|| crate::queue_consume::DocumentHandbacks::new(document));
        let Some(found) = handbacks.cell_or_record_for_row(&item.text, item.start_byte) else {
            continue;
        };
        if !value.contains(&handback_details_token(&found.owner)) {
            continue;
        }
        let scope = handbacks.scope_for_row(&item.text, item.start_byte);
        if found.key != id
            && crate::queue_consume::handback_response_id(&scope, &found.handback) != id
        {
            continue;
        }
        let bodies = crate::queue_consume::handback_section_bodies(&found.handback);
        let summary = bodies
            .iter()
            .find(|(kind, _)| *kind == SectionKind::Summary)
            .map_or("", |(_, text)| text.as_str());
        let shown: String = response
            .block
            .iter()
            .map(|line| format!("{}{}\n", " ".repeat(line.indent), line.text))
            .collect();
        let work = crate::response_work_refs::work_row(
            &" ".repeat(response.detail_indent),
            &crate::queue_consume::handback_work_sources(&bodies, summary),
            &shown,
        );
        if work.is_empty() {
            continue;
        }
        // The Details row's line start: its value range starts after the
        // indent and the `- **Details:** ` lead.
        let line_start = details.start - response.detail_indent - DETAILS_LABEL.len() - 3;
        edits.push((line_start..line_start, work));
    }
    let rows = edits.len();
    (rows > 0).then(|| (apply_edits(document, edits), rows))
}

/// The byte range of `kind`'s section among the response's direct children,
/// when its lines are exactly `expected` (trailing whitespace aside: a strike
/// indents a blank line inside a section) and nothing more is nested under it.
fn exact_section(
    response: &OwnResponse<'_>,
    kind: SectionKind,
    expected: &str,
) -> Option<std::ops::Range<usize>> {
    let label = format!("- **{}:**", kind.heading());
    let at = response
        .block
        .iter()
        .position(|line| line.indent == response.detail_indent && line.text.starts_with(&label))?;
    let expected = expected.strip_suffix('\n').unwrap_or(expected);
    let mut end = response.block[at].start;
    let mut count = 0;
    for (offset, want) in expected.split('\n').enumerate() {
        let line = response.block.get(at + offset)?;
        let have = format!("{}{}", " ".repeat(line.indent), line.text);
        if have.trim_end() != want.trim_end() {
            return None;
        }
        end = line.end;
        count = offset + 1;
    }
    // The section ends where `expected` ends: the next non-blank line is a
    // sibling (or the end of the response), never a child left behind.
    let next = response.block[at + count..]
        .iter()
        .find(|line| !line.text.is_empty());
    if next.is_some_and(|line| line.indent > response.detail_indent) {
        return None;
    }
    Some(response.block[at].start..end)
}

/// Every pass, slim, then what remains, then guidance, as one successor
/// (`#guidancescope`, `#handbackrowstructure`). Returns
/// the document, how many trees were slimmed, and how many responses' State,
/// Guidance or Remaining list changed. Strikes no tree; see
/// [`sync_response_trees_striking`].
pub fn sync_response_trees(document: &str) -> Option<(String, usize, usize)> {
    sync_response_trees_striking(document, &|_| true)
        .map(|synced| (synced.document, synced.slimmed, synced.guided))
}

/// What [`sync_response_trees_striking`] changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResponseTreeSync {
    pub document: String,
    /// Trees whose copied hand-back sections were slimmed.
    pub slimmed: usize,
    /// Responses whose State, Guidance or Remaining list changed, plus
    /// operator gates whose projected `**Next:**` row changed (`#gatenext`).
    pub guided: usize,
    /// Finished trees struck from the root down (`#treefinish`).
    pub struck_trees: usize,
    /// Rows whose 🗑️/🔒 tree glyph was added, flipped or removed
    /// (`#treetopglyph`, [`crate::tree_indicator`]).
    pub indicators: usize,
}

/// [`sync_response_trees`] that also strikes every finished tree
/// (`#treefinish`, [`crate::finished_tree::strike_finished_trees`]): drop a
/// detached tally (`#answeredentry`), slim, what remains, strike, the
/// task-complete prompt for each wait that strike closed (`#taskcomplete`),
/// what remains again (a struck root joins its tally), then guidance, then the
/// rows' 🗑️/🔒 tree glyphs (`#treetopglyph`). `is_claimed(row_text)` says
/// whether a live worker claims a row; a tree with a claimed row is never
/// struck. A second pass changes nothing.
pub fn sync_response_trees_striking(
    document: &str,
    is_claimed: &dyn Fn(&str) -> bool,
) -> Option<ResponseTreeSync> {
    // `#answeredentry`: a tally no response owns any more is dropped first, so
    // nothing below reads it as live guidance.
    let (detached, detached_rows) =
        crate::response_remaining::drop_detached_response_guidance(document)
            .unwrap_or_else(|| (document.to_string(), 0));
    let (slimmed, slim_rows) = slim_handback_response_details(&detached).unwrap_or((detached, 0));
    // `#selfcontainedresponse`: a slim tree names its work itself.
    let (slimmed, work_rows) = name_handback_work(&slimmed).unwrap_or((slimmed, 0));
    let slim_rows = slim_rows + work_rows;
    let (remaining, mut remaining_rows) =
        crate::response_remaining::reconcile_response_remaining(&slimmed).unwrap_or((slimmed, 0));
    // `#taskcomplete`: ids of third-party waits this strike should close.
    // The prompt is inserted only for the ones the strike actually closed.
    let task_complete = crate::gate_reply::settled_third_party_waits(&remaining);
    let (remaining, struck_trees, task_prompts) =
        match crate::finished_tree::strike_finished_trees(&remaining, is_claimed) {
            Some((struck, trees)) => {
                // `#taskcomplete`: the prompt lands before remaining, guidance,
                // and glyphs read the tree. A later insert left the first pass
                // saying the parent was safe to delete, and a second sync
                // rewrote that cut.
                let (struck, task_prompts) =
                    crate::gate_reply::insert_task_complete_waits(&struck, &task_complete)
                        .unwrap_or((struck, 0));
                let (again, rows) =
                    crate::response_remaining::reconcile_response_remaining(&struck)
                        .unwrap_or((struck, 0));
                remaining_rows += rows;
                (again, trees, task_prompts)
            }
            None => (remaining, 0, 0),
        };
    let (synced, guidance_rows) =
        reconcile_tree_scoped_guidance(&remaining).unwrap_or((remaining, 0));
    let (synced, bare_rows) = guide_bare_struck_rows(&synced).unwrap_or((synced, 0));
    // `#gatenext`: an operator gate kept open after its replies were answered
    // says what is left; a gate `#treefinish` just struck loses its row.
    let (synced, gate_next) =
        crate::gate_reply::reconcile_gate_next_rows(&synced).unwrap_or((synced, 0));
    // `#treetopglyph`: last, so the glyphs read the tree every other pass left,
    // including the task-complete prompt inserted above.
    let (synced, indicators) =
        crate::tree_indicator::reconcile_tree_indicators(&synced).unwrap_or((synced, 0));
    let guided =
        guidance_rows + remaining_rows + bare_rows + detached_rows + gate_next + task_prompts;
    (slim_rows + guided + struck_trees + indicators > 0).then_some(ResponseTreeSync {
        document: synced,
        slimmed: slim_rows,
        guided,
        struck_trees,
        indicators,
    })
}

#[cfg(test)]
#[path = "response_tree_sync_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "multiline_row_guidance_tests.rs"]
mod multiline_row_guidance_tests;
