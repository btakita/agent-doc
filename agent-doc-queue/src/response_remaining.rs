//! A response tree says what is left, as a short list (`#guidancescope`).
//!
//! A worker hand-back with action items renders its row's response as
//! `**State:** Follow-up work remains.` / `**Guidance:** More work remains.
//! Keep this tree and follow the action items in this response.`, once, when
//! it is written. Nothing re-read it: after every action item was answered
//! (a struck answer row under it) or done (a struck follow-up row, a struck
//! `Do the next actions.` row), the tree still said more work remained, a
//! nested response repeated the same sentence, and the operator had to read
//! the whole tree to find out that nothing, or one thing, was left.
//!
//! [`reconcile_response_remaining`] recomputes that from the live document
//! on every sync and renders it in the response itself:
//!
//! ```text
//! - **Remaining:**
//!   - 🙋 operator: unlock the `login` keyring once <!-- agent-doc:response-detail -->
//! - **State:** Waiting on operator input.
//! - **Guidance:** 🙋 5/6 done, 1 yours. Only you can finish this: unlock the `login` keyring once. Strike or answer its row when done.
//! ```
//!
//! `#donetrack`: the Guidance opens with a tally of the tree (every action
//! item once, and every queue row, in the response's scope): `✅ N/N done.`
//! when nothing is left, `🙋 d/t done, k yours.` when only operator work is
//! left, `⏳ d/t done, k yours.` while agent work is open. Each Remaining
//! entry carries `⏳` (agent) or `🙋` (operator). With only operator work
//! left the State is `Waiting on operator input.` and the Guidance names the
//! one thing to do (or how many); with agent work left the State is
//! `Follow-up work remains.`. A `human (<who>)` entry naming someone other
//! than the operator (`#thirdpartywait`) is open but not the operator's: it
//! carries `⏳`, it is not counted in `k yours`, and it keeps the State at
//! `Follow-up work remains.`; once nothing is left, `**State:** Complete.`
//! and the Guidance says `🗑️ Safe to delete this tree.` under a top-level
//! row (`#treefinish`: the root carries the tree's indicator), only the
//! tally under a nested row, and `🗑️ Safe to delete this response.` under a
//! response. The wordings this pass wrote earlier are still its own and are
//! rewritten.
//!
//! # What remains
//!
//! The scope of a response is its parent's subtree: the queue row it hangs
//! under (or the response row it is nested in) and everything beneath. Its
//! Remaining list is, in document order:
//!
//! - every **unresolved action item** of a response in that scope (its own
//!   and nested ones), except a response that itself says `Complete.`;
//! - every **open queue row** in that scope (the queue tree's per-row rule,
//!   [`crate::queue_tree::row_keeps_tree_alive`]: a live leaf, a row with
//!   projected state; a plain group parent is only a label, and a delegated
//!   or self-repaired row is resolved and counts as done), unless it sits
//!   under an unresolved action item or is that item's own follow-up row,
//!   which the item's entry already stands for;
//! - the parent row itself when it is live work of its own.
//!
//! An action item (a `… <!-- agent-doc:response-detail -->` entry under
//! `**Action items:**`) is **resolved** when any of these holds:
//!
//! 1. the item itself is struck, or a struck row is nested under it (the
//!    operator's answer, such as `~~keep after unlocking.~~`);
//! 2. its follow-up row (`[#<origin>] follow-up: <item>`, or the legacy
//!    `follow up on an action item from …: <item>`, any
//!    origin) is struck in a queue, or is gone from every queue but quoted as
//!    a dispatched `> ` queue prompt in `agent:exchange` (finished, then
//!    deleted). A live follow-up row keeps it open; an item that never had a
//!    row stays open. `#remainingstrike`: the row may quote a multi-line
//!    item with its nested detail entries joined, and a quote may carry the
//!    row's lineage before it and a nested answer after it. Once this pass
//!    has rendered a response `Complete.`, a follow-up row that later
//!    vanishes without a trace (deleted, and its exchange quote compacted)
//!    does not reopen it; only a live row does;
//! 3. for an `agent:` item only, a later completion covers it: a struck row
//!    in the same response, after the item and not under any action item
//!    (the operator's `~~Do the next actions.~~`). Agent items are finished in
//!    the turn that closes such a row (`#finishactionable`);
//! 4. `#treefinish`: its follow-up row is live in another top-level tree.
//!    The work was delegated to that row, so this tree no longer holds it
//!    (a live follow-up row inside the same tree still keeps it open);
//! 5. `#answeredentry`: a struck, finished answer sits under a Remaining
//!    entry that lists it, in its own response or in any enclosing response
//!    it was hoisted into. One answer speaks for every copy of the entry:
//!    each copy turns `✅` (a copy without its own answer stays as a bare
//!    `✅` entry), and while the answer is live each copy is `⏳`.
//!
//! Nothing else resolves an item: prose that says "done" does not, and an
//! operator-owned item is never covered by agent work.
//!
//! `#actionitemidentity`: the queue row's identity stays synced with that
//! list. The identity is the list row without its strike wrapper — its
//! indentation plus the work text, which includes the `[#q-…]` — the same
//! split `strike_row_identity` uses for a row (`#dupstrike`). A resolved
//! action item is struck in **Action items**. A struck row with an open
//! action item that no follow-up row carries is a stale strike when a nested
//! queue row keeps the unstruck row from becoming a leaf: the wrapper comes
//! off and the identity text stays. A follow-up row keeps its own strike
//! (`#followupmovedstate`). A row with no action items is left alone, and so
//! is a leaf whose unstrike would dispatch it again.
//!
//! # Answers under an entry
//!
//! `#answeredentry`: the operator may answer a Remaining entry by writing a
//! row under it (`#justdoit`). That row is the entry's answer, not an edit
//! of the list: every re-render copies it under its entry verbatim. While a
//! direct answer row is live the entry is `⏳` agent work; once it is struck
//! (with no response, or a `Complete.` one) the entry is `✅` and its item or
//! row counts as done in the tally. An answered entry is kept, `✅`, after
//! its item or row resolves another way, so the answer is never deleted.
//! The queue tree reads the same answer as the row's own resolution
//! (`#answeredentry`, [`rows_answered_under_remaining`]), so the 🗑️/📌
//! indicator, the open-work count and the Loose ends digest agree with the
//! tally; a State/Guidance pair no response owns any more is dropped
//! ([`drop_detached_response_guidance`]).
//!
//! # Safeguards
//!
//! Only binary-owned values change: a State/Guidance pair in the follow-up
//! form above, or in a form this pass rendered, and a Remaining section whose
//! every entry is a generated detail row (rows nested under an entry are its
//! answer). A response whose Remaining section
//! an operator edited (an unmarked line in it) is left alone, and so is a
//! struck row's response whose action items all have follow-up rows while it
//! is still in the plain follow-up form: `#followupmovedstate` owns that
//! case. Entries are reserved response structure, never queue rows, so a
//! second pass changes nothing.

use agent_doc_markdown_ast::overlay::{RESPONSE_DETAIL_MARKER, STRUCK_ANNOTATION_SEPARATOR};

use crate::followup_moved_state::FOLLOW_UP_ACTION_ITEMS_GUIDANCE;
use crate::followup_owner::{
    ActionItemOwner, OPERATOR_OWNED_TAG, classify_action_item, explicit_owner_label,
    followup_row_action_item,
};
use crate::queue_consume::{
    RESPONSE_STATE_COMPLETE, RESPONSE_STATE_FOLLOW_UP, RESPONSE_STATE_WAITING_ON_OPERATOR,
};
use crate::queue_tree::{QueueNodeState, QueueTree, QueueTreeNode};

/// The response-structure label of the short list of what is left.
pub const REMAINING_LABEL: &str = "**Remaining:**";

/// Guidance once nothing remains under a response that hangs under a
/// top-level row (after the tally, `✅ N/N done.`): the tree's keep/delete
/// indicator (`#treefinish`). A response under a nested row says only the
/// tally; the root carries the indicator.
pub const NOTHING_REMAINS_ROW_GUIDANCE: &str = crate::queue_consume::TREE_DELETE_GUIDANCE;

/// Guidance once nothing remains in a response nested under another response
/// (after the tally).
pub const NOTHING_REMAINS_RESPONSE_GUIDANCE: &str = "🗑️ Safe to delete this response.";

/// The earlier nothing-remains wordings, still recognized as this pass's own.
const LEGACY_NOTHING_REMAINS_GUIDANCE: [&str; 2] = [
    "Nothing remains: every action item and row under this row is resolved. Safe to delete this row and everything under it.",
    "Nothing remains in this response: every action item and row in it is resolved. Safe to delete this response.",
];

/// The nothing-remains tails after the tally before `#treefinish`.
const LEGACY_NOTHING_REMAINS_TAILS: [&str; 2] = [
    "Complete. Safe to delete this tree.",
    "Complete. Safe to delete this response.",
];

/// Opens the guidance when only operator work is left.
pub const ONLY_YOU_GUIDANCE_LEAD: &str = "Only you can finish this: ";

/// The most entries a Remaining list shows; the rest are counted.
const REMAINING_LIMIT: usize = 8;

/// The longest entry text after its owner label.
const ENTRY_TEXT_LIMIT: usize = 100;

/// Status glyphs (`#donetrack`): done, agent work open, operator work open.
pub const DONE_GLYPH: &str = "✅";
pub const AGENT_OPEN_GLYPH: &str = "⏳";
pub const OPERATOR_OPEN_GLYPH: &str = "🙋";

/// `N item(s) remain, listed under Remaining. Keep this tree until …`.
pub fn remaining_guidance(count: usize) -> String {
    if count == 1 {
        "1 item remains, listed under Remaining. Keep this tree until it is done.".to_string()
    } else {
        format!("{count} items remain, listed under Remaining. Keep this tree until they are done.")
    }
}

/// `#donetrack`: what is done in a response's tree, as one leading token:
/// `✅ 11/11 done.`, `🙋 3/4 done, 1 yours.`, or `⏳ 5/9 done, 1 yours.`
/// (`yours` counts operator-owned entries still open; `agent_open` counts
/// every other open entry, a third-party wait included, `#thirdpartywait`).
pub fn tally(done: usize, total: usize, agent_open: usize, yours: usize) -> String {
    let glyph = if agent_open > 0 {
        AGENT_OPEN_GLYPH
    } else if yours > 0 {
        OPERATOR_OPEN_GLYPH
    } else {
        DONE_GLYPH
    };
    if yours > 0 {
        format!("{glyph} {done}/{total} done, {yours} yours.")
    } else {
        format!("{glyph} {done}/{total} done.")
    }
}

/// The tally a guidance opens with, and the rest of it (empty when the
/// guidance is only the tally).
fn split_tally(guidance: &str) -> Option<&str> {
    let rest = [DONE_GLYPH, AGENT_OPEN_GLYPH, OPERATOR_OPEN_GLYPH]
        .iter()
        .find_map(|glyph| guidance.strip_prefix(glyph))?
        .strip_prefix(' ')?;
    let (fraction, rest) = rest.split_once(" done")?;
    let (done, total) = fraction.split_once('/')?;
    if done.parse::<usize>().is_err() || total.parse::<usize>().is_err() {
        return None;
    }
    let rest = match rest.strip_prefix(", ") {
        Some(yours) => {
            let digits = yours.chars().take_while(char::is_ascii_digit).count();
            yours[digits..].strip_prefix(" yours.")?
        }
        None => rest.strip_prefix('.')?,
    };
    if rest.is_empty() {
        return Some(rest);
    }
    rest.strip_prefix(' ')
}

/// Whether a Guidance value opens with a response tally (`#donetrack`):
/// only a response's own Guidance carries one.
pub(crate) fn is_tally_guidance(value: &str) -> bool {
    split_tally(value).is_some()
}

/// Whether a Guidance value is in a form a binary pass rendered: a tally
/// (`#donetrack`), the follow-up or remaining forms, or a completed row's
/// deletion guidance (`#tornsplice`).
pub(crate) fn is_generated_guidance(value: &str) -> bool {
    split_tally(value).is_some()
        || value == FOLLOW_UP_ACTION_ITEMS_GUIDANCE
        || is_remaining_guidance(value)
        || LEGACY_NOTHING_REMAINS_GUIDANCE.contains(&value)
        || crate::response_tree_sync::generated_completed_guidance(value).is_some()
}

fn is_remaining_guidance(value: &str) -> bool {
    let digits = value.chars().take_while(char::is_ascii_digit).count();
    digits > 0
        && value[..digits]
            .parse::<usize>()
            .is_ok_and(|count| remaining_guidance(count) == value)
}

/// How the superseded-blocker pass
/// ([`crate::queue_consume::reconcile_superseded_response_blockers`])
/// rewrites a historical operator wait's Guidance.
const HISTORICAL_BLOCKER_LEAD: &str = "Historical blocker resolved by ";
const HISTORICAL_BLOCKER_TAIL: &str =
    "This response remains as history and requires no operator action.";

/// `#answeredentry`: a response this pass owned (its Remaining list is all
/// generated) whose tally the superseded-blocker pass once rewrote to
/// `Complete.` + `Historical blocker resolved by …`. That froze the list (an
/// entry answered elsewhere stayed `🙋`), so this pass takes it back and
/// re-renders it from the live tree; that pass no longer rewrites a tally.
fn reclaimed_historical_blocker(response: &ResponseBlock) -> bool {
    matches!(
        (&response.state, &response.guidance),
        (Some((_, state)), Some((_, guidance)))
            if state == RESPONSE_STATE_COMPLETE
                && guidance.starts_with(HISTORICAL_BLOCKER_LEAD)
                && guidance.ends_with(HISTORICAL_BLOCKER_TAIL)
    ) && response
        .remaining
        .as_ref()
        .is_some_and(|(_, generated)| *generated)
}

/// Whether a State/Guidance pair is one this pass manages.
pub(crate) fn managed_form(state: &str, guidance: &str) -> bool {
    if let Some(tail) = split_tally(guidance) {
        return (state == RESPONSE_STATE_FOLLOW_UP && is_remaining_guidance(tail))
            || (state == RESPONSE_STATE_WAITING_ON_OPERATOR
                && tail.starts_with(ONLY_YOU_GUIDANCE_LEAD))
            || (state == RESPONSE_STATE_COMPLETE
                && (tail.is_empty()
                    || tail == NOTHING_REMAINS_ROW_GUIDANCE
                    || tail == NOTHING_REMAINS_RESPONSE_GUIDANCE
                    || LEGACY_NOTHING_REMAINS_TAILS.contains(&tail)));
    }
    (state == RESPONSE_STATE_FOLLOW_UP
        && (guidance == FOLLOW_UP_ACTION_ITEMS_GUIDANCE || is_remaining_guidance(guidance)))
        || (state == RESPONSE_STATE_COMPLETE && LEGACY_NOTHING_REMAINS_GUIDANCE.contains(&guidance))
}

// ---------------------------------------------------------------------------
// Short readable text
// ---------------------------------------------------------------------------

/// A row's or item's text without projection and binary annotations: the
/// heading, lifecycle and `🙋` prefix, a strike wrapper, `[operator-verify]`,
/// the generated `[#q-…]` id, report-state and effect annotations, and the
/// response-detail marker. Whitespace collapsed.
pub(crate) fn plain_text(text: &str) -> String {
    let mut text = text.trim();
    text = text
        .strip_suffix(RESPONSE_DETAIL_MARKER)
        .unwrap_or(text)
        .trim();
    text = text.strip_prefix("### ").unwrap_or(text);
    text = agent_doc_element_queue::strip_attempt_projection_prefix(text).trim();
    text = text.strip_prefix("### ").unwrap_or(text);
    text = text
        .strip_prefix("~~")
        .and_then(|inner| inner.strip_suffix("~~"))
        .unwrap_or(text)
        .trim();
    let collapsed = text
        .split_whitespace()
        .filter(|token| !token.eq_ignore_ascii_case(OPERATOR_OWNED_TAG))
        .collect::<Vec<_>>()
        .join(" ");
    let stripped = agent_doc_element_queue::strip_generated_queue_prompt_id_annotation(&collapsed);
    let stripped = agent_doc_element_queue::strip_queue_report_state_annotation(stripped.trim());
    // A strike wrapper and `⟦…⟧` annotations are projection outside code; a
    // code span quoting a struck row keeps them.
    let mut out = String::with_capacity(stripped.len());
    for (index, segment) in stripped.split('`').enumerate() {
        if index > 0 {
            out.push('`');
        }
        if index % 2 == 1 {
            out.push_str(segment);
            continue;
        }
        let mut rest = segment;
        while let Some(at) = rest.find('⟦') {
            out.push_str(&rest[..at].replace("~~", ""));
            match rest[at..].find('⟧') {
                Some(end) => rest = &rest[at + end + '⟧'.len_utf8()..],
                None => {
                    out.push_str(&rest[at..].replace("~~", ""));
                    rest = "";
                }
            }
        }
        out.push_str(&rest.replace("~~", ""));
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The owner label a worker wrote (`agent`, `operator`, `human (who)`) and
/// the text after it.
fn split_owner_label(text: &str) -> Option<(String, &str)> {
    explicit_owner_label(text)?;
    let colon = text.find(':')?;
    let label = text[..colon]
        .trim_matches(|c: char| c == '*' || c == '_' || c.is_whitespace())
        .to_string();
    let rest = text[colon + 1..].trim_start_matches(['*', '_']).trim();
    let label = match label.to_ascii_lowercase().as_str() {
        "agent" | "operator" | "human" => label.to_ascii_lowercase(),
        _ => label,
    };
    Some((label, rest))
}

/// Byte offsets of `text` outside inline code and quoted spans (`"…"`,
/// `“…”`). A command name such as `"Agent Doc: Queue View"` holds a colon
/// that is not the row's own clause break; an apostrophe is not a quote.
fn outside_clause_span(text: &str) -> Vec<bool> {
    let mut closing: Option<char> = None;
    let mut out = vec![false; text.len() + 1];
    for (at, ch) in text.char_indices() {
        match closing {
            Some(close) if ch == close => closing = None,
            Some(_) => {}
            None => match ch {
                '`' => closing = Some('`'),
                '"' => closing = Some('"'),
                '“' => closing = Some('”'),
                _ => out[at] = true,
            },
        }
    }
    out[text.len()] = true;
    out
}

/// Drop an opener that a width cut left unclosed, so the short text does not
/// end inside a code span or a quotation.
fn trim_open_span(short: &mut String) {
    let mut opener: Option<usize> = None;
    let mut closing: Option<char> = None;
    for (at, ch) in short.char_indices() {
        match closing {
            Some(close) if ch == close => {
                closing = None;
                opener = None;
            }
            Some(_) => {}
            None => match ch {
                '`' | '"' => {
                    closing = Some(ch);
                    opener = Some(at);
                }
                '“' => {
                    closing = Some('”');
                    opener = Some(at);
                }
                _ => {}
            },
        }
    }
    if let Some(at) = opener {
        short.truncate(at);
    }
}

/// The first clause of `text` as a short imperative: cut at the first
/// sentence or clause break outside code and quotes (`. `, `; `, `: `,
/// ` (`, ` — `), then at a word boundary within `limit` characters (`…`
/// marks a cut), never leaving a code span or a quotation open.
pub(crate) fn short_imperative(text: &str, limit: usize) -> String {
    let text = text.trim();
    let outside = outside_clause_span(text);
    let mut cut = text.len();
    for brk in [". ", "; ", ": ", " (", " — "] {
        let mut from = 0;
        while let Some(found) = text[from..].find(brk) {
            let at = from + found;
            if outside[at] && text[..at].chars().count() >= 12 {
                cut = cut.min(at);
                break;
            }
            from = at + brk.len();
        }
    }
    let mut short = text[..cut]
        .trim_end_matches(['.', ',', ':', ';', ' '])
        .to_string();
    if short.chars().count() > limit {
        let byte_limit = short
            .char_indices()
            .nth(limit.saturating_sub(1))
            .map_or(short.len(), |(at, _)| at);
        let outside = outside_clause_span(&short);
        let space = short[..byte_limit]
            .rmatch_indices(' ')
            .map(|(at, _)| at)
            .find(|at| outside[*at])
            .unwrap_or(byte_limit);
        short.truncate(space);
        trim_open_span(&mut short);
        let trimmed = short.trim_end_matches(['.', ',', ':', ';', ' ']).len();
        short.truncate(trimmed);
        short.push('…');
    }
    short
}

/// Short readable text for a queue row's work text: a follow-up row reads as
/// its action item (`operator: decide whether to keep …`), any other row as
/// its first clause. Used wherever guidance names a row
/// ([`crate::queue_tree::RowRef::label`]).
pub fn short_row_text(work: &str, limit: usize) -> String {
    let plain = plain_text(work);
    let body = followup_row_action_item(&plain).unwrap_or(&plain);
    match split_owner_label(body) {
        Some((label, rest)) => {
            let rest_limit = limit.saturating_sub(label.chars().count() + 2).max(16);
            format!("{label}: {}", short_imperative(rest, rest_limit))
        }
        None => short_imperative(body, limit),
    }
}

// ---------------------------------------------------------------------------
// Document scan
// ---------------------------------------------------------------------------

struct Line<'a> {
    start: usize,
    end: usize,
    indent: usize,
    /// Trimmed text (no indent, no trailing whitespace).
    text: &'a str,
}

fn document_lines(document: &str) -> Vec<Line<'_>> {
    let mut out = Vec::new();
    let mut cursor = 0;
    for raw in document.split_inclusive('\n') {
        let start = cursor;
        cursor += raw.len();
        let body = raw.trim_end_matches(['\n', '\r']);
        let text = body.trim_start_matches([' ', '\t']);
        out.push(Line {
            start,
            end: cursor,
            indent: body.len() - text.len(),
            text: text.trim_end(),
        });
    }
    out
}

/// Line indexes `[from, to)` nested under the line at `parent` (indent
/// greater than its own), blank lines inside included, trailing blanks not.
fn subtree(lines: &[Line<'_>], parent: usize, limit: usize) -> std::ops::Range<usize> {
    let indent = lines[parent].indent;
    let mut end = parent + 1;
    let mut last = parent + 1;
    while end < limit {
        let line = &lines[end];
        if !line.text.is_empty() && line.indent <= indent {
            break;
        }
        end += 1;
        if !line.text.is_empty() {
            last = end;
        }
    }
    parent + 1..last
}

struct ActionItem {
    /// Line index of the entry.
    line: usize,
    /// Line indexes nested under the entry.
    span: std::ops::Range<usize>,
    owner: String,
    agent: bool,
    /// The item text without its owner label.
    text: String,
    /// The rendered entry, marker stripped, whitespace collapsed: the text
    /// report-complete quoted into its follow-up row.
    raw: String,
    /// Normalized key for follow-up row matching.
    key: String,
    /// `#remainingstrike`: [`Self::key`] with the item's nested detail
    /// entries appended, the way report-complete joins a multi-line item
    /// into one follow-up row. Equal to `key` for a one-line item.
    detail_key: String,
    struck: bool,
}

impl ActionItem {
    /// `#remainingstrike`: whether a follow-up row (or a dispatched quote of
    /// one) whose action-item key is `row_key` holds this item. The row may
    /// quote the item's head alone, or the head with its nested detail
    /// entries joined (`agent: update the script: Drop X. Change Y.`). A quote
    /// may carry the row's trailing `[#q-…]` and, when it quotes an answer
    /// nested under the row, that answer after `: `.
    fn held_by_row_key(&self, row_key: &str) -> bool {
        [self.key.as_str(), self.detail_key.as_str()]
            .into_iter()
            .any(|key| {
                !key.is_empty()
                    && (row_key == key
                        || row_key
                            .strip_prefix(key)
                            .is_some_and(|rest| rest.starts_with(" [#") || rest.starts_with(": ")))
            })
    }
}

struct ResponseBlock {
    /// Line index of the `**Response [#r-…]**` row.
    line: usize,
    /// The response's parent line, when there is one.
    parent: Option<usize>,
    /// Line indexes beneath the Response row.
    block: std::ops::Range<usize>,
    /// The parent's subtree (the scope of what remains).
    scope: std::ops::Range<usize>,
    detail_indent: usize,
    state: Option<(std::ops::Range<usize>, String)>,
    state_line: Option<usize>,
    guidance: Option<(std::ops::Range<usize>, String)>,
    /// The existing Remaining section: its byte range, and whether every
    /// line in it is generated.
    remaining: Option<(std::ops::Range<usize>, bool)>,
    /// The entries of the existing Remaining section, with the rows nested
    /// under each (`#answeredentry`).
    remaining_entries: Vec<RemainingEntry>,
    items: Vec<ActionItem>,
}

/// One entry line of an existing Remaining section and the rows nested under
/// it: an answer such as `~~#justdoit~~` written under the entry it answers
/// (`#answeredentry`).
struct RemainingEntry {
    /// Line index of the entry.
    line: usize,
    /// [`entry_key`] of the entry.
    key: String,
    /// Line indexes nested under the entry (empty when it has no answer).
    children: std::ops::Range<usize>,
}

fn value_of(
    document: &str,
    line: &Line<'_>,
    label: &str,
) -> Option<(std::ops::Range<usize>, String)> {
    let lead = format!("- {label} ");
    let value = line.text.strip_prefix(lead.as_str())?;
    let offset = line.start + line.indent + lead.len();
    debug_assert_eq!(&document[offset..offset + value.len()], value);
    Some((offset..offset + value.len(), value.to_string()))
}

pub(crate) fn item_key(text: &str) -> String {
    plain_text(text)
}

fn parse_response(
    document: &str,
    lines: &[Line<'_>],
    at: usize,
    limit: usize,
) -> Option<ResponseBlock> {
    let block = subtree(lines, at, limit);
    let detail_indent = lines[block.clone()]
        .iter()
        .filter(|line| !line.text.is_empty())
        .map(|line| line.indent)
        .min()?;
    let parent = (0..at)
        .rev()
        .find(|&index| !lines[index].text.is_empty() && lines[index].indent < lines[at].indent)
        .filter(|&index| lines[index].text.starts_with("- "));
    let scope = match parent {
        Some(parent) => subtree(lines, parent, limit),
        None => block.clone(),
    };
    let mut response = ResponseBlock {
        line: at,
        parent,
        block: block.clone(),
        scope,
        detail_indent,
        state: None,
        state_line: None,
        guidance: None,
        remaining: None,
        remaining_entries: Vec::new(),
        items: Vec::new(),
    };
    let mut index = block.start;
    while index < block.end {
        let line = &lines[index];
        index += 1;
        if line.text.is_empty() || line.indent != detail_indent {
            continue;
        }
        if response.state.is_none()
            && let Some(value) = value_of(document, line, "**State:**")
        {
            response.state = Some(value);
            response.state_line = Some(index - 1);
        } else if response.guidance.is_none()
            && let Some(value) = value_of(document, line, "**Guidance:**")
        {
            response.guidance = Some(value);
        } else if line.text == format!("- {REMAINING_LABEL}") {
            let start = index - 1;
            let mut generated = true;
            let mut end = index;
            let mut entries: Vec<RemainingEntry> = Vec::new();
            while end < block.end
                && (lines[end].text.is_empty() || lines[end].indent > detail_indent)
            {
                let entry = &lines[end];
                if entry.text.is_empty() {
                    end += 1;
                    continue;
                }
                if entry.indent == detail_indent + 2
                    && entry.text.starts_with("- ")
                    && entry.text.ends_with(RESPONSE_DETAIL_MARKER)
                {
                    entries.push(RemainingEntry {
                        line: end,
                        key: existing_entry_key(entry.text),
                        children: end + 1..end + 1,
                    });
                } else if entry.indent > detail_indent + 2
                    && let Some(last) = entries.last_mut()
                {
                    // `#answeredentry`: a row nested under an entry is its
                    // answer, kept with it, never an operator edit of the
                    // list.
                    last.children.end = end + 1;
                } else {
                    generated = false;
                }
                end += 1;
            }
            response.remaining_entries = entries;
            index = end;
            let mut last = end;
            while last > start + 1 && lines[last - 1].text.is_empty() {
                last -= 1;
            }
            response.remaining = Some((lines[start].start..lines[last - 1].end, generated));
        } else if line.text.starts_with("- **Action items:**") {
            let mut entry_indent = None;
            while index < block.end
                && (lines[index].text.is_empty() || lines[index].indent > detail_indent)
            {
                let entry = &lines[index];
                if entry.text.is_empty() {
                    index += 1;
                    continue;
                }
                let indent = *entry_indent.get_or_insert(entry.indent);
                if entry.indent == indent
                    && let Some(body) = entry.text.strip_prefix("- ")
                    && body.ends_with(RESPONSE_DETAIL_MARKER)
                {
                    let span = subtree(lines, index, block.end);
                    let struck = body.trim_start().starts_with("~~");
                    let plain = plain_text(body);
                    let (owner, text, agent) = match split_owner_label(&plain) {
                        Some((label, rest)) => {
                            let agent =
                                explicit_owner_label(&plain) == Some(ActionItemOwner::Agent);
                            (label, rest.to_string(), agent)
                        }
                        None => {
                            let agent = classify_action_item(&plain).0 == ActionItemOwner::Agent;
                            let owner = if agent { "agent" } else { "operator" };
                            (owner.to_string(), plain.clone(), agent)
                        }
                    };
                    let raw = body
                        .strip_suffix(RESPONSE_DETAIL_MARKER)
                        .unwrap_or(body)
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ");
                    let details = lines[span.clone()]
                        .iter()
                        .filter_map(|detail| {
                            let body = detail.text.strip_prefix("- ")?;
                            body.ends_with(RESPONSE_DETAIL_MARKER)
                                .then(|| plain_text(body))
                        })
                        .filter(|detail| !detail.is_empty())
                        .collect::<Vec<_>>();
                    let key = item_key(&plain);
                    let detail_key = if details.is_empty() {
                        key.clone()
                    } else {
                        item_key(&format!("{plain} {}", details.join(" ")))
                    };
                    response.items.push(ActionItem {
                        line: index,
                        span: span.clone(),
                        owner,
                        agent,
                        text,
                        raw,
                        key,
                        detail_key,
                        struck,
                    });
                    index = span.end.max(index + 1);
                    continue;
                }
                index += 1;
            }
        }
    }
    Some(response)
}

/// Follow-up rows in the document: each one's action-item key, and whether
/// it is live in a queue, struck in a queue, or only quoted in
/// `agent:exchange`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FollowupRow {
    Live,
    Struck,
    Quoted,
}

/// Each row's action-item key, its state, and its 1-based queue line (none
/// for a quote in `agent:exchange`).
fn followup_rows(document: &str, tree: &QueueTree) -> Vec<(String, FollowupRow, Option<usize>)> {
    let mut rows = Vec::new();
    for node in &tree.nodes {
        let plain = plain_text(&node.full_text);
        if let Some(item) = followup_row_action_item(&plain) {
            let state = if node.closed {
                FollowupRow::Struck
            } else {
                FollowupRow::Live
            };
            rows.push((item_key(item), state, Some(node.line)));
        }
    }
    if let Ok(components) = agent_doc_element::element::parse(document) {
        for component in components.iter().filter(|c| c.name == "exchange") {
            for line in component.content(document).lines() {
                let Some(quoted) = line.trim().strip_prefix('>') else {
                    continue;
                };
                let quoted = quoted.trim_start();
                let quoted = quoted
                    .strip_prefix("**Queue prompt:**")
                    .unwrap_or(quoted)
                    .trim_start();
                let plain = plain_text(quoted);
                if let Some(item) = quoted_followup_action_item(&plain) {
                    rows.push((item_key(item), FollowupRow::Quoted, None));
                }
            }
        }
    }
    rows
}

/// `#remainingstrike`: the action item a dispatched queue prompt quotes
/// when it names a follow-up row. A nested row's prompt is quoted with its
/// lineage (`<parent>: [#origin] follow-up: <item>: <answer>`), so the
/// follow-up row may start after any `: ` of the quote, not only at its
/// start.
fn quoted_followup_action_item(plain: &str) -> Option<&str> {
    followup_row_action_item(plain).or_else(|| {
        plain
            .match_indices(": ")
            .find_map(|(at, sep)| followup_row_action_item(&plain[at + sep.len()..]))
    })
}

/// One Remaining entry.
struct Entry {
    line: usize,
    owner: String,
    text: String,
    /// `owner: short text`, as the entry line reads after its glyph.
    label: String,
    /// The entry's status (`#answeredentry`).
    status: EntryStatus,
    /// The rows nested under the existing entry (its answer), copied
    /// verbatim under the re-rendered entry.
    children: Option<std::ops::Range<usize>>,
}

/// The status glyph an entry carries (`#donetrack`, `#answeredentry`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum EntryStatus {
    /// Open work for its owner: `⏳` (agent) or `🙋` (operator).
    Open,
    /// The operator answered it with a row the agent is still working:
    /// `⏳`, agent work.
    Working,
    /// Answered and done: `✅`, kept only for the answer rows under it.
    Done,
}

impl Entry {
    fn new(line: usize, owner: String, text: String) -> Self {
        let label = format!("{owner}: {}", short_imperative(&text, ENTRY_TEXT_LIMIT));
        Self {
            line,
            owner,
            text,
            label,
            status: EntryStatus::Open,
            children: None,
        }
    }

    fn key(&self) -> String {
        entry_key(&self.label)
    }

    /// Open work only the operator can do. A `human (<who>)` entry naming
    /// someone other than the operator is a third-party wait
    /// (`#thirdpartywait`): it is open, but not the operator's.
    fn yours(&self) -> bool {
        self.status == EntryStatus::Open && self.owner != "agent" && !self.third_party()
    }

    /// Whether the entry's owner label names someone other than the operator.
    fn third_party(&self) -> bool {
        crate::third_party_wait::third_party_waiter(&format!("{}: ", self.owner)).is_some()
    }

    fn render(&self, indent: usize, document: &str, lines: &[Line<'_>]) -> String {
        let glyph = match self.status {
            EntryStatus::Done => DONE_GLYPH,
            EntryStatus::Working => AGENT_OPEN_GLYPH,
            EntryStatus::Open if self.owner == "agent" || self.third_party() => AGENT_OPEN_GLYPH,
            EntryStatus::Open => OPERATOR_OPEN_GLYPH,
        };
        let mut out = format!(
            "{}- {glyph} {} {RESPONSE_DETAIL_MARKER}\n",
            " ".repeat(indent),
            self.label
        );
        if let Some(children) = self.children.clone()
            && !children.is_empty()
        {
            out.push_str(&document[lines[children.start].start..lines[children.end - 1].end]);
        }
        out
    }
}

/// The comparison key of a Remaining entry label (`owner: short text`).
fn entry_key(label: &str) -> String {
    label.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The [`entry_key`] of an existing Remaining entry line (`- 🙋 owner: text
/// <!-- agent-doc:response-detail -->`), with or without its status glyph.
fn existing_entry_key(text: &str) -> String {
    let body = text.strip_prefix("- ").unwrap_or(text);
    let body = body
        .strip_suffix(RESPONSE_DETAIL_MARKER)
        .unwrap_or(body)
        .trim();
    let body = [DONE_GLYPH, AGENT_OPEN_GLYPH, OPERATOR_OPEN_GLYPH]
        .iter()
        .find_map(|glyph| body.strip_prefix(glyph))
        .map_or(body, str::trim_start);
    entry_key(body)
}

/// Render the Remaining section. An entry with an answer under it always
/// renders (dropping it would delete the answer rows); at most
/// [`REMAINING_LIMIT`] of the others do, and the rest are counted.
fn render_remaining(
    entries: &[Entry],
    detail_indent: usize,
    document: &str,
    lines: &[Line<'_>],
) -> String {
    let mut out = format!("{}- {REMAINING_LABEL}\n", " ".repeat(detail_indent));
    let mut shown = 0;
    let mut more = 0;
    for entry in entries {
        let answered = entry.children.as_ref().is_some_and(|c| !c.is_empty());
        if !answered && shown >= REMAINING_LIMIT {
            more += 1;
            continue;
        }
        if !answered {
            shown += 1;
        }
        out.push_str(&entry.render(detail_indent + 2, document, lines));
    }
    if more > 0 {
        out.push_str(&format!(
            "{}- and {more} more in this tree {RESPONSE_DETAIL_MARKER}\n",
            " ".repeat(detail_indent + 2),
        ));
    }
    out
}

/// The owner and text of an open queue row as a Remaining entry.
fn open_row_entry(node: &crate::queue_tree::QueueTreeNode) -> (String, String) {
    let plain = plain_text(&node.full_text);
    let operator = node.state == QueueNodeState::WaitingOnYou
        || crate::followup_owner::carries_operator_owned_tag(&node.full_text)
        || agent_doc_document::queue_projection::operator_action_marked(&node.full_text);
    let body = followup_row_action_item(&plain).unwrap_or(&plain);
    match split_owner_label(body) {
        Some((label, rest)) => (label, rest.to_string()),
        None if operator => ("operator".to_string(), body.to_string()),
        None => ("agent".to_string(), body.to_string()),
    }
}

/// What the rows directly under an existing Remaining entry say about it
/// (`#answeredentry`): `Done` when one is struck and its own response, if it
/// has one, says `Complete.`; `Working` while one is still live; otherwise
/// `Open`.
fn entry_answer_status(
    lines: &[Line<'_>],
    nodes: &[QueueTreeNode],
    responses: &[ResponseBlock],
    entry: &RemainingEntry,
) -> EntryStatus {
    let answer_indent = lines[entry.line].indent + 2;
    let mut status = EntryStatus::Open;
    for line in entry.children.clone() {
        if lines[line].text.is_empty() || lines[line].indent != answer_indent {
            continue;
        }
        let Some(node) = nodes.iter().position(|node| node.line == line + 1) else {
            continue;
        };
        if !nodes[node].closed {
            if crate::queue_tree::keeps_tree_alive(nodes, node) {
                return EntryStatus::Working;
            }
            continue;
        }
        let complete = responses
            .iter()
            .filter(|response| response.parent == Some(line))
            .all(|response| {
                response
                    .state
                    .as_ref()
                    .is_some_and(|(_, state)| state == RESPONSE_STATE_COMPLETE)
            });
        if complete {
            status = EntryStatus::Done;
        }
    }
    status
}

/// Every `**Response [#r-…]**` block inside a queue component, in document
/// order.
fn queue_responses(document: &str, lines: &[Line<'_>]) -> Option<Vec<ResponseBlock>> {
    let components = agent_doc_element::element::parse(document).ok()?;
    let line_of_offset = |offset: usize| lines.partition_point(|line| line.end <= offset);
    let mut responses = Vec::new();
    for component in components.iter().filter(|c| c.name == "queue") {
        let first = line_of_offset(component.open_end);
        let limit = line_of_offset(component.close_start).min(lines.len());
        for at in first..limit {
            if lines[at].text.starts_with("- **Response [#r-")
                && let Some(response) = parse_response(document, lines, at, limit)
            {
                responses.push(response);
            }
        }
    }
    Some(responses)
}

/// `#answeredentry`: the live rows a Remaining entry stands for whose entry the
/// operator answered (`#answeredentry`), as `(node index, pending)`:
/// `pending` while the answer is still live (agent work), else the answer is
/// struck and finished, so the row's work is done.
///
/// The queue tree reads these before anything else does
/// ([`crate::queue_tree::RowResolution::Answered`],
/// [`crate::queue_tree::QueueTreeNode::answer_pending`]), so the response's
/// tally, the tree's 🗑️/📌 indicator, the top-level open-work count and the
/// Loose ends digest all see the same answer: a tally of `5/5 done.` never
/// sits beside a digest that still lists the answered row as the operator's.
/// A row matches an entry the way the tally renders it: the entry key of the
/// row's [`open_row_entry`], within the scope of the response that lists it.
pub(crate) fn rows_answered_under_remaining(
    document: &str,
    nodes: &[QueueTreeNode],
) -> Vec<(usize, bool)> {
    if !document.contains(REMAINING_LABEL) || !document.contains("**Response [#r-") {
        return Vec::new();
    }
    let lines = document_lines(document);
    let Some(responses) = queue_responses(document, &lines) else {
        return Vec::new();
    };
    let mut out: Vec<(usize, bool)> = Vec::new();
    for response in &responses {
        for entry in &response.remaining_entries {
            if entry.children.is_empty() {
                continue;
            }
            let pending = match entry_answer_status(&lines, nodes, &responses, entry) {
                EntryStatus::Open => continue,
                EntryStatus::Working => true,
                EntryStatus::Done => false,
            };
            let rows = response.parent.into_iter().chain(response.scope.clone());
            for line in rows {
                // The entries and their answers are the list, not rows it
                // stands for.
                if response
                    .remaining_entries
                    .iter()
                    .any(|other| other.line == line || other.children.contains(&line))
                {
                    continue;
                }
                let Some(index) = nodes.iter().position(|node| node.line == line + 1) else {
                    continue;
                };
                if nodes[index].closed || out.iter().any(|(seen, _)| *seen == index) {
                    continue;
                }
                let (owner, text) = open_row_entry(&nodes[index]);
                if Entry::new(line, owner, text).key() == entry.key {
                    out.push((index, pending));
                }
            }
        }
    }
    out
}

/// Recompute every response tree's Remaining list, State and Guidance from
/// the live document (`#guidancescope`).
///
/// Returns the updated document and how many responses changed, or `None`
/// when every managed response already says what is left. A second pass
/// changes nothing.
pub fn reconcile_response_remaining(document: &str) -> Option<(String, usize)> {
    // `#tornsplice`: a response nested in another response's Remaining list
    // (an answered entry's own response) sits inside the outer Remaining
    // range. Both are computed against `document`; one pass applies only
    // edits that do not overlap, the inner ones first, and the deferred
    // outer one is recomputed against the text the inner ones produced.
    // `#answeredentry`: a response whose State changed changes its
    // ancestors' view of the tree (a nested response turning `Complete.`
    // lets the root's Guidance carry the delete indicator), so that pass is
    // also followed by another, until one changes no State.
    let mut current: Option<(String, usize)> = None;
    for _ in 0..RECONCILE_PASS_LIMIT {
        let text = current.as_ref().map_or(document, |(text, _)| text.as_str());
        let Some((next, changed, again)) = reconcile_response_remaining_once(text) else {
            break;
        };
        // A response a later pass finishes was already counted when its
        // edit was deferred.
        let total = current.as_ref().map_or(0, |(_, total)| *total).max(changed);
        current = Some((next, total));
        if !again {
            break;
        }
    }
    current
}

/// The most passes [`reconcile_response_remaining`] runs to settle responses
/// nested inside other responses' Remaining lists (one per nesting level).
const RECONCILE_PASS_LIMIT: usize = 8;

/// Apply `edits`, every range computed against `document`, latest first.
/// An edit that overlaps one already applied (an outer Remaining range that
/// contains a nested response's State, Guidance or Remaining edit) is not
/// spliced at offsets the applied edit has shifted (`#tornsplice`): it is
/// deferred, and the return says so, for the caller to recompute.
fn apply_disjoint_edits(
    document: &str,
    mut edits: Vec<(std::ops::Range<usize>, String)>,
) -> (String, bool) {
    edits.sort_by_key(|(range, _)| std::cmp::Reverse((range.start, range.end)));
    let mut out = document.to_string();
    // The start of the earliest applied edit: an edit that ends after it
    // overlaps text that has already moved.
    let mut floor = usize::MAX;
    let mut deferred = false;
    for (range, value) in edits {
        if range.end > floor {
            deferred = true;
            continue;
        }
        floor = range.start;
        out.replace_range(range, &value);
    }
    (out, deferred)
}

/// One pass of [`reconcile_response_remaining`]: the document, how many
/// responses changed, and whether another pass is due (an overlapping edit
/// was deferred, or a State changed).
fn reconcile_response_remaining_once(document: &str) -> Option<(String, usize, bool)> {
    if !document.contains("**Response [#r-") {
        return None;
    }
    let lines = document_lines(document);
    let responses = queue_responses(document, &lines)?;
    let mut managed = responses
        .iter()
        .enumerate()
        .filter(|(_, response)| {
            (matches!(
                (&response.state, &response.guidance),
                (Some((_, state)), Some((_, guidance))) if managed_form(state, guidance)
            ) || reclaimed_historical_blocker(response))
                && response
                    .remaining
                    .as_ref()
                    .is_none_or(|(_, generated)| *generated)
        })
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    if managed.is_empty() {
        return None;
    }
    let tree =
        crate::queue_tree::queue_tree(document, &crate::queue_tree::QueueTreeOptions::default())
            .ok()?;
    let node_at = |line: usize| tree.nodes.iter().position(|node| node.line == line + 1);
    // `#followupmovedstate` owns a struck row's plain follow-up form once
    // every action item has its own follow-up row.
    managed.retain(|&index| {
        let response = &responses[index];
        let legacy = response
            .guidance
            .as_ref()
            .is_some_and(|(_, guidance)| guidance == FOLLOW_UP_ACTION_ITEMS_GUIDANCE);
        let struck_parent = response
            .parent
            .and_then(node_at)
            .filter(|&node| tree.nodes[node].closed);
        !(legacy
            && struck_parent.is_some_and(|node| {
                let items = response
                    .items
                    .iter()
                    .map(|item| item.raw.clone())
                    .collect::<Vec<_>>();
                crate::followup_moved_state::action_items_held_as_rows(
                    document,
                    &tree.nodes[node].full_text,
                    &items,
                )
            }))
    });
    let followups = followup_rows(document, &tree);

    // Every action-item line and the rows nested under it, for rule 3.
    let in_item_span = |line: usize| {
        responses.iter().any(|response| {
            response
                .items
                .iter()
                .any(|item| item.line == line || item.span.contains(&line))
        })
    };
    // The 1-based line range of the top-level tree that holds a 0-based
    // document line (`#treefinish`).
    let tree_lines_of = |line: usize| {
        tree.nodes
            .iter()
            .find(|node| node.depth == 0 && node.line <= line + 1 && line < node.end_line)
            .map(|node| node.line..=node.end_line)
    };
    // `#answeredentry`: what an answer under any entry listing an item says
    // about it. An item is listed by its own response and hoisted into every
    // enclosing one (each response whose scope holds the item); the operator
    // answers whichever copy is in front of them, and that one answer speaks
    // for every copy, so no tree says the same item is done and still yours.
    let answered: Vec<Vec<Option<EntryStatus>>> = responses
        .iter()
        .map(|response| {
            response
                .items
                .iter()
                .map(|item| {
                    let key = Entry::new(item.line, item.owner.clone(), item.text.clone()).key();
                    let mut status = None;
                    for listing in responses
                        .iter()
                        .filter(|listing| listing.scope.contains(&item.line))
                    {
                        for entry in listing
                            .remaining_entries
                            .iter()
                            .filter(|entry| !entry.children.is_empty() && entry.key == key)
                        {
                            match entry_answer_status(&lines, &tree.nodes, &responses, entry) {
                                EntryStatus::Done => return Some(EntryStatus::Done),
                                EntryStatus::Working => status = Some(EntryStatus::Working),
                                EntryStatus::Open => {}
                            }
                        }
                    }
                    status
                })
                .collect()
        })
        .collect();
    // Rule 1–5 for each item of each response.
    let resolved: Vec<Vec<bool>> =
        responses
            .iter()
            .zip(&answered)
            .map(|(response, answered)| {
                let own_tree = tree_lines_of(response.line);
                // `#remainingstrike`: this pass already rendered the response
                // `Complete.`, so every item was resolved then. A follow-up row
                // that has since vanished without a trace (the operator deleted
                // the finished row and the exchange that quoted it was
                // compacted) cannot reopen it; only a live row can.
                let rendered_complete = response
                    .state
                    .as_ref()
                    .is_some_and(|(_, state)| state == RESPONSE_STATE_COMPLETE)
                    && response.guidance.as_ref().is_some_and(|(_, guidance)| {
                        managed_form(RESPONSE_STATE_COMPLETE, guidance)
                    });
                response
                    .items
                    .iter()
                    .zip(answered)
                    .map(|(item, answered)| {
                        // Rule 5 (`#answeredentry`): a struck, finished answer
                        // under any entry that lists the item.
                        if item.struck
                            || *answered == Some(EntryStatus::Done)
                            || item.span.clone().any(|line| {
                                node_at(line).is_some_and(|index| tree.nodes[index].closed)
                            })
                        {
                            return true;
                        }
                        let matches = followups
                            .iter()
                            .filter(|(key, _, _)| item.held_by_row_key(key))
                            .map(|(_, state, _)| *state)
                            .collect::<Vec<_>>();
                        if !matches.contains(&FollowupRow::Live)
                            && (matches.contains(&FollowupRow::Struck)
                                || matches.contains(&FollowupRow::Quoted))
                        {
                            return true;
                        }
                        if rendered_complete && matches.is_empty() {
                            return true;
                        }
                        // `#treefinish`: rule 4, delegation. A live follow-up row
                        // in another top-level tree carries the item; this tree
                        // no longer holds it.
                        if followups.iter().any(|(key, state, line)| {
                            item.held_by_row_key(key)
                                && *state == FollowupRow::Live
                                && line.is_some_and(|line| {
                                    own_tree.as_ref().is_none_or(|own| !own.contains(&line))
                                })
                        }) {
                            return true;
                        }
                        // `#selfrepaircleanup`: an operator ask to clean up
                        // agent-doc's own artifacts is agent-doc's repair, not
                        // operator work, unless a live row still tracks it.
                        if !matches.contains(&FollowupRow::Live)
                            && crate::self_repair::is_self_repair_cleanup_item(&item.raw)
                        {
                            return true;
                        }
                        item.agent
                            && (item.span.end.max(item.line + 1)..response.block.end).any(|line| {
                                !in_item_span(line)
                                    && node_at(line).is_some_and(|index| tree.nodes[index].closed)
                            })
                    })
                    .collect()
            })
            .collect();

    let mut edits: Vec<(std::ops::Range<usize>, String)> = Vec::new();
    let mut changed = 0;
    let mut state_changed = false;
    for index in managed {
        let response = &responses[index];
        let scope = response.scope.clone();
        // `#answeredentry`: what each existing entry's answer says.
        let answers: Vec<(String, EntryStatus, std::ops::Range<usize>)> = response
            .remaining_entries
            .iter()
            .filter(|entry| !entry.children.is_empty())
            .map(|entry| {
                (
                    entry.key.clone(),
                    entry_answer_status(&lines, &tree.nodes, &responses, entry),
                    entry.children.clone(),
                )
            })
            .collect();
        let answer_of = |key: &str| {
            answers
                .iter()
                .find(|(answer_key, _, _)| answer_key == key)
                .map(|(_, status, children)| (*status, children.clone()))
        };
        let answer_spans: Vec<std::ops::Range<usize>> = answers
            .iter()
            .map(|(_, _, children)| children.clone())
            .collect();
        let mut entries: Vec<Entry> = Vec::new();
        let mut answered_done: Vec<String> = Vec::new();
        let mut used_answers: Vec<String> = Vec::new();
        // An open entry, or a done one kept for its answer.
        let push_entry = |mut entry: Entry,
                          entries: &mut Vec<Entry>,
                          used_answers: &mut Vec<String>,
                          answered_done: &mut Vec<String>| {
            let key = entry.key();
            if let Some((status, children)) = answer_of(&key) {
                used_answers.push(key.clone());
                entry.children = Some(children);
                if status != EntryStatus::Open {
                    entry.status = status;
                }
                if status == EntryStatus::Done {
                    answered_done.push(key);
                }
            }
            entries.push(entry);
        };
        let mut listed_keys: Vec<String> = Vec::new();
        // `#remainingstrike`: the listed items themselves, so a follow-up row
        // quoting a multi-line item's joined text is recognized as its row.
        let mut listed_items: Vec<&ActionItem> = Vec::new();
        let mut covered: Vec<std::ops::Range<usize>> = answer_spans.clone();
        // A response that says it is complete by another rule keeps its
        // word: its items are neither listed nor counted open.
        let keeps_its_word = |other_index: usize, other: &ResponseBlock| {
            other_index != index
                && other
                    .state
                    .as_ref()
                    .is_some_and(|(_, state)| state == RESPONSE_STATE_COMPLETE)
                && !other
                    .guidance
                    .as_ref()
                    .is_some_and(|(_, guidance)| managed_form(RESPONSE_STATE_COMPLETE, guidance))
                && !reclaimed_historical_blocker(other)
        };
        for (other_index, other) in responses.iter().enumerate() {
            if other_index != index && !scope.contains(&other.line) {
                continue;
            }
            if keeps_its_word(other_index, other) {
                // A response that says it is complete by another rule keeps
                // its word; only this pass's own Complete is recomputed.
                continue;
            }
            for ((item, done), answered) in other
                .items
                .iter()
                .zip(&resolved[other_index])
                .zip(&answered[other_index])
            {
                if listed_keys.contains(&item.key) {
                    continue;
                }
                let mut entry = Entry::new(item.line, item.owner.clone(), item.text.clone());
                if *done {
                    // A resolved item keeps only an answer written under its
                    // entry, or, answered under another copy of its entry
                    // (`#answeredentry`), a bare `✅` entry, so this list
                    // says what the answered copy says.
                    let own_answer = answer_of(&entry.key()).is_some();
                    if own_answer || *answered == Some(EntryStatus::Done) {
                        listed_keys.push(item.key.clone());
                        listed_items.push(item);
                        entry.status = EntryStatus::Done;
                        push_entry(entry, &mut entries, &mut used_answers, &mut answered_done);
                    }
                    continue;
                }
                if *answered == Some(EntryStatus::Working) {
                    // Answered under another copy and still being worked:
                    // agent work here too, never the operator's.
                    entry.status = EntryStatus::Working;
                }
                listed_keys.push(item.key.clone());
                listed_items.push(item);
                covered.push(item.span.clone());
                push_entry(entry, &mut entries, &mut used_answers, &mut answered_done);
            }
        }
        let mut open_lines: Vec<usize> = scope.clone().collect();
        if let Some(parent) = response.parent {
            open_lines.insert(0, parent);
        }
        for line in open_lines {
            let Some(node) = node_at(line) else {
                continue;
            };
            if covered.iter().any(|span| span.contains(&line)) {
                continue;
            }
            let row = &tree.nodes[node];
            let plain = plain_text(&row.full_text);
            if followup_row_action_item(&plain).is_some_and(|row_item| {
                let row_key = item_key(row_item);
                listed_items
                    .iter()
                    .any(|item| item.held_by_row_key(&row_key))
            }) {
                continue;
            }
            let (owner, text) = open_row_entry(row);
            let mut entry = Entry::new(line, owner, text);
            if !crate::queue_tree::row_keeps_tree_alive(&tree, node) {
                // A resolved row keeps only an answer written under its
                // entry, in the row's place.
                let key = entry.key();
                if row.state == QueueNodeState::Group
                    || used_answers.contains(&key)
                    || answer_of(&key).is_none()
                {
                    continue;
                }
                entry.status = EntryStatus::Done;
            }
            push_entry(entry, &mut entries, &mut used_answers, &mut answered_done);
        }
        // An answered entry whose item or row is gone keeps its answer.
        for entry in &response.remaining_entries {
            if entry.children.is_empty() || used_answers.contains(&entry.key) {
                continue;
            }
            let status = match entry_answer_status(&lines, &tree.nodes, &responses, entry) {
                EntryStatus::Working => EntryStatus::Working,
                _ => EntryStatus::Done,
            };
            let label = existing_entry_key(lines[entry.line].text);
            let owner = label
                .split_once(':')
                .map_or_else(|| "operator".to_string(), |(owner, _)| owner.to_string());
            entries.push(Entry {
                line: entry.line,
                owner,
                text: label.clone(),
                label,
                status,
                children: Some(entry.children.clone()),
            });
        }
        entries.sort_by_key(|entry| entry.line);
        let kept_done = entries
            .iter()
            .filter(|entry| entry.status == EntryStatus::Done)
            .count();
        let open = entries.len() - kept_done;

        // `#donetrack`: every action item (once per key) and queue row in
        // scope, done or not, for the tally.
        let mut tally_keys: Vec<String> = Vec::new();
        let mut tally_items: Vec<&ActionItem> = Vec::new();
        let mut item_spans: Vec<std::ops::Range<usize>> = answer_spans.clone();
        let mut total = 0usize;
        let mut done = 0usize;
        for (other_index, other) in responses.iter().enumerate() {
            if other_index != index && !scope.contains(&other.line) {
                continue;
            }
            for (item, resolved_item) in other.items.iter().zip(&resolved[other_index]) {
                item_spans.push(item.line..item.span.end.max(item.line + 1));
                if tally_keys.contains(&item.key) {
                    continue;
                }
                tally_keys.push(item.key.clone());
                tally_items.push(item);
                total += 1;
                let key = entry_key(&format!(
                    "{}: {}",
                    item.owner,
                    short_imperative(&item.text, ENTRY_TEXT_LIMIT)
                ));
                done += usize::from(
                    *resolved_item
                        || answered_done.contains(&key)
                        || keeps_its_word(other_index, other),
                );
            }
        }
        let mut row_lines: Vec<usize> = scope.clone().collect();
        if let Some(parent) = response.parent {
            row_lines.insert(0, parent);
        }
        for line in row_lines {
            let Some(node) = node_at(line) else {
                continue;
            };
            let row = &tree.nodes[node];
            if row.state == QueueNodeState::Group
                || item_spans.iter().any(|span| span.contains(&line))
                || followup_row_action_item(&plain_text(&row.full_text)).is_some_and(|row_item| {
                    let row_key = item_key(row_item);
                    tally_items
                        .iter()
                        .any(|item| item.held_by_row_key(&row_key))
                })
            {
                continue;
            }
            if row.closed || row.resolution.is_some() {
                total += 1;
                done += 1;
            } else if crate::queue_tree::row_keeps_tree_alive(&tree, node) {
                total += 1;
                let (owner, text) = open_row_entry(row);
                if answered_done.contains(&Entry::new(line, owner, text).key()) {
                    done += 1;
                }
            }
        }
        let yours = entries.iter().filter(|entry| entry.yours()).count();
        let agent_open = open - yours;
        // An entry the tally did not see (an open parent row folded into an
        // item) still counts as open work.
        let total = total.max(done + open);
        // The Remaining list decides what is open, and the State follows it;
        // so does the count: an empty list never sits beside `✅ 4/5`.
        let done = if open == 0 { total } else { done };
        let tally = tally(done, total, agent_open, yours);

        let (state_range, state) = response.state.clone().expect("managed has a state");
        let (guidance_range, guidance) = response.guidance.clone().expect("managed has guidance");
        let render =
            |entries: &[Entry]| render_remaining(entries, response.detail_indent, document, &lines);
        let (want_state, want_guidance, want_remaining) = if open == 0 {
            // `#treefinish`: the root's response carries the tree's
            // indicator; a nested row's response is only its tally.
            let guidance = match response.parent.and_then(node_at) {
                Some(node)
                    if tree.nodes[node].depth == 0
                        && crate::queue_tree::row_closure(&tree, node)
                            .is_some_and(|closure| closure.subtree_closed()) =>
                {
                    format!("{tally} {NOTHING_REMAINS_ROW_GUIDANCE}")
                }
                Some(_) => tally.clone(),
                None => format!("{tally} {NOTHING_REMAINS_RESPONSE_GUIDANCE}"),
            };
            // `#answeredentry`: answers stay, under their done entries.
            let kept = (kept_done > 0).then(|| render(&entries));
            (RESPONSE_STATE_COMPLETE, guidance, kept)
        } else if agent_open == 0 {
            // Only the operator can finish it: say exactly what to do.
            let what = if yours == 1 {
                let first = entries
                    .iter()
                    .find(|entry| entry.yours())
                    .expect("one entry is yours");
                let text = short_imperative(&first.text, ENTRY_TEXT_LIMIT);
                let text = text.trim_end_matches(['.', ' ']);
                format!("{ONLY_YOU_GUIDANCE_LEAD}{text}. Strike or answer its row when done.")
            } else {
                format!(
                    "{ONLY_YOU_GUIDANCE_LEAD}{yours} items for you, listed under Remaining. Strike or answer each row when done."
                )
            };
            (
                RESPONSE_STATE_WAITING_ON_OPERATOR,
                format!("{tally} {what}"),
                Some(render(&entries)),
            )
        } else {
            (
                RESPONSE_STATE_FOLLOW_UP,
                format!("{tally} {}", remaining_guidance(open)),
                Some(render(&entries)),
            )
        };
        let mut response_edits = Vec::new();
        if state != want_state {
            state_changed = true;
            response_edits.push((state_range, want_state.to_string()));
        }
        if guidance != want_guidance {
            response_edits.push((guidance_range, want_guidance));
        }
        match (&response.remaining, want_remaining) {
            (Some((range, _)), Some(want)) => {
                if document[range.clone()] != *want {
                    response_edits.push((range.clone(), want));
                }
            }
            (Some((range, _)), None) => response_edits.push((range.clone(), String::new())),
            (None, Some(want)) => {
                let at = lines[response.state_line.expect("managed has a state line")].start;
                response_edits.push((at..at, want));
            }
            (None, None) => {}
        }
        if !response_edits.is_empty() {
            changed += 1;
            edits.extend(response_edits);
        }
    }
    // `#actionitemidentity`: strike complete action items, and drop a stale
    // strike on the row identity when that does not turn it back into a leaf.
    let identity = identity_edits(document, &lines, &responses, &resolved, &tree, node_at);
    if identity.parent_unstuck {
        state_changed = true;
    }
    if !identity.edits.is_empty() {
        // A response whose State already changed is counted above. Count the
        // identity edit on its own only when it is the pass's only change.
        if changed == 0 {
            changed = 1;
        }
        edits.extend(identity.edits);
    }
    if edits.is_empty() {
        return None;
    }
    let (out, deferred) = apply_disjoint_edits(document, edits);
    Some((out, changed, deferred || state_changed))
}

/// Edits that keep a queue row's identity and its **Action items** together.
struct IdentityEdits {
    edits: Vec<(std::ops::Range<usize>, String)>,
    /// A struck row lost its wrapper, so the next pass must recompute its tally.
    parent_unstuck: bool,
}

/// `#actionitemidentity`: strike each resolved action item, and drop a stale
/// strike on its queue row.
///
/// The row identity is the list line without its outer strike wrapper —
/// indentation plus the work text, including the `[#q-…]` — the same split as
/// `strike_row_identity` (`#dupstrike`). The wrapper comes off only when an
/// action item is still open and no follow-up row carries it, and a nested
/// queue row keeps the unstruck row from becoming a leaf that would be
/// dispatched again. A follow-up row keeps its strike: that strike is the
/// moved item's own completion (`#followupmovedstate`), not a stale wrapper
/// on a different identity. A row with no action items is left as it is. This
/// pass does not strike a row whose items are all resolved; finishing that
/// tree belongs to `strike_finished_trees`.
fn identity_edits(
    document: &str,
    lines: &[Line<'_>],
    responses: &[ResponseBlock],
    resolved: &[Vec<bool>],
    tree: &QueueTree,
    node_at: impl Fn(usize) -> Option<usize>,
) -> IdentityEdits {
    let mut edits = Vec::new();
    let mut struck_lines = std::collections::HashSet::new();
    for (response, flags) in responses.iter().zip(resolved) {
        for (item, done) in response.items.iter().zip(flags) {
            if !done || item.struck || !struck_lines.insert(item.line) {
                continue;
            }
            let Some(line) = lines.get(item.line) else {
                continue;
            };
            let raw = &document[line.start..line.end];
            let Some(next) = strike_detail_line(raw) else {
                continue;
            };
            if next != raw {
                edits.push((line.start..line.end, next));
            }
        }
    }

    let followups = followup_rows(document, tree);
    let mut parent_unstuck = false;
    let mut seen_parents = std::collections::HashSet::new();
    for response in responses {
        let Some(parent) = response.parent else {
            continue;
        };
        if !seen_parents.insert(parent) {
            continue;
        }
        let Some(node_index) = node_at(parent) else {
            continue;
        };
        let node = &tree.nodes[node_index];
        if !node.closed
            || node.waiting_item
            || followup_row_action_item(&plain_text(&node.full_text)).is_some()
            || matches!(
                node.state,
                QueueNodeState::Running
                    | QueueNodeState::NeedsIntegration
                    | QueueNodeState::Lost
                    | QueueNodeState::Reconciling
            )
        {
            continue;
        }
        let mut bare_unresolved = false;
        let mut saw_item = false;
        for (other, flags) in responses.iter().zip(resolved) {
            if other.parent != Some(parent) {
                continue;
            }
            for (item, done) in other.items.iter().zip(flags) {
                saw_item = true;
                if !done
                    && !followups
                        .iter()
                        .any(|(key, _, _)| item.held_by_row_key(key))
                {
                    bare_unresolved = true;
                }
            }
        }
        if !saw_item || !bare_unresolved {
            continue;
        }
        let nested = tree.nodes.iter().any(|other| {
            other.line > node.line && other.line <= node.end_line && other.depth > node.depth
        });
        if !nested {
            continue;
        }
        let Some(line) = lines.get(parent) else {
            continue;
        };
        let raw = &document[line.start..line.end];
        let Some(next) = unstrike_list_line(raw) else {
            continue;
        };
        if next != raw {
            edits.push((line.start..line.end, next));
            parent_unstuck = true;
        }
    }
    IdentityEdits {
        edits,
        parent_unstuck,
    }
}

/// `indent`, the text after `- `, and the line ending of one document line.
fn list_line_parts(raw: &str) -> Option<(&str, &str, &str)> {
    let (body, ending) = if let Some(body) = raw.strip_suffix("\r\n") {
        (body, "\r\n")
    } else if let Some(body) = raw.strip_suffix('\n') {
        (body, "\n")
    } else {
        (raw, "")
    };
    let body = body.trim_end_matches([' ', '\t']);
    let indent_len = body.len() - body.trim_start_matches([' ', '\t']).len();
    let (indent, rest) = body.split_at(indent_len);
    let after = rest.strip_prefix("- ")?;
    Some((indent, after, ending))
}

/// Strike one action-item line, leaving the response-detail marker outside
/// the wrapper: `- ~~work~~ <!-- agent-doc:response-detail -->`.
fn strike_detail_line(raw: &str) -> Option<String> {
    let (indent, after, ending) = list_line_parts(raw)?;
    if after.trim_start().starts_with("~~") {
        return None;
    }
    let work = after.strip_suffix(RESPONSE_DETAIL_MARKER)?.trim_end();
    if work.is_empty() {
        return None;
    }
    Some(format!(
        "{indent}- ~~{work}~~ {RESPONSE_DETAIL_MARKER}{ending}"
    ))
}

/// The inner text of a struck list body (`~~text~~` or
/// `~~text~~ — auto-struck: …`). `None` when `body` is not struck.
fn split_struck_work(body: &str) -> Option<&str> {
    let rest = body.strip_prefix("~~")?;
    if let Some(inner) = rest.strip_suffix("~~") {
        let inner = inner.trim();
        if !inner.is_empty() {
            return Some(inner);
        }
    }
    let needle = format!("~~{STRUCK_ANNOTATION_SEPARATOR}");
    let close = rest.find(&needle)?;
    let inner = rest[..close].trim();
    (!inner.is_empty()).then_some(inner)
}

/// Drop one outer strike wrapper from a list row. The indentation, an
/// optional `### ` heading outside the wrapper, and the inner identity text
/// stay. An auto-struck note outside the wrapper is dropped with it.
fn unstrike_list_line(raw: &str) -> Option<String> {
    let (indent, after, ending) = list_line_parts(raw)?;
    let (lead, work) = after
        .strip_prefix("### ")
        .map_or(("", after), |rest| ("### ", rest));
    let inner = split_struck_work(work.trim())?;
    Some(format!("{indent}- {lead}{inner}{ending}"))
}

/// `#remainingstrike`: a struck row whose response would be the only place
/// an operator-owned action item is written down.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuriedOperatorItems {
    /// The struck row, as it reads in the queue.
    pub row: String,
    /// Each open operator-owned action item no queue row tracks, as written.
    pub items: Vec<String>,
}

/// `#remainingstrike`: the rows a strike from `before` to `after` would close
/// while their response still owes the operator an action item that no queue
/// row tracks.
///
/// `queue report-complete` turns each action item into its own follow-up row
/// (`#workerresponsestructure`), and the strike that follows closes the
/// origin because those rows now carry the work. When an item has no such
/// row (placement was refused, the row was never placed, or the hand-back
/// landed on a row other than the one its follow-up rows name), striking the
/// row leaves the operator's decision only in a closed tree's **Remaining**
/// list, where a `🙋` entry under a struck row reads as finished. Such a
/// strike must refuse until the item has a live row.
///
/// Only responses the strike closes count: a response under a row that was
/// already struck in `before` is not this strike's. An item is tracked when a
/// follow-up row for it exists in any state (live or struck in a queue, or
/// quoted in `agent:exchange`), when it is struck or answered by a struck row
/// nested under it, or when it is an agent-doc self-repair cleanup item. A
/// response that says `Complete.` keeps its word.
pub fn struck_responses_burying_operator_items(
    before: &str,
    after: &str,
) -> Vec<BuriedOperatorItems> {
    if !after.contains("**Response [#r-") {
        return Vec::new();
    }
    let struck_response_headers = |document: &str| -> Vec<String> {
        let lines = document_lines(document);
        let Some(responses) = queue_responses(document, &lines) else {
            return Vec::new();
        };
        let Ok(tree) = crate::queue_tree::queue_tree(
            document,
            &crate::queue_tree::QueueTreeOptions::default(),
        ) else {
            return Vec::new();
        };
        responses
            .iter()
            .filter(|response| {
                response.parent.is_some_and(|parent| {
                    tree.nodes
                        .iter()
                        .any(|node| node.line == parent + 1 && node.closed)
                })
            })
            .map(|response| lines[response.line].text.to_string())
            .collect()
    };
    let already_struck = struck_response_headers(before);
    let lines = document_lines(after);
    let Some(responses) = queue_responses(after, &lines) else {
        return Vec::new();
    };
    let Ok(tree) =
        crate::queue_tree::queue_tree(after, &crate::queue_tree::QueueTreeOptions::default())
    else {
        return Vec::new();
    };
    let node_at = |line: usize| tree.nodes.iter().position(|node| node.line == line + 1);
    let followups = followup_rows(after, &tree);
    let mut buried = Vec::new();
    for response in &responses {
        let Some(parent) = response.parent.and_then(node_at) else {
            continue;
        };
        if !tree.nodes[parent].closed
            || already_struck
                .iter()
                .any(|header| header == lines[response.line].text)
            || response
                .state
                .as_ref()
                .is_some_and(|(_, state)| state == RESPONSE_STATE_COMPLETE)
        {
            continue;
        }
        let items = response
            .items
            .iter()
            .filter(|item| {
                !item.agent
                    && !item.struck
                    && !item
                        .span
                        .clone()
                        .any(|line| node_at(line).is_some_and(|index| tree.nodes[index].closed))
                    && !crate::self_repair::is_self_repair_cleanup_item(&item.raw)
                    && !followups
                        .iter()
                        .any(|(key, _, _)| item.held_by_row_key(key))
            })
            .map(|item| item.raw.clone())
            .collect::<Vec<_>>();
        if !items.is_empty() {
            buried.push(BuriedOperatorItems {
                row: plain_text(&tree.nodes[parent].full_text),
                items,
            });
        }
    }
    buried
}

/// `#answeredentry`: drop a State/Guidance pair this pass rendered once no
/// response owns it any more.
///
/// A torn merge once left a top-level row between a response's Remaining
/// list and its State (`#e107moved`); the column-0 row ended the tree above,
/// so the response's State and Guidance became that row's children. When the
/// operator then deleted the tree above, response and all, the pair stayed
/// under the moved row, out of every response's reach: no sync could
/// recompute it, and its `🙋 3/5 done, 2 yours.` tally was frozen while the
/// rows it counted were long answered. A tally only means something inside
/// its response, so a pair is dropped when:
///
/// - it is in a form this pass rendered ([`managed_form`]), State then
///   Guidance on consecutive lines;
/// - its parent is a queue row, not response structure, and it sits deeper
///   than that row's own children (indent more than the row's plus two): a
///   response's detail row, cut off from its `**Response [#r-…]**` row;
/// - the row above the parent row at the response row's level is not a
///   `**Response [#r-…]**` row that lacks a State of its own: that response
///   still exists, and moving the row back out rejoins the pair with it
///   (`#e107moved`), so the pair is left alone.
///
/// Rows nested beside the pair (follow-up rows) stay. Returns the document
/// and how many pairs were dropped; a second pass changes nothing.
pub fn drop_detached_response_guidance(document: &str) -> Option<(String, usize)> {
    if !document.contains("- **State:** ") || !document.contains("- **Guidance:** ") {
        return None;
    }
    let components = agent_doc_element::element::parse(document).ok()?;
    let lines = document_lines(document);
    let line_of_offset = |offset: usize| lines.partition_point(|line| line.end <= offset);
    let mut drops: Vec<std::ops::Range<usize>> = Vec::new();
    for component in components.iter().filter(|c| c.name == "queue") {
        let first = line_of_offset(component.open_end);
        let limit = line_of_offset(component.close_start).min(lines.len());
        for at in first..limit.saturating_sub(1) {
            let (state_line, guidance_line) = (&lines[at], &lines[at + 1]);
            if guidance_line.indent != state_line.indent {
                continue;
            }
            let (Some((_, state)), Some((_, guidance))) = (
                value_of(document, state_line, "**State:**"),
                value_of(document, guidance_line, "**Guidance:**"),
            ) else {
                continue;
            };
            if !managed_form(&state, &guidance) {
                continue;
            }
            let Some(parent) = (first..at).rev().find(|&index| {
                !lines[index].text.is_empty() && lines[index].indent < state_line.indent
            }) else {
                continue;
            };
            let parent_line = &lines[parent];
            if !parent_line.text.starts_with("- ")
                || parent_line.text.starts_with("- **")
                || state_line.indent <= parent_line.indent + 2
            {
                continue;
            }
            // The response the pair was cut from still exists: leave it for
            // the row to move back out (`#e107moved`).
            let response_indent = state_line.indent - 2;
            let above = (first..parent).rev().find(|&index| {
                !lines[index].text.is_empty() && lines[index].indent <= response_indent
            });
            if let Some(above) = above
                && lines[above].indent == response_indent
                && lines[above].text.starts_with("- **Response [#r-")
                && !lines[above + 1..parent].iter().any(|line| {
                    line.indent == state_line.indent && line.text.starts_with("- **State:** ")
                })
            {
                continue;
            }
            drops.push(state_line.start..guidance_line.end);
        }
    }
    if drops.is_empty() {
        return None;
    }
    let count = drops.len();
    let mut out = document.to_string();
    for range in drops.into_iter().rev() {
        out.replace_range(range, "");
    }
    Some((out, count))
}

#[cfg(test)]
#[path = "response_remaining_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "tally_sync_tests.rs"]
mod tally_sync_tests;

#[cfg(test)]
#[path = "response_remaining_splice_tests.rs"]
mod splice_tests;

#[cfg(test)]
#[path = "response_remaining_ancestor_answer_tests.rs"]
mod ancestor_answer_tests;

#[cfg(test)]
#[path = "response_remaining_live_fixed_point_tests.rs"]
mod live_fixed_point_tests;
