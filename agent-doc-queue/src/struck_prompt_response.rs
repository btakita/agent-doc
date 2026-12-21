//! `#strucknoresponse`: a struck operator prompt always carries its answer.
//!
//! The operator reads a struck queue row as "the agent handled this". When a
//! pass strikes an operator prompt and writes nothing beneath it, a question
//! the operator typed reads as answered while nobody answered it. Live
//! 2026-11-22 (haiven-dev `tasks/sdk/sdk-dev.md`): the `#qftbklgstrike`
//! semantic strike buried an operator's follow-up question `Is this done?`
//! (typed under a 🙋 decision row) as "completed by" an unrelated done item
//! from another document, and the operator's decision answer `Apache-2.0`
//! (typed under a license question) as "completed by" an unrelated id whose
//! archived continuation happened to mention Apache-2.0. A third operator
//! question sat struck with no response at all, so the tree glyph pass offered
//! it for deletion.
//!
//! This module owns the shared pieces:
//!
//! - [`is_operator_reply_shape`]: a question or a short decision answer. Such
//!   a row is a reply to someone, never a restatement of finished work, so no
//!   lexical completion match may strike it.
//! - [`abbreviated_strike_response_lines`]: the abbreviated response tree a
//!   binary strike writes under the row it strikes, so a strike is never bare.
//! - [`unanswered_struck_prompt_rows`]: struck rows already in a document that
//!   break the rule. A `#qftbklgstrike` strike of an operator reply is
//!   reported, never rewritten: un-striking restores operator text from a
//!   guess about who struck it. A single-line struck question with nothing
//!   beneath it is repaired by [`repair_unanswered_struck_questions`]: a
//!   response tree that records the gap, with no `**State:**` line, and an
//!   exchange record carrying its id. The missing State neither answers the
//!   question nor freezes or closes its parent gate.
//!
//! This module is pure: document text in, values out.

use crate::document_queue::{QueueEntry, QueuePrompt};

/// The `#qftbklgstrike` note baked inside a semantic strike.
pub const SEMANTIC_STRIKE_MARKER: &str = "(#qftbklgstrike)";

/// Fewer content words than this makes a row a short answer, not a task.
const MIN_TASK_CONTENT_WORDS: usize = 4;

/// Text of a queue row with the binary-owned decorations removed: attempt
/// projection, tree glyphs, the strike wrapper, a baked `— auto-struck:` note,
/// and trailing `[#…]` ids.
pub fn row_prose(text: &str) -> String {
    let mut body = agent_doc_element_queue::strip_attempt_projection_prefix(text.trim())
        .trim()
        .to_string();
    if let Some(inner) = body
        .strip_prefix("~~")
        .and_then(|rest| rest.strip_suffix("~~"))
    {
        body = inner.trim().to_string();
    }
    for glyph in ["🗑\u{fe0f} ", "🗑 ", "🔒 "] {
        if let Some(rest) = body.strip_prefix(glyph) {
            body = rest.trim_start().to_string();
        }
    }
    if let Some(at) = body.find(" — auto-struck:") {
        body.truncate(at);
    }
    let mut body = body.trim_end().to_string();
    // Trailing reserved ids (`[#q-…]`, `[operator-verify]`) are not prose.
    loop {
        let trimmed = body.trim_end();
        let Some(open) = trimmed.rfind('[') else {
            break;
        };
        if !trimmed.ends_with(']') || trimmed[open..].contains(' ') {
            break;
        }
        body = trimmed[..open].trim_end().to_string();
    }
    body
}

/// Whether the row's prose asks a question.
///
/// A `?` that ends a sentence counts, including when more prose follows it
/// (`Will the release include private IP? It should not.`). A `?` inside a
/// code span or a URL query does not (`reply_is_question`).
pub fn is_question(text: &str) -> bool {
    crate::gate_reply::reply_is_question(&row_prose(text))
}

/// Content words: alphanumeric runs of two or more characters.
fn content_words(text: &str) -> usize {
    text.split(|ch: char| !ch.is_alphanumeric())
        .filter(|word| word.chars().count() >= 2)
        .count()
}

/// `#strucknoresponse`: a question, or a short decision answer
/// (`Apache-2.0`, `yes`, `0.1.0-preview.2`). Such a row answers or asks
/// someone; it never restates finished work, so a lexical completion match
/// must not strike it.
pub fn is_operator_reply_shape(text: &str) -> bool {
    let prose = row_prose(text);
    prose.trim_end().ends_with('?') || content_words(&prose) < MIN_TASK_CONTENT_WORDS
}

/// Deterministic public response id for a binary strike of `row_text`.
///
/// `#strucknoresponse`: the id hashes the row's identity, so the retired
/// open-work count token (`(2 decisions, 1 action)`, `#looseends`) never
/// changes it. Earlier binaries rendered that token; preflight now removes it
/// (`#looseends`), and the operator may delete it, so a row hashes the
/// same with or without it. A row without a token hashes exactly as before.
pub fn strike_response_id(row_text: &str) -> String {
    raw_strike_response_id(&without_open_count_token(row_text))
}

/// Summary of the tree the `#qheadresidue` strike writes under a free-text
/// head that a committed exchange echo answered.
pub const ECHO_STRIKE_SUMMARY: &str = "Answered by a committed exchange echo of this row.";

/// Whether `response_id` (`[#r-…]` or bare `r-…`) is the id a binary strike
/// of `row_text` mints, with or without its open-work count token.
pub fn is_strike_response_id_for_row(row_text: &str, response_id: &str) -> bool {
    let bare = response_id
        .strip_prefix("[#")
        .and_then(|id| id.strip_suffix(']'))
        .unwrap_or(response_id);
    bare == strike_response_id(row_text) || bare == raw_strike_response_id(row_text)
}

/// `#exchangeresponseid`: the Summary of an abbreviated strike tree
/// ([`abbreviated_strike_response_lines`]) given its body lines (relative
/// indent kept, Guidance left out): exactly a `**Summary:**` row followed by
/// `**State:** Complete.`, nothing else. `None` for any other shape.
pub fn abbreviated_strike_tree_summary(body_lines: &[String]) -> Option<&str> {
    let [summary, state] = body_lines else {
        return None;
    };
    (state.trim_end() == "- **State:** Complete.")
        .then(|| summary.strip_prefix("- **Summary:** "))
        .flatten()
        .map(str::trim)
        .filter(|summary| !summary.is_empty())
}

/// The id [`strike_response_id`] gave before it ignored the open-work count
/// token: the hash of the row text as written, token included. Strike trees
/// in existing documents carry it.
fn raw_strike_response_id(row_text: &str) -> String {
    let hash = agent_doc_hash::content_hash(&format!("strike-response:{}", row_text.trim()));
    format!("r-{}", &hash[..12])
}

/// `row_text` (one queue row's text, without its list marker) with its
/// open-work count token removed. A struck row, or a row without a token,
/// comes back unchanged.
fn without_open_count_token(row_text: &str) -> String {
    let trimmed = row_text.trim();
    crate::open_count::line_without_open_count(&format!("- {trimmed}"))
        .and_then(|line| line.strip_prefix("- ").map(str::to_string))
        .unwrap_or_else(|| trimmed.to_string())
}

/// `#strucknoresponse`: whether the row at `entries[index]` already carries
/// the abbreviated response a strike of `row_text` writes: a direct-child
/// `**Response [#r-…]**` tree whose id is the row's strike id (with or
/// without its open-work count token), or whose Summary is `summary`.
///
/// Live 2026-12-20 (`tasks/agent-doc/agent-doc-bugs.md`, `[#q-da4cecac6814]`):
/// the `#qheadresidue` strike wrote its tree under a row whose struck
/// heading a later write then lost, so the row read live again with the
/// tree still under it. The next preflight struck it again and wrote a
/// second, identical tree, because the count token re-rendered onto the
/// heading made the row text (and so the id) the same. A strike that finds
/// its tree already in place writes only the strike.
pub fn row_carries_strike_response(
    entries: &[QueueEntry],
    index: usize,
    row_text: &str,
    summary: &str,
) -> bool {
    let Some(row) = entries.get(index).and_then(prompt_of) else {
        return false;
    };
    let row_indent = row.indent;
    let ids = [
        format!("[#{}]", strike_response_id(row_text)),
        format!("[#{}]", raw_strike_response_id(row_text)),
    ];
    let summary = summary.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut in_response = false;
    for entry in &entries[index + 1..] {
        let line = match entry {
            QueueEntry::Freeform(line) => line,
            QueueEntry::Prompt(prompt) | QueueEntry::Completed(prompt) => {
                if prompt.indent <= row_indent {
                    return false;
                }
                in_response = false;
                continue;
            }
            _ => return false,
        };
        if line.trim().is_empty() {
            continue;
        }
        let indent = freeform_indent(line);
        if indent <= row_indent {
            return false;
        }
        let item = line.trim().strip_prefix("- ");
        if indent == row_indent + 2 {
            let id = item
                .and_then(agent_doc_markdown_ast::exchange_tree::response_id_from_lookup_marker);
            if id.is_some_and(|id| ids.iter().any(|own| own == id)) {
                return true;
            }
            in_response = id.is_some();
        } else if in_response
            && indent == row_indent + 4
            && let Some(value) = item.and_then(|item| item.strip_prefix("**Summary:**"))
            && value.split_whitespace().collect::<Vec<_>>().join(" ") == summary
        {
            return true;
        }
    }
    false
}

/// [`abbreviated_strike_response_entries`] for the row at `entries[index]`,
/// or nothing when that row already carries them
/// ([`row_carries_strike_response`], `#strucknoresponse`).
pub fn strike_response_entries_for_row(
    entries: &[QueueEntry],
    index: usize,
    row_text: &str,
    row_indent: usize,
    summary: &str,
) -> Vec<QueueEntry> {
    if row_carries_strike_response(entries, index, row_text, summary) {
        return Vec::new();
    }
    abbreviated_strike_response_entries(row_text, row_indent, summary)
}

/// `#strucknoresponse`: the abbreviated response tree a binary strike writes
/// under the row it strikes, one line each, indented under `row_indent`:
///
/// ```text
///   - **Response [#r-…]**
///     - **Summary:** <summary>
///     - **State:** Complete.
/// ```
pub fn abbreviated_strike_response_lines(
    row_text: &str,
    row_indent: usize,
    summary: &str,
) -> Vec<String> {
    let pad = " ".repeat(row_indent + 2);
    let summary = summary.split_whitespace().collect::<Vec<_>>().join(" ");
    vec![
        format!("{pad}- **Response [#{}]**", strike_response_id(row_text)),
        format!("{pad}  - **Summary:** {summary}"),
        format!("{pad}  - **State:** Complete."),
    ]
}

/// Summary of a repaired struck question. It names the gap and does not
/// decide the question. There is no `**State:**` line: `Complete.` would
/// read as the answer, and any other state marks the row `response_open`,
/// which freezes the parent operator gate.
///
/// `#selfcontainedresponse`: the summary says what is missing (no response
/// tree, worker hand-back or completion cell answers the question) and that
/// it is the document that lacks it, so the row reads the same after
/// `agent:exchange` is compacted, instead of only saying that the row has no
/// answer.
pub const QUESTION_GAP_SUMMARY: &str = "No answer is recorded for this question: no response, worker hand-back or completion cell in this document answers it, so there is no pull request, commit or result to show here. The strike does not decide the question. Un-strike the row to ask it again, or write the answer under the row.";

/// The gap summary trees written before [`QUESTION_GAP_SUMMARY`] named what
/// is missing. A pass that recognizes a generated gap tree accepts both.
pub const LEGACY_QUESTION_GAP_SUMMARIES: [&str; 1] = [
    "This struck question has no answer beneath it. The strike does not decide the question. Un-strike the row to ask it again, or write the answer under the row.",
];

/// Whether `summary` is a generated no-answer gap summary, current or legacy.
pub fn is_question_gap_summary(summary: &str) -> bool {
    let summary = summary.trim();
    summary == QUESTION_GAP_SUMMARY || LEGACY_QUESTION_GAP_SUMMARIES.contains(&summary)
}

/// The response tree [`repair_unanswered_struck_questions`] writes under a
/// single-line struck question. No `**State:**` line (see
/// [`QUESTION_GAP_SUMMARY`]).
fn question_gap_response_lines(row_text: &str, row_indent: usize) -> Vec<String> {
    let pad = " ".repeat(row_indent + 2);
    vec![
        format!("{pad}- **Response [#{}]**", strike_response_id(row_text)),
        format!("{pad}  - **Summary:** {QUESTION_GAP_SUMMARY}"),
    ]
}

/// Bytes of the generated no-answer gap tree under the row whose line starts
/// at `line_start`: from the newline that ends the row through the end of the
/// gap's Summary line.
///
/// Only the exact two lines [`repair_unanswered_struck_questions`] writes
/// match (any `[#r-…]` id, since the row's glyphs may have changed since).
/// The Summary may be the current wording or a legacy one
/// ([`is_question_gap_summary`]), so a gap tree an earlier binary wrote into
/// a live document still heals.
/// `None` when the row has no such tree, or when anything is nested inside
/// it, so an operator reply under the gap is never removed.
pub fn generated_question_gap_span(
    document: &str,
    line_start: usize,
) -> Option<std::ops::Range<usize>> {
    let row_end = line_start + document.get(line_start..)?.find('\n')?;
    let row = &document[line_start..row_end];
    let indent = row.len() - row.trim_start_matches(' ').len();
    let pad = " ".repeat(indent + 2);
    let after = &document[row_end + 1..];
    let mut lines = after.split('\n');
    let response = lines.next()?;
    let id = response
        .strip_prefix(&format!("{pad}- **Response [#r-"))?
        .strip_suffix("]**")?;
    if id.len() != 12 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let summary = lines.next()?;
    if !is_question_gap_summary(summary.strip_prefix(&format!("{pad}  - **Summary:** "))?) {
        return None;
    }
    if let Some(next) = lines.find(|line| !line.trim().is_empty()) {
        let next_indent = next.len() - next.trim_start_matches(' ').len();
        if next_indent > indent + 2 {
            return None;
        }
    }
    Some(row_end..row_end + 1 + response.len() + 1 + summary.len())
}

/// The same lines as queue entries, to follow the struck entry.
pub fn abbreviated_strike_response_entries(
    row_text: &str,
    row_indent: usize,
    summary: &str,
) -> Vec<QueueEntry> {
    abbreviated_strike_response_lines(row_text, row_indent, summary)
        .into_iter()
        .map(QueueEntry::Freeform)
        .collect()
}

/// A struck operator row that breaks `#strucknoresponse`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnansweredStruckRow {
    /// 1-based line in the document.
    pub line: usize,
    /// The row as it reads in the document, trimmed.
    pub row: String,
    pub reason: UnansweredStruckReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnansweredStruckReason {
    /// The `#qftbklgstrike` semantic strike struck an operator reply (a nested
    /// row, a question, or a short answer) as completed work.
    SemanticStrikeOfReply,
    /// A struck question with no response, consumed-by or closed-by row.
    QuestionWithoutResponse,
}

impl std::fmt::Display for UnansweredStruckRow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let why = match self.reason {
            UnansweredStruckReason::SemanticStrikeOfReply => {
                "the #qftbklgstrike completion match struck an operator reply as finished work, and no response answers it"
            }
            UnansweredStruckReason::QuestionWithoutResponse => {
                "this struck question has no response beneath it"
            }
        };
        write!(
            f,
            "struck operator prompt has no response (#strucknoresponse): line {} `{}`: {why}. Answer it, or the operator un-strikes it to re-queue it (or deletes it if it no longer applies)",
            self.line, self.row
        )
    }
}

fn prompt_of(entry: &QueueEntry) -> Option<&QueuePrompt> {
    match entry {
        QueueEntry::Prompt(prompt) | QueueEntry::Completed(prompt) => Some(prompt),
        _ => None,
    }
}

fn freeform_indent(line: &str) -> usize {
    line.len() - line.trim_start_matches(' ').len()
}

fn answers_row(line: &str) -> bool {
    let item = line.trim_start();
    let item = item.strip_prefix("- ").unwrap_or(item);
    [
        "**Response [#r-",
        "**Consumed by:**",
        "**Closed by:**",
        "**State:**",
    ]
    .iter()
    .any(|label| item.starts_with(label))
        || agent_doc_markdown_ast::overlay::is_generated_response_structure_row(item)
}

/// Whether the following entries contain an answer nested under the row.
fn has_answer_beneath<'a>(
    entries: impl Iterator<Item = &'a QueueEntry>,
    own_indent: usize,
) -> bool {
    for entry in entries {
        match entry {
            QueueEntry::Freeform(text) => {
                let first = text.lines().next().unwrap_or_default();
                if first.trim().is_empty() {
                    continue;
                }
                if freeform_indent(first) <= own_indent {
                    return false;
                }
                if text.lines().any(answers_row) {
                    return true;
                }
            }
            other => match prompt_of(other) {
                Some(prompt) if prompt.indent > own_indent => {
                    if answers_row(&prompt.text) {
                        return true;
                    }
                }
                _ => return false,
            },
        }
    }
    false
}

/// Struck queue rows that break `#strucknoresponse`, in document order.
pub fn unanswered_struck_prompt_rows(document: &str) -> Vec<UnansweredStruckRow> {
    let Ok(components) = agent_doc_element::element::parse(document) else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    for component in components.iter().filter(|c| c.name == "queue") {
        let body = component.content(document);
        let Ok(entries) = crate::document_queue::parse_spans(body) else {
            continue;
        };
        let body_start_line = document[..component.open_end].matches('\n').count() + 1;
        for (index, (entry, span)) in entries.iter().enumerate() {
            let QueueEntry::Completed(prompt) = entry else {
                continue;
            };
            let semantic = prompt.text.contains(SEMANTIC_STRIKE_MARKER);
            let reason = if semantic && (prompt.indent > 0 || is_operator_reply_shape(&prompt.text))
            {
                UnansweredStruckReason::SemanticStrikeOfReply
            } else if is_question(&prompt.text) {
                UnansweredStruckReason::QuestionWithoutResponse
            } else {
                continue;
            };
            let descendants = entries[index + 1..].iter().map(|(entry, _)| entry);
            if has_answer_beneath(descendants, prompt.indent) {
                continue;
            }
            let first_line = prompt.text.lines().next().unwrap_or_default().trim();
            let offset = body[span.clone()].find(first_line).unwrap_or_default();
            let at = span.start + offset;
            let line = body_start_line + body[..at].matches('\n').count();
            let line_start = body[..at].rfind('\n').map_or(0, |start| start + 1);
            let row = body[line_start..]
                .lines()
                .next()
                .unwrap_or_default()
                .trim()
                .to_string();
            rows.push(UnansweredStruckRow { line, row, reason });
        }
    }
    rows
}

fn line_start_byte(document: &str, line_1based: usize) -> Option<usize> {
    if line_1based == 0 {
        return None;
    }
    if line_1based == 1 {
        return Some(0);
    }
    let mut seen = 1usize;
    for (index, byte) in document.bytes().enumerate() {
        if byte == b'\n' {
            seen += 1;
            if seen == line_1based {
                return Some(index + 1);
            }
        }
    }
    None
}

/// A single list row whose whole text is one struck question.
///
/// A question typed inside a multiline `~~…~~` span, or a `~~~done` fence,
/// is not a row this pass can place a child under.
fn single_line_struck_question(line: &str) -> bool {
    if line.contains("~~~") {
        return false;
    }
    let item = line.trim_start();
    let Some(item) = item.strip_prefix("- ").or_else(|| item.strip_prefix("* ")) else {
        return false;
    };
    let item = item.trim_start();
    let item = item.strip_prefix("### ").unwrap_or(item);
    let Some(inner) = item
        .strip_prefix("~~")
        .and_then(|rest| rest.strip_suffix("~~"))
    else {
        return false;
    };
    !inner.contains('~') && crate::gate_reply::reply_is_question(inner.trim())
}

/// `#strucknoresponse`: give each single-line struck question that has no
/// answer beneath it or a completion cell naming it a response tree and an
/// exchange record.
///
/// The tree's Summary says the strike does not decide the question, and it
/// has no `**State:**` line. `Complete.` would answer the question and let a
/// sibling reply close the parent gate; any other state sets `response_open`
/// and [`crate::gate_reply`] then freezes the whole gate. With no State the
/// row stays a skipped struck child, which is how an answered gate already
/// treats it. A `#qftbklgstrike` strike of an operator reply is left for the
/// report. Returns `None` when there is nothing to change. A second call
/// changes nothing.
pub fn repair_unanswered_struck_questions(document: &str) -> Option<String> {
    let questions: Vec<UnansweredStruckRow> = unanswered_struck_prompt_rows(document)
        .into_iter()
        .filter(|row| row.reason == UnansweredStruckReason::QuestionWithoutResponse)
        .collect();
    if questions.is_empty() {
        return None;
    }
    let with_completion = crate::queue_consume::struck_questions_named_by_completion(document);
    let mut inserts: Vec<(usize, String)> = Vec::new();
    for row in questions {
        let Some(start) = line_start_byte(document, row.line) else {
            continue;
        };
        if with_completion.contains(&start) {
            continue;
        }
        let end = document[start..]
            .find('\n')
            .map_or(document.len(), |at| start + at);
        let line = &document[start..end];
        if !single_line_struck_question(line) {
            continue;
        }
        let indent = line.len() - line.trim_start_matches(' ').len();
        let mut block = String::new();
        for response_line in question_gap_response_lines(&row.row, indent) {
            block.push('\n');
            block.push_str(&response_line);
        }
        inserts.push((end, block));
    }
    if inserts.is_empty() {
        return None;
    }
    inserts.sort_by_key(|(at, _)| std::cmp::Reverse(*at));
    let mut spliced = document.to_string();
    for (at, block) in inserts {
        spliced.insert_str(at, &block);
    }
    Some(
        crate::exchange_response_link::link_response_trees_to_exchange(Some(document), &spliced)
            .map(|linked| linked.document)
            .unwrap_or(spliced),
    )
}

#[cfg(test)]
#[path = "struck_prompt_response_tests.rs"]
mod tests;
