//! Prompt completion pressure (`#promptpressure`).
//!
//! A turn that does not finish the prompt is not done. `/goal` already requeues
//! a hand-back that misses its declared final state. An ordinary prompt uses a
//! narrower gate: a prose blocker (a lead such as "Blocked" with no execution
//! evidence and no review structure) is requeued, and a real blocker is only
//! the review structure below. That structure is hoisted to the front of
//! `agent:review`, which the default template places ahead of `agent:exchange`,
//! so the incomplete work and how to finish it stay in front of the operator.
//! Exchange prose is not that surface. While the review item is open, the
//! named prompt is not drainable, dispatchable, or claimable.

use std::collections::{HashMap, HashSet};

use agent_doc_element::element;
use agent_doc_element_backlog::backlog::{self, PendingItem, PendingListMarker, PendingState};
use agent_doc_element_queue::QueueItemIdentity;

/// Opens a prompt-blocker review block.
pub const OPEN_MARKER: &str = backlog::PROMPT_BLOCKER_OPEN_MARKER;
/// Closes a prompt-blocker review block.
pub const CLOSE_MARKER: &str = backlog::PROMPT_BLOCKER_CLOSE_MARKER;
const EXTERNAL_HOLD_PREFIX: &str = "<!-- agent-doc:blocked_until_evidence_hash_changes=";

/// The incomplete work, the step that finishes it, and the queue prompt it holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptBlocker {
    /// Review item id. Worker-supplied when present, otherwise derived.
    pub id: String,
    /// One line naming the incomplete work.
    pub incomplete: String,
    /// The exact step that finishes the work.
    pub complete_by: String,
    /// The queue prompt this blocker holds open.
    pub prompt: String,
    /// A concrete external observation whose change permits another attempt.
    pub evidence: Option<String>,
}

impl PromptBlocker {
    /// `#blockerreportterminal`: a review holds its row by work id. An
    /// external hold compares claim identities. A legacy hold compares the
    /// normalized prompt text, and also the work id when the prompt names
    /// tracked work: a row `do [#id]: note` is the same work as a review
    /// `**Prompt:** do [#id]`.
    pub fn matches_prompt(&self, head: &str) -> bool {
        // A row's binary-owned lifecycle and `[#owner#generation]` projection
        // is not part of its work text.
        let head = &agent_doc_document::queue_projection::strip_in_progress_marker(head);
        if self.evidence.is_some() {
            crate::queue_claim::claim_identity(&self.prompt)
                == crate::queue_claim::claim_identity(head)
        } else {
            normalize_prompt_text(&self.prompt) == normalize_prompt_text(head)
                || same_tracked_work(&self.prompt, head)
        }
    }

    /// Bind a worker-supplied external blocker to the actual claimed row.
    pub fn bind_external_hold(&mut self, head: &str) {
        let identity = match crate::queue_claim::claim_identity(head) {
            agent_doc_element_queue::QueueItemIdentity::Id(id) => format!("id:{id}"),
            agent_doc_element_queue::QueueItemIdentity::FreeText(text) => format!("text:{text}"),
        };
        self.id = format!("prompt-blocker-{}", short_hash(&identity));
        self.prompt = one_line(head);
    }
}

/// Parse one prompt-blocker review structure from a worker hand-back.
///
/// The structure is the marker pair plus a gated item whose continuation
/// carries `**Complete by:**` and `**Prompt:**`. Anything else is not a blocker.
pub fn parse_prompt_blocker(text: &str) -> Option<PromptBlocker> {
    let block = prompt_blocker_blocks(text).next()?;
    parse_blocker_body(&block[OPEN_MARKER.len()..block.len() - CLOSE_MARKER.len()])
}

pub(crate) fn prompt_blocker_blocks(text: &str) -> impl Iterator<Item = &str> {
    text.split_inclusive(CLOSE_MARKER).filter_map(|part| {
        let start = part.strip_suffix(CLOSE_MARKER)?.find(OPEN_MARKER)?;
        Some(&part[start..])
    })
}

/// True when `text` carries a complete prompt-blocker review structure.
pub fn response_contains_prompt_blocker(text: &str) -> bool {
    parse_prompt_blocker(text).is_some()
}

/// The one exchange line that points at the review item.
///
/// The essay stays out of `agent:exchange`. This sentence names the review id,
/// the incomplete work, and how to finish it.
pub fn exchange_pointer(blocker: &PromptBlocker) -> String {
    format!(
        "Blocked. The incomplete work is review #{}: {}. Complete by: {}.",
        blocker.id,
        one_line(&blocker.incomplete),
        one_line(&blocker.complete_by)
    )
}

/// True when `text` is a prose blocker that must not count as completing the prompt.
///
/// A review structure, the exchange pointer, and any response that already
/// carries execution evidence are not prose blockers. The lead is narrow on
/// purpose: words such as "error" or "missing" elsewhere in a finished
/// hand-back do not qualify.
pub fn prose_blocker_needs_pressure(text: &str) -> bool {
    if response_contains_prompt_blocker(text) || has_execution_evidence(text) {
        return false;
    }
    match first_substantive_line(text) {
        Some(line) if is_exchange_pointer_line(line) => false,
        Some(line) if is_blocker_lead(line) => true,
        _ => has_blocked_section(text),
    }
}

/// `#closepressure`: `head` requires a pull request this turn creates.
///
/// True when the work text, after lifecycle markers, a `[#q-…]` id, and an
/// optional leading `repo:` label, asks to open or create a pull request, or
/// starts with `Setup` / `Set up` and names a workflow, a pull request, or a
/// merge. A question is not that requirement.
pub fn head_requires_created_pull_request(head: &str) -> bool {
    let prose = task_prose(head);
    if prose.is_empty() || task_prose_is_question(&prose) {
        return false;
    }
    let lower = prose.to_ascii_lowercase();
    if EXPLICIT_PULL_REQUEST_REQUESTS
        .iter()
        .any(|phrase| contains_unquoted_request(&lower, phrase))
    {
        return true;
    }
    let starts_setup = lower.starts_with("setup ") || lower.starts_with("set up ");
    starts_setup
        && (contains_ascii_word(&lower, "workflow")
            || contains_ascii_phrase(&lower, "pull request")
            || contains_ascii_word(&lower, "merge"))
}

/// `#closepressure`: `text` shows a pull request this turn opened.
///
/// A URL described as already existing, or a verb that is not immediately
/// before the URL (`that workflow opened is https://…`), is a citation of
/// another pull request, not this receipt.
pub fn response_shows_created_pull_request(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    creation_verb_then_pull_url(&lower)
        || labeled_pull_request_receipt(&lower)
        || gh_pr_create_receipt(&lower)
}

const EXPLICIT_PULL_REQUEST_REQUESTS: &[&str] = &[
    "open a pull request",
    "open one pull request",
    "create a pull request",
    "create one pull request",
    "create a pr",
    "open a pr",
    "open one pr",
    "create one pr",
];

const QUESTION_LEADS: &[&str] = &[
    "do we ",
    "do i ",
    "should we ",
    "should i ",
    "is this ",
    "can we ",
    "can i ",
    "why ",
];

const DECISION_LEADS: &[&str] = &[
    "determine whether ",
    "determine if ",
    "decide whether ",
    "decide if ",
    "assess whether ",
    "assess if ",
];

fn task_prose(head: &str) -> String {
    let stripped = strip_generated_q_id(head);
    let bare = agent_doc_document::queue_projection::strip_priority_markers(&stripped);
    let bare = strip_leading_repo_label(bare.trim());
    bare.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn task_prose_is_question(prose: &str) -> bool {
    let trimmed = prose.trim().trim_end_matches(['"', '\'', ' ']);
    if trimmed.ends_with('?') {
        return true;
    }
    let lower = prose.to_ascii_lowercase();
    if QUESTION_LEADS.iter().any(|lead| lower.starts_with(lead)) {
        return true;
    }
    DECISION_LEADS
        .iter()
        .find(|lead| lower.starts_with(**lead))
        .is_some_and(|lead| !decision_has_later_creation_request(&lower[lead.len()..]))
}

fn decision_has_later_creation_request(rest: &str) -> bool {
    [";", ". ", "! ", "? ", ", then ", " and then ", " then "]
        .iter()
        .filter_map(|delimiter| {
            rest.find(delimiter)
                .map(|index| (index, &rest[index + delimiter.len()..]))
        })
        .min_by_key(|(index, _)| *index)
        .is_some_and(|(_, tail)| {
            !later_request_is_conditional(tail)
                && EXPLICIT_PULL_REQUEST_REQUESTS
                    .iter()
                    .any(|phrase| contains_unquoted_request(tail, phrase))
        })
}

fn later_request_is_conditional(tail: &str) -> bool {
    let tail = tail.trim_start();
    [
        "if yes",
        "if so",
        "if needed",
        "if necessary",
        "if appropriate",
        "if approved",
    ]
    .iter()
    .any(|lead| {
        tail.strip_prefix(lead).is_some_and(|rest| {
            rest.chars()
                .next()
                .is_none_or(|ch| !ch.is_ascii_alphanumeric())
        })
    })
}

fn strip_generated_q_id(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index..].starts_with(b"[#q-")
            && let Some(end) = text[index..].find(']')
        {
            let id = &text[index + 4..index + end];
            if !id.is_empty() && id.chars().all(|ch| ch.is_ascii_alphanumeric()) {
                index += end + 1;
                continue;
            }
        }
        let ch = text[index..].chars().next().unwrap_or(' ');
        out.push(ch);
        index += ch.len_utf8();
    }
    out
}

fn strip_leading_repo_label(text: &str) -> String {
    let Some((label, rest)) = text.split_once(':') else {
        return text.to_string();
    };
    let rest = rest.trim();
    let label_is_repo = !label.is_empty()
        && !label.contains(char::is_whitespace)
        && label
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_'));
    if label_is_repo
        && rest
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_alphabetic())
    {
        rest.to_string()
    } else {
        text.to_string()
    }
}

fn contains_ascii_word(text: &str, word: &str) -> bool {
    contains_ascii_phrase(text, word)
}

fn contains_ascii_phrase(text: &str, phrase: &str) -> bool {
    let mut rest = text;
    while let Some(index) = rest.find(phrase) {
        let before_ok = index == 0 || !rest.as_bytes()[index - 1].is_ascii_alphanumeric();
        let after = index + phrase.len();
        let after_ok = rest
            .as_bytes()
            .get(after)
            .is_none_or(|byte| !byte.is_ascii_alphanumeric());
        if before_ok && after_ok {
            return true;
        }
        let step = rest[index..]
            .chars()
            .next()
            .map(|ch| ch.len_utf8())
            .unwrap_or(1);
        rest = &rest[index + step..];
    }
    false
}

fn contains_unquoted_request(text: &str, phrase: &str) -> bool {
    let mut rest = text;
    let mut offset = 0usize;
    while let Some(index) = rest.find(phrase) {
        let absolute = offset + index;
        let before_ok = absolute == 0 || !text.as_bytes()[absolute - 1].is_ascii_alphanumeric();
        let after = absolute + phrase.len();
        let after_ok = text
            .as_bytes()
            .get(after)
            .is_none_or(|byte| !byte.is_ascii_alphanumeric());
        if before_ok
            && after_ok
            && !inside_inline_quote(text, absolute)
            && !request_is_negated(text, absolute, after)
        {
            return true;
        }
        let step = rest[index..]
            .chars()
            .next()
            .map(|ch| ch.len_utf8())
            .unwrap_or(1);
        offset += index + step;
        rest = &text[offset..];
    }
    false
}

fn inside_inline_quote(text: &str, index: usize) -> bool {
    let line_start = text[..index].rfind('\n').map_or(0, |offset| offset + 1);
    let prefix = &text[line_start..index];
    ['`', '"']
        .iter()
        .any(|delimiter| prefix.chars().filter(|ch| ch == delimiter).count() % 2 == 1)
        || prefix.ends_with('\'')
}

fn request_is_negated(text: &str, index: usize, after: usize) -> bool {
    let line_start = text[..index].rfind('\n').map_or(0, |offset| offset + 1);
    let prefix = &text[line_start..index];
    let clause = request_clause(prefix);
    let words = clause
        .split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '\'')
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>();
    let forgets_negation = words
        .iter()
        .any(|word| matches!(*word, "forget" | "fail" | "neglect"));
    let do_not = words.windows(2).any(|pair| pair == ["do", "not"]) || words.contains(&"don't");
    let not_only = words.windows(2).any(|pair| pair == ["not", "only"]);
    let prefix_negated = (!forgets_negation && do_not)
        || words.contains(&"never")
        || words.contains(&"without")
        || (words.contains(&"not") && !not_only && !forgets_negation);
    let descriptive = ["sentence", "phrase", "example", "words", "text"]
        .iter()
        .any(|lead| prefix.trim_end().ends_with(lead));
    let subject_matter = [
        "document how to",
        "explain how to",
        "describe how to",
        "show how to",
        "demonstrate how to",
        "test how to",
    ]
    .iter()
    .any(|lead| clause.trim_end().ends_with(lead));
    let line_end = text[after..]
        .find('\n')
        .map_or(text.len(), |offset| after + offset);
    let suffix = &text[after..line_end];
    let effect_negated = [
        "without opening one",
        "without creating one",
        "without actually opening",
        "without actually creating",
    ]
    .iter()
    .any(|tail| suffix.contains(tail));
    prefix_negated || descriptive || subject_matter || effect_negated
}

/// Keep negation local to the clause that owns the request. An earlier
/// prohibition followed by `and` / `but` must not suppress a later affirmative
/// request, while modifiers inside `do not ever open` stay in the same clause.
fn request_clause(prefix: &str) -> &str {
    let punctuation = prefix
        .rmatch_indices([',', ';', ':', '.', '!', '?'])
        .next()
        .map_or(0, |(index, delimiter)| index + delimiter.len());
    let conjunction = [" and ", " but "]
        .iter()
        .filter_map(|delimiter| prefix.rfind(delimiter).map(|index| index + delimiter.len()))
        .max()
        .unwrap_or(0);
    prefix[punctuation.max(conjunction)..].trim()
}

fn creation_verb_then_pull_url(lower: &str) -> bool {
    let mut index = 0;
    while index < lower.len() {
        if let Some(verb_end) = creation_verb_end(lower, index) {
            let mut cursor = skip_ascii_ws(lower, verb_end);
            if let Some(after) =
                skip_word(lower, cursor, "a").or_else(|| skip_word(lower, cursor, "one"))
            {
                cursor = skip_ascii_ws(lower, after);
            }
            if let Some(after) = skip_phrase(lower, cursor, "pull request") {
                cursor = skip_ascii_ws(lower, after);
            } else if let Some(after) = skip_word(lower, cursor, "pr") {
                cursor = skip_ascii_ws(lower, after);
            }
            if github_pull_url_end(lower, cursor).is_some() {
                return true;
            }
        }
        index += lower[index..]
            .chars()
            .next()
            .map(|ch| ch.len_utf8())
            .unwrap_or(1);
    }
    false
}

fn creation_verb_end(text: &str, index: usize) -> Option<usize> {
    let rest = text.get(index..)?;
    let verb = if rest.starts_with("opened") {
        "opened"
    } else if rest.starts_with("created") {
        "created"
    } else {
        return None;
    };
    let before_ok = index == 0 || !text.as_bytes()[index - 1].is_ascii_alphanumeric();
    let line_start = text[..index].rfind('\n').map_or(0, |offset| offset + 1);
    let prefix = text[line_start..index].trim_end();
    let preceding_context_disclaims_creation =
        preceding_nonempty_line(text, line_start).is_some_and(line_disclaims_current_creation);
    let words = request_clause(prefix)
        .split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '\'')
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>();
    let historical_or_negated = words.iter().any(|word| {
        matches!(
            *word,
            "not"
                | "never"
                | "already"
                | "previously"
                | "existing"
                | "existed"
                | "had"
                | "wasn't"
                | "weren't"
                | "didn't"
                | "would"
                | "could"
                | "should"
                | "might"
                | "may"
                | "will"
        )
    });
    let after = index + verb.len();
    let after_ok = text
        .as_bytes()
        .get(after)
        .is_none_or(|byte| !byte.is_ascii_alphanumeric());
    (before_ok && after_ok && !historical_or_negated && !preceding_context_disclaims_creation)
        .then_some(after)
}

fn preceding_nonempty_line(text: &str, line_start: usize) -> Option<&str> {
    text.get(..line_start)?
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
}

fn line_disclaims_current_creation(line: &str) -> bool {
    let trimmed = line.trim();
    let historical_header = trimmed.ends_with(':')
        && [
            "historical",
            "history",
            "example",
            "existing",
            "previous",
            "earlier",
            "old ",
            "pre-existing",
            "preexisting",
            "for reference",
        ]
        .iter()
        .any(|marker| trimmed.contains(marker));
    historical_header
        || [
            "historical example",
            "example from the existing",
            "example from a previous",
            "for example, the existing",
            "for reference, the existing",
        ]
        .iter()
        .any(|phrase| trimmed.contains(phrase))
}

fn skip_ascii_ws(text: &str, index: usize) -> usize {
    text.get(index..)
        .and_then(|rest| {
            rest.char_indices()
                .find(|(_, ch)| !ch.is_ascii_whitespace())
                .map(|(offset, _)| index + offset)
        })
        .unwrap_or(text.len())
}

fn skip_word(text: &str, index: usize, word: &str) -> Option<usize> {
    skip_phrase(text, index, word)
}

fn skip_phrase(text: &str, index: usize, phrase: &str) -> Option<usize> {
    let rest = text.get(index..)?;
    if !rest.starts_with(phrase) {
        return None;
    }
    let after = index + phrase.len();
    let boundary_ok = text
        .as_bytes()
        .get(after)
        .is_none_or(|byte| !byte.is_ascii_alphanumeric());
    boundary_ok.then_some(after)
}

fn labeled_pull_request_receipt(lower: &str) -> bool {
    let mut preceding_line_disclaims_creation = false;
    for line in lower.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if line_cites_existing_pull_request(line) {
            preceding_line_disclaims_creation = true;
            continue;
        }
        let rest = line.trim().trim_start_matches(['-', '*', ' ']);
        let Some(after_label) = rest
            .strip_prefix("created pull request")
            .or_else(|| rest.strip_prefix("opened pull request"))
        else {
            preceding_line_disclaims_creation = line_disclaims_current_creation(line);
            continue;
        };
        if preceding_line_disclaims_creation {
            preceding_line_disclaims_creation = false;
            continue;
        }
        let after_label = after_label.trim_start_matches('*').trim_start();
        let Some(after_colon) = after_label.strip_prefix(':') else {
            preceding_line_disclaims_creation = false;
            continue;
        };
        let url = after_colon.trim_start_matches(['*', ' ']);
        if github_pull_url_end(url, 0).is_some() {
            return true;
        }
        preceding_line_disclaims_creation = false;
    }
    false
}

fn line_cites_existing_pull_request(line: &str) -> bool {
    [
        "already",
        "existing",
        "existed",
        "merged",
        "pre-existing",
        "preexisting",
        "conflicting",
    ]
    .iter()
    .any(|word| contains_ascii_word(line, word))
}

fn gh_pr_create_receipt(lower: &str) -> bool {
    let mut ran_create = false;
    let mut preceding_line_disclaims_execution = false;
    for line in lower.lines() {
        if !line.contains("gh pr create") {
            if !line.trim().is_empty() {
                preceding_line_disclaims_execution = line_disclaims_command_execution(line);
            }
            continue;
        }
        if preceding_line_disclaims_execution || !line_runs_gh_pr_create(line) {
            preceding_line_disclaims_execution = false;
            continue;
        }
        preceding_line_disclaims_execution = false;
        ran_create = true;
        if github_pull_url_end(line.trim(), 0).is_some() || creation_verb_then_pull_url(line) {
            return true;
        }
    }
    ran_create && lower.lines().any(line_is_only_pull_url)
}

fn line_disclaims_command_execution(lower: &str) -> bool {
    line_disclaims_current_creation(lower)
        || [
            "prepared command",
            "command prepared",
            "command to run",
            "run later",
            "would run",
            "plan to run",
            "planned command",
            "example command",
            "suggested command",
            "dry run",
            "dry-run",
        ]
        .iter()
        .any(|phrase| lower.contains(phrase))
}

fn line_runs_gh_pr_create(lower: &str) -> bool {
    let Some(command_index) = lower.find("gh pr create") else {
        return false;
    };
    let failed_exit = lower.contains("exit code") && !lower.contains("exit code 0");
    if lower.contains(" not ")
        || lower.contains("n't")
        || lower.starts_with("not ")
        || lower.contains("without ")
        || lower.contains(" fail")
        || lower.starts_with("fail")
        || lower.contains("returned an error")
        || lower.contains("with an api error")
        || failed_exit
        || lower.contains("exited")
        || lower.contains("prepared command")
        || lower.contains("command to run")
        || lower.contains("would run")
        || lower.contains("plan to run")
        || lower.contains("planned command")
        || lower.contains("example command")
        || lower.contains("suggested command")
        || lower.contains("--dry-run")
    {
        return false;
    }
    let direct_command = lower
        .trim_start_matches(['-', '*', ' ', '`', '$', '+'])
        .starts_with("gh pr create");
    let prefix_words = lower[..command_index]
        .split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '\'')
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>();
    let affirmative_execution = prefix_words
        .iter()
        .any(|word| matches!(*word, "ran" | "executed" | "invoked" | "succeeded"));
    let historical_execution = prefix_words
        .iter()
        .any(|word| matches!(*word, "previously" | "had"));
    (direct_command || affirmative_execution) && !historical_execution
}

fn line_is_only_pull_url(line: &str) -> bool {
    let trimmed = line.trim().trim_matches('`');
    match github_pull_url_end(trimmed, 0) {
        Some(end) => trimmed[end..]
            .chars()
            .all(|ch| matches!(ch, '.' | ')' | ']')),
        None => false,
    }
}

fn github_pull_url_end(text: &str, index: usize) -> Option<usize> {
    const PREFIX: &str = "https://github.com/";
    let rest = text.get(index..)?;
    if !rest.starts_with(PREFIX) {
        return None;
    }
    let mut cursor = index + PREFIX.len();
    let owner_end = take_while(text, cursor, |ch| ch != '/' && !ch.is_ascii_whitespace());
    if owner_end == cursor || text.as_bytes().get(owner_end) != Some(&b'/') {
        return None;
    }
    cursor = owner_end + 1;
    let repo_end = take_while(text, cursor, |ch| ch != '/' && !ch.is_ascii_whitespace());
    if repo_end == cursor || text.as_bytes().get(repo_end) != Some(&b'/') {
        return None;
    }
    cursor = repo_end + 1;
    let pull = text.get(cursor..)?;
    if !pull.starts_with("pull/") {
        return None;
    }
    cursor += "pull/".len();
    let digits_end = take_while(text, cursor, |ch| ch.is_ascii_digit());
    (digits_end > cursor).then_some(digits_end)
}

fn take_while(text: &str, index: usize, mut pred: impl FnMut(char) -> bool) -> usize {
    text.get(index..)
        .and_then(|rest| {
            rest.char_indices()
                .find(|(_, ch)| !pred(*ch))
                .map(|(offset, _)| index + offset)
        })
        .unwrap_or(text.len())
}

/// Normalized prompt identity used to tie a review item to a queue head.
pub fn normalize_prompt_text(text: &str) -> String {
    let stripped = agent_doc_element_queue::strip_queue_prompt_stable_id_annotation(text);
    let bare = agent_doc_document::queue_projection::strip_priority_markers(&stripped);
    bare.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

/// Open review item whose `**Prompt:**` line is `head`, if the head is blocked.
pub fn open_review_blocking_prompt(content: &str, head: &str) -> Option<PromptBlocker> {
    let want = normalize_prompt_text(head);
    if want.is_empty() {
        return None;
    }
    open_prompt_blockers(content)
        .into_iter()
        .find(|blocker| blocker.matches_prompt(head))
}

/// True when an open review item holds `head` until the operator resolves it.
pub fn review_blocks_prompt(content: &str, head: &str) -> bool {
    open_review_blocking_prompt(content, head).is_some()
}

/// `#blockerreportterminal`: the tracked-work id both texts name, when both
/// key to the same [`agent_doc_element_queue::QueueItemIdentity::Id`].
fn same_tracked_work(prompt: &str, head: &str) -> bool {
    matches!(
        crate::queue_claim::claim_identity(prompt),
        agent_doc_element_queue::QueueItemIdentity::Id(ref id)
            if crate::queue_claim::claim_identity(head)
                == agent_doc_element_queue::QueueItemIdentity::Id(id.clone())
    )
}

/// Normalized prompts held by open prompt-blocker review items.
#[derive(Debug, Clone, Default)]
pub struct ReviewBlockedPrompts {
    legacy: HashSet<String>,
    /// `#blockerreportterminal`: tracked-work ids legacy holds name, so a row
    /// annotated after the review was filed (`do [#id]: note`) stays held.
    legacy_ids: HashSet<String>,
    /// External holds keyed by contextual queue identity.
    external: HashMap<QueueItemIdentity, PromptBlocker>,
    /// Open legacy holds in review order, for citing the review that holds a row.
    legacy_holds: Vec<PromptBlocker>,
}

impl ReviewBlockedPrompts {
    pub fn contains(&self, head: &str) -> bool {
        self.holds_legacy(head) || self.holds_external(head)
    }

    /// Whether no open review holds any prompt.
    pub fn is_empty(&self) -> bool {
        self.external.is_empty() && self.legacy_holds.is_empty()
    }

    pub fn holds_legacy(&self, head: &str) -> bool {
        if self.legacy.is_empty() {
            return false;
        }
        let head = &agent_doc_document::queue_projection::strip_in_progress_marker(head);
        if self.legacy.contains(&normalize_prompt_text(head)) {
            return true;
        }
        !self.legacy_ids.is_empty()
            && matches!(
                crate::queue_claim::claim_identity(head),
                agent_doc_element_queue::QueueItemIdentity::Id(ref id) if self.legacy_ids.contains(id)
            )
    }

    /// `#blockerreportterminal`: the id of the open review that holds `head`,
    /// external holds first. The projection cites it on the `⛔` row.
    /// For an external hold use the same identity as the queue's admission and
    /// projection gates: a nested leaf's identity includes its parents.
    pub fn holding_review_id(&self, head: &str, identity: &QueueItemIdentity) -> Option<&str> {
        self.holding_review(head, identity)
            .map(|blocker| blocker.id.as_str())
    }

    pub(crate) fn holding_review(
        &self,
        head: &str,
        identity: &QueueItemIdentity,
    ) -> Option<&PromptBlocker> {
        self.external.get(identity).or_else(|| {
            self.legacy_holds
                .iter()
                .find(|blocker| blocker.matches_prompt(head))
        })
    }

    pub fn holds_external(&self, head: &str) -> bool {
        !self.external.is_empty()
            && self.holds_external_identity(&crate::queue_claim::claim_identity(head))
    }

    /// Whether `id` names an open external hold, for a caller that has only the
    /// row's painted label and not its contextual identity (`#blockedlabelflip`).
    pub(crate) fn is_external_hold_id(&self, id: &str) -> bool {
        self.external
            .values()
            .any(|blocker| blocker.id.eq_ignore_ascii_case(id))
    }

    pub fn holds_external_identity(&self, identity: &QueueItemIdentity) -> bool {
        self.external.contains_key(identity)
    }
}

pub fn review_blocked_prompts(content: &str) -> ReviewBlockedPrompts {
    let mut blocked = ReviewBlockedPrompts::default();
    for blocker in open_prompt_blockers(content) {
        if blocker.evidence.is_some() {
            blocked
                .external
                .entry(crate::queue_claim::claim_identity(&blocker.prompt))
                .or_insert(blocker);
        } else {
            blocked
                .legacy
                .insert(normalize_prompt_text(&blocker.prompt));
            if let QueueItemIdentity::Id(id) = crate::queue_claim::claim_identity(&blocker.prompt) {
                blocked.legacy_ids.insert(id);
            }
            blocked.legacy_holds.push(blocker);
        }
    }
    blocked
}

/// `#blockerreportterminal`: the ids a `⛔` row cites. `row_blockers` are the
/// open or external ids its tracked item's stays-open clause names. The open
/// review that holds the row is cited too, so the row names what it waits on.
pub fn blocked_row_citations(row_blockers: &[String], review_id: Option<&str>) -> Vec<String> {
    let mut cited = row_blockers.to_vec();
    if let Some(review_id) = review_id
        && !cited
            .iter()
            .any(|id| id.trim_start_matches('#').eq_ignore_ascii_case(review_id))
    {
        cited.push(review_id.to_string());
    }
    cited
}

/// Insert or replace `blocker` as the first `agent:review` item.
///
/// Creates the review component at its canonical slot when the document has
/// none. Repeating the same id replaces that item instead of duplicating it.
pub fn hoist_prompt_blocker(content: &str, blocker: &PromptBlocker) -> String {
    let content = ensure_review_component(content);
    let Ok(components) = element::parse(&content) else {
        return content;
    };
    let Some(component) = components
        .iter()
        .find(|component| element::is_review_component(&component.name))
    else {
        return content;
    };
    let body = upsert_blocker_body(component.content(&content), blocker);
    component.replace_content(&content, &body)
}

fn parse_blocker_body(body: &str) -> Option<PromptBlocker> {
    let mut incomplete = None;
    let mut id = None;
    let mut complete_by = None;
    let mut prompt = None;
    let mut evidence = None;
    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("<!--") {
            continue;
        }
        if let Some((parsed_id, text)) = parse_gated_line(trimmed) {
            id = parsed_id;
            incomplete = Some(one_line(&text));
            continue;
        }
        if let Some(value) = field_value(trimmed, "complete by") {
            complete_by = Some(one_line(&value));
        } else if incomplete.is_none()
            && let Some(value) = field_value(trimmed, "incomplete work")
        {
            // `#externalblockerhandback`: workers also name the incomplete
            // work as a field. haiven-dev sdk-dev.md (2026-12-06) handed back
            // `- **Incomplete work:** ...`, the structure did not parse, and
            // the address gate requeued the blocker as unfinished work.
            incomplete = Some(one_line(&value));
        } else if let Some(value) = field_value(trimmed, "prompt") {
            prompt = Some(one_line(&value));
        } else if let Some(value) = field_value(trimmed, "evidence") {
            evidence = Some(one_line(&value));
        }
    }
    let incomplete = incomplete.filter(|text| !text.is_empty())?;
    let complete_by = complete_by.filter(|text| !text.is_empty())?;
    let prompt = prompt.filter(|text| !text.is_empty())?;
    Some(PromptBlocker {
        id: accept_id(id, &prompt),
        incomplete,
        complete_by,
        prompt,
        evidence,
    })
}

fn parse_gated_line(line: &str) -> Option<(Option<String>, String)> {
    let rest = strip_list_marker(line)?;
    let rest = rest.strip_prefix("[/]")?.trim();
    if let Some(rest) = rest.strip_prefix("[#") {
        let (id, after) = rest.split_once(']')?;
        let text = after.trim();
        if id.is_empty() || text.is_empty() {
            return None;
        }
        return Some((Some(id.to_string()), text.to_string()));
    }
    if rest.is_empty() {
        return None;
    }
    Some((None, rest.to_string()))
}

fn strip_list_marker(line: &str) -> Option<&str> {
    let line = line.trim();
    if let Some(rest) = line.strip_prefix('-').or_else(|| line.strip_prefix('*')) {
        return Some(rest.trim());
    }
    let mut chars = line.chars();
    if chars.next().is_some_and(|ch| ch.is_ascii_digit()) {
        let rest = line.trim_start_matches(|ch: char| ch.is_ascii_digit());
        if let Some(rest) = rest.strip_prefix('.') {
            return Some(rest.trim());
        }
    }
    None
}

fn field_value(line: &str, name: &str) -> Option<String> {
    let lower = line.to_ascii_lowercase();
    let needle = format!("**{name}:**");
    let index = lower.find(&needle)?;
    let value = line[index + needle.len()..].trim();
    (!value.is_empty()).then(|| value.to_string())
}

fn accept_id(raw: Option<String>, prompt: &str) -> String {
    if let Some(raw) = raw {
        let id = backlog::normalize_pending_id(&raw);
        if backlog::is_valid_pending_id(&id) {
            return id;
        }
    }
    derived_id(prompt)
}

fn derived_id(prompt: &str) -> String {
    format!(
        "prompt-blocker-{}",
        short_hash(&normalize_prompt_text(prompt))
    )
}

fn short_hash(text: &str) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")[..12].to_string()
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn first_substantive_line(text: &str) -> Option<&str> {
    text.lines().map(str::trim).find(|line| {
        !line.is_empty()
            && !line.starts_with("<!--")
            && !line.starts_with("### ")
            && !line.starts_with('>')
            && !line.starts_with("<details")
            && !line.starts_with("</details")
            && !line.starts_with("<summary")
            && !line.starts_with("</summary")
    })
}

fn is_exchange_pointer_line(line: &str) -> bool {
    line.trim()
        .to_ascii_lowercase()
        .starts_with("blocked. the incomplete work is review #")
}

fn is_blocker_lead(line: &str) -> bool {
    let mut lower = line.trim().to_ascii_lowercase();
    lower = lower
        .trim_start_matches(['*', '_', '`', '#', '-', ' '])
        .trim()
        .to_string();
    if let Some(rest) = lower.strip_prefix("**") {
        lower = rest.trim().to_string();
    }
    const LEADS: &[&str] = &[
        "blocked",
        "blocker:",
        "cannot complete",
        "can't complete",
        "unable to complete",
        "this prompt is not complete",
        "the prompt is not complete",
    ];
    LEADS.iter().any(|lead| lower.starts_with(lead))
}

fn has_blocked_section(text: &str) -> bool {
    text.lines().any(|line| {
        let trimmed = line.trim();
        // A bold label starts with `**`. Only a real list marker (`- ` / `* `)
        // is stripped, so `**Blocked:**` stays a section heading.
        let line = if trimmed.starts_with("- ") || trimmed.starts_with("* ") {
            strip_list_marker(trimmed).unwrap_or(trimmed)
        } else {
            trimmed
        };
        let lower = line.to_ascii_lowercase();
        lower.starts_with("**blocked:**") || lower.starts_with("**blocker:**")
    })
}

fn has_execution_evidence(text: &str) -> bool {
    if text.contains("```") || text.contains("~~~") {
        return true;
    }
    let lower = text.to_ascii_lowercase();
    if [
        "verification:",
        "what changed:",
        "commit / push:",
        "outcome:",
    ]
    .iter()
    .any(|label| lower.contains(label))
    {
        return true;
    }
    text.lines().any(|line| {
        let lower = line.to_ascii_lowercase();
        let command = line.contains('`')
            && (lower.contains("cargo ")
                || lower.contains("git ")
                || lower.contains("make ")
                || lower.contains("agent-doc "));
        command || has_commit_hash(line)
    })
}

fn has_commit_hash(line: &str) -> bool {
    let mut run = 0usize;
    for ch in line.chars() {
        if ch.is_ascii_hexdigit() {
            run += 1;
            if run >= 7 {
                return true;
            }
        } else {
            run = 0;
        }
    }
    false
}

fn open_prompt_blockers(content: &str) -> Vec<PromptBlocker> {
    let Ok(components) = element::parse(content) else {
        return Vec::new();
    };
    let mut blockers = Vec::new();
    for component in components
        .iter()
        .filter(|component| element::is_review_component(&component.name))
    {
        let (_, items, _) = backlog::parse_items(component.content(content));
        for item in items {
            if item.is_done() {
                continue;
            }
            let Some(prompt) = field_value_in(&item.continuation, "prompt") else {
                continue;
            };
            let Some(complete_by) = field_value_in(&item.continuation, "complete by") else {
                continue;
            };
            let recorded_hash = item.continuation.lines().find_map(|line| {
                line.trim()
                    .strip_prefix(EXTERNAL_HOLD_PREFIX)?
                    .strip_suffix(" -->")
            });
            let evidence = match recorded_hash {
                Some(hash) => match field_value_in(&item.continuation, "evidence")
                    .map(|value| one_line(&value))
                {
                    Some(value) if agent_doc_hash::content_hash(&value) == hash => Some(value),
                    Some(_) => continue,
                    None => Some("recorded external evidence is missing".to_string()),
                },
                None => None,
            };
            blockers.push(PromptBlocker {
                id: item.id,
                incomplete: one_line(&item.text),
                complete_by,
                prompt,
                evidence,
            });
        }
    }
    blockers
}

fn field_value_in(text: &str, name: &str) -> Option<String> {
    text.lines().find_map(|line| field_value(line, name))
}

fn ensure_review_component(content: &str) -> String {
    let Ok(components) = element::parse(content) else {
        return content.to_string();
    };
    if components
        .iter()
        .any(|component| element::is_review_component(&component.name))
    {
        return content.to_string();
    }
    let insert_at =
        element::canonical_managed_component_insertion_offset(content, &components, "review");
    let insert = "\n## Review\n\n<!-- agent:review -->\n<!-- /agent:review -->\n";
    let mut out = String::with_capacity(content.len() + insert.len());
    out.push_str(&content[..insert_at]);
    out.push_str(insert);
    out.push_str(&content[insert_at..]);
    out
}

fn upsert_blocker_body(body: &str, blocker: &PromptBlocker) -> String {
    let (body, _) = backlog::op_take_all_by_id(body, &blocker.id);
    let body = strip_empty_marker_pairs(&body);
    let block = render_block(blocker);
    let rest = body.trim_start_matches('\n');
    let rendered = if rest.is_empty() {
        format!("\n{block}")
    } else {
        format!("\n{block}\n{rest}")
    };
    // Removing a middle wrapper can concatenate its two separators.
    backlog::compact_prompt_blocker_separators(&rendered).unwrap_or(rendered)
}

fn render_block(blocker: &PromptBlocker) -> String {
    let mut continuation = format!(
        "  - **Complete by:** {}\n  - **Prompt:** {}\n",
        blocker.complete_by, blocker.prompt
    );
    if let Some(evidence) = &blocker.evidence {
        let evidence = one_line(evidence);
        let hash = agent_doc_hash::content_hash(&evidence);
        continuation.push_str(&format!(
            "  - **Evidence:** {evidence}\n  {EXTERNAL_HOLD_PREFIX}{hash} -->\n"
        ));
    }
    let item = PendingItem {
        marker: PendingListMarker::Bullet,
        id: blocker.id.clone(),
        state: PendingState::Gated,
        gate_type: None,
        text: blocker.incomplete.clone(),
        continuation,
    };
    format!(
        "{OPEN_MARKER}\n{}\n{CLOSE_MARKER}\n",
        item.render().trim_end()
    )
}

fn strip_empty_marker_pairs(body: &str) -> String {
    let mut out = body.to_string();
    let mut search = 0usize;
    while search < out.len() {
        let Some(rel) = out[search..].find(OPEN_MARKER) else {
            break;
        };
        let start = search + rel;
        let after = start + OPEN_MARKER.len();
        let Some(close_rel) = out[after..].find(CLOSE_MARKER) else {
            break;
        };
        let close = after + close_rel;
        let interior = &out[after..close];
        if interior.contains("[/]") || interior.contains("[ ]") || interior.contains("[x]") {
            search = close + CLOSE_MARKER.len();
            continue;
        }
        let mut end = close + CLOSE_MARKER.len();
        if out[end..].starts_with('\n') {
            end += 1;
        }
        out.replace_range(start..end, "");
        search = start;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const STRUCTURE: &str = "\
<!-- agent-doc:prompt-blocker -->
- [/] [#prompt-blocker-widget] The widget export is unfinished
  - **Complete by:** land the export commit on fix/widget
  - **Prompt:** finish the widget
<!-- /agent-doc:prompt-blocker -->
";

    #[test]
    fn parses_a_review_structure_and_derives_a_missing_id() {
        let blocker = parse_prompt_blocker(STRUCTURE).expect("structure");
        assert_eq!(blocker.id, "prompt-blocker-widget");
        assert_eq!(blocker.incomplete, "The widget export is unfinished");
        assert_eq!(blocker.complete_by, "land the export commit on fix/widget");
        assert_eq!(blocker.prompt, "finish the widget");

        let derived = parse_prompt_blocker(
            "<!-- agent-doc:prompt-blocker -->\n- [/] The widget export is unfinished\n  - **Complete by:** land the export commit\n  - **Prompt:** finish the widget\n<!-- /agent-doc:prompt-blocker -->\n",
        )
        .expect("derived id");
        assert_eq!(derived.id, derived_id("finish the widget"));
        assert!(backlog::is_valid_pending_id(&derived.id));
        assert!(parse_prompt_blocker("Blocked. The widget export is unfinished.").is_none());
    }

    #[test]
    fn hoist_is_idempotent_and_stays_in_front_of_existing_review_items() {
        let blocker = parse_prompt_blocker(STRUCTURE).unwrap();
        let doc = "<!-- agent:queue -->\n- finish the widget\n<!-- /agent:queue -->\n\
                   <!-- agent:review -->\n- [/] [#other] Keep me\n<!-- /agent:review -->\n";
        let once = hoist_prompt_blocker(doc, &blocker);
        let twice = hoist_prompt_blocker(&once, &blocker);
        assert_eq!(once.matches(OPEN_MARKER).count(), 1, "{once}");
        assert_eq!(twice.matches(OPEN_MARKER).count(), 1, "{twice}");
        assert_eq!(
            twice.matches("[#prompt-blocker-widget]").count(),
            1,
            "{twice}"
        );
        assert!(
            twice.find("[#prompt-blocker-widget]").unwrap() < twice.find("[#other]").unwrap(),
            "{twice}"
        );
        assert!(review_blocks_prompt(&twice, "finish the widget"));
        assert!(review_blocks_prompt(&twice, "📥 finish the widget"));
        assert!(!review_blocks_prompt(&twice, "do the other thing"));
    }

    #[test]
    fn hoisting_a_middle_blocker_keeps_one_blank_separator() {
        let initial = "<!-- agent:review -->\n<!-- /agent:review -->\n";
        let mut blocker = parse_prompt_blocker(STRUCTURE).unwrap();
        let mut doc = initial.to_string();
        for id in ["first", "middle", "last"] {
            blocker.id = id.into();
            doc = hoist_prompt_blocker(&doc, &blocker);
        }

        blocker.id = "middle".into();
        let updated = hoist_prompt_blocker(&doc, &blocker);
        assert_eq!(updated.matches(OPEN_MARKER).count(), 3, "{updated}");
        assert_eq!(
            updated
                .matches(&format!("{CLOSE_MARKER}\n\n{OPEN_MARKER}"))
                .count(),
            2,
            "{updated}",
        );
        assert_eq!(hoist_prompt_blocker(&updated, &blocker), updated);
    }

    #[test]
    fn hoisted_external_hold_metadata_survives_backfill_and_the_closeout_guard() {
        let head = "Define synthetic conversations and their expected results in a fixture.";
        let mut blocker = parse_prompt_blocker(STRUCTURE).unwrap();
        blocker.evidence =
            Some("The review branch is waiting on publication authorization.".into());
        blocker.bind_external_hold(head);
        let doc = "<!-- agent:review -->\n- [/] [#other] Keep me\n<!-- /agent:review -->\n";
        let hoisted = hoist_prompt_blocker(doc, &blocker);
        let components = element::parse(&hoisted).unwrap();
        let review = components
            .iter()
            .find(|component| element::is_review_component(&component.name))
            .unwrap();
        let body = review.content(&hoisted);
        let ids = std::collections::HashSet::new();
        assert_eq!(
            backlog::backfill(body, "test-doc", &ids),
            (body.into(), false)
        );

        let legacy = body
            .replace(
                "  - **Complete by:**",
                &format!("  - [ ] [#{}-abcd] **Complete by:**", blocker.id),
            )
            .replace(
                "  - **Prompt:**",
                &format!("  - [ ] [#{}-efgh] **Prompt:**", blocker.id),
            )
            .replace(
                "  - **Evidence:**",
                &format!("  - [ ] [#{}-jkmn] **Evidence:**", blocker.id),
            );
        assert_eq!(
            backlog::backfill(&legacy, "test-doc", &ids),
            (body.into(), true)
        );
        assert!(backlog::malformed_tracked_item_refs(&hoisted).is_empty());
        assert!(review_blocks_prompt(&hoisted, head));
        assert!(!review_blocks_prompt(&hoisted, "Move the smoke fixture."));
    }

    #[test]
    fn prose_pressure_is_a_narrow_lead_without_evidence() {
        assert!(prose_blocker_needs_pressure(
            "### Re: blocked\n\nBlocked by missing `OPENROUTER_API_KEY`; build cannot proceed."
        ));
        assert!(prose_blocker_needs_pressure(
            "**Summary**\nThe export is unfinished.\n\n**Blocked:** the API key is absent."
        ));
        assert!(!prose_blocker_needs_pressure(
            "### Re: done\n\nBlocked by a flaky test.\n\nVerification:\n- `cargo test -p agent-doc-queue`"
        ));
        assert!(!prose_blocker_needs_pressure(
            "error: the compiler failed on a missing import"
        ));
        assert!(!prose_blocker_needs_pressure(STRUCTURE));
        let pointer = exchange_pointer(&parse_prompt_blocker(STRUCTURE).unwrap());
        assert!(!prose_blocker_needs_pressure(&pointer), "{pointer}");
    }

    /// `#blockerreportterminal` (agent-doc-bugs.md, 2026-11-21): the review
    /// a worker filed names `do [#ghrecvpolicy]`, while the row carries an
    /// operator note and the binary's `📥 [#subagent:…#1]` projection. The
    /// review holds that row by its work id, not by exact text, and the row
    /// cites it. Another row with the same leading words is not held.
    #[test]
    fn blockerreportterminal_a_review_holds_its_row_by_work_id() {
        let legacy = concat!(
            "<!-- agent:review -->\n",
            "<!-- agent-doc:prompt-blocker -->\n",
            "- [/] [#prompt-blocker-01eda3b6d7de] Recipient policy awaits multi-user support.\n",
            "  - **Complete by:** enforce it once multi-user workspaces land\n",
            "  - **Prompt:** do [#ghrecvpolicy]\n",
            "<!-- /agent-doc:prompt-blocker -->\n",
            "<!-- /agent:review -->\n",
        );
        let row =
            "📥 [#subagent:ghrecvpolicy#1] do [#ghrecvpolicy]: #advance whatever is actionable.";
        let blocked = review_blocked_prompts(legacy);
        assert!(blocked.holds_legacy(row));
        assert!(blocked.contains("do [#ghrecvpolicy]: #advance whatever is actionable."));
        assert_eq!(
            blocked.holding_review_id(row, &crate::queue_claim::claim_identity(row)),
            Some("prompt-blocker-01eda3b6d7de")
        );
        assert!(review_blocks_prompt(legacy, row));
        assert!(!blocked.contains("do [#ghrecvpolicyx]: #advance"));
        assert!(!blocked.contains("do [#other]: #advance whatever is actionable."));
        let unrelated = "finish the widget";
        assert!(
            blocked
                .holding_review_id(unrelated, &crate::queue_claim::claim_identity(unrelated))
                .is_none()
        );

        // Free text keeps exact-text matching: no work id, no id match.
        let text = review_blocked_prompts(&hoist_prompt_blocker(
            "<!-- agent:queue -->\n- finish the widget\n<!-- /agent:queue -->\n",
            &parse_prompt_blocker(STRUCTURE).unwrap(),
        ));
        assert!(text.contains("📥 [#subagent:widget#1] finish the widget"));
        assert!(!text.contains("finish the widget later"));

        assert_eq!(
            blocked_row_citations(
                &["ghrecvpolicyblocker".into()],
                Some("prompt-blocker-01eda3b6d7de")
            ),
            vec![
                "ghrecvpolicyblocker".to_string(),
                "prompt-blocker-01eda3b6d7de".to_string()
            ]
        );
        assert_eq!(
            blocked_row_citations(
                &["#prompt-blocker-01eda3b6d7de".into()],
                Some("prompt-blocker-01eda3b6d7de")
            ),
            vec!["#prompt-blocker-01eda3b6d7de".to_string()]
        );
    }

    #[test]
    fn a_resolved_review_item_releases_the_prompt() {
        let content = "<!-- agent:review -->\n- [x] [#prompt-blocker-widget] done\n  - **Complete by:** land it\n  - **Prompt:** finish the widget\n<!-- /agent:review -->\n";
        assert!(!review_blocks_prompt(content, "finish the widget"));
    }

    #[test]
    fn closepressure_setup_head_requires_a_pull_request_this_turn_created() {
        let head = "📥 haiven-sdk: Setup Release Please workflow to merge sdk-dev into main [#q-bac390dcf354]";
        assert!(head_requires_created_pull_request(head));
        assert!(head_requires_created_pull_request(
            "open a pull request for the release workflow"
        ));
        assert!(head_requires_created_pull_request(
            "haiven-api: Set up the merge workflow"
        ));
        assert!(!head_requires_created_pull_request(
            "Update the runbook sentence `open a pull request` without opening one."
        ));
        assert!(!head_requires_created_pull_request(
            "Update the runbook sentence open a pull request without opening one."
        ));
        assert!(!head_requires_created_pull_request(
            "Do not open a pull request for this documentation-only change."
        ));
        assert!(!head_requires_created_pull_request(
            "Do not ever open a pull request; only update the local draft."
        ));
        assert!(!head_requires_created_pull_request(
            "Don't actually create a pull request for this local-only edit."
        ));
        assert!(head_requires_created_pull_request(
            "Do not delay and open a pull request for the ready release."
        ));
        assert!(head_requires_created_pull_request(
            "Do not forget to open a pull request for the ready release."
        ));
        assert!(!head_requires_created_pull_request(
            "Explain why I said \"create a pull request\" in the example."
        ));
        assert!(!head_requires_created_pull_request(
            "Document how to open a pull request for contributors."
        ));
        assert!(!head_requires_created_pull_request(
            "Test how to create a pull request in the contributor guide."
        ));
        assert!(head_requires_created_pull_request(
            "Open a pull request for the contributor guide."
        ));
        assert!(head_requires_created_pull_request(
            "I'm ready; open a pull request for the release workflow."
        ));
        assert!(!head_requires_created_pull_request(
            "Do we need to create a pull request for the release?"
        ));
        assert!(!head_requires_created_pull_request(
            "Should we open a PR before the freeze?"
        ));
        assert!(!head_requires_created_pull_request(
            "Determine whether to open a pull request for the change"
        ));
        assert!(!head_requires_created_pull_request(
            "Assess if we should create a pull request for the change"
        ));
        assert!(head_requires_created_pull_request(
            "Determine whether the release is ready; then open a pull request for it"
        ));
        assert!(!head_requires_created_pull_request(
            "Determine whether a PR is needed; if yes, open a pull request for the change"
        ));
        assert!(!head_requires_created_pull_request(
            "Assess whether a PR is appropriate; if approved, create a pull request"
        ));
        assert!(!head_requires_created_pull_request(
            "Decide whether a PR is needed; if needed, then open a pull request"
        ));
        assert!(!head_requires_created_pull_request(
            "Setup the PR status app for the sdk-reviews channel."
        ));
        assert!(!head_requires_created_pull_request(
            "https://github.com/sample-org/sample-repo/pull/12: #address"
        ));

        let cited = "The setup pull request is the merged https://github.com/haiven-dev/haiven-sdk/pull/228. \
             The promotion that workflow opened is https://github.com/haiven-dev/haiven-sdk/pull/227, and that pull stays OPEN and CONFLICTING.";
        assert!(
            !response_shows_created_pull_request(cited),
            "an already-merged URL and a workflow that opened another URL are not this turn's receipt"
        );
        assert!(response_shows_created_pull_request(
            "Opened https://github.com/haiven-dev/haiven-sdk/pull/229"
        ));
        assert!(response_shows_created_pull_request(
            "I created a pull request https://github.com/haiven-dev/haiven-sdk/pull/229"
        ));
        assert!(!response_shows_created_pull_request(
            "**Pull request:** https://github.com/haiven-dev/haiven-sdk/pull/229"
        ));
        assert!(response_shows_created_pull_request(
            "**Created pull request:** https://github.com/haiven-dev/haiven-sdk/pull/229"
        ));
        assert!(!response_shows_created_pull_request(
            "Pull request: https://github.com/haiven-dev/haiven-sdk/pull/228 (already merged)"
        ));
        assert!(!response_shows_created_pull_request(
            "The pull request already existed before this turn.\n**Pull request:** https://github.com/haiven-dev/haiven-sdk/pull/228"
        ));
        assert!(!response_shows_created_pull_request(
            "I already created pull request https://github.com/haiven-dev/haiven-sdk/pull/228 last week."
        ));
        assert!(!response_shows_created_pull_request(
            "The command did not create pull request https://github.com/haiven-dev/haiven-sdk/pull/228."
        ));
        assert!(response_shows_created_pull_request(
            "gh pr create --title 'setup'\nhttps://github.com/haiven-dev/haiven-sdk/pull/229\n"
        ));
        assert!(response_shows_created_pull_request(
            "Executed `gh pr create --title setup`\nhttps://github.com/haiven-dev/haiven-sdk/pull/229\n"
        ));
        assert!(!response_shows_created_pull_request(
            "do not run gh pr create\nhttps://github.com/haiven-dev/haiven-sdk/pull/228\n"
        ));
        assert!(!response_shows_created_pull_request(
            "`gh pr create` failed with an API error.\nhttps://github.com/haiven-dev/haiven-sdk/pull/228\n"
        ));
        assert!(!response_shows_created_pull_request(
            "Prepared command: gh pr create --title 'setup'\nhttps://github.com/haiven-dev/haiven-sdk/pull/228\n"
        ));
        assert!(!response_shows_created_pull_request(
            "Command prepared: gh pr create --title 'setup'\nhttps://github.com/haiven-dev/haiven-sdk/pull/228\n"
        ));
        assert!(!response_shows_created_pull_request(
            "The existing automation had already automatically opened https://github.com/haiven-dev/haiven-sdk/pull/228"
        ));
        assert!(!response_shows_created_pull_request(
            "The command failed, but it would have opened https://github.com/haiven-dev/haiven-sdk/pull/228"
        ));
        assert!(!response_shows_created_pull_request(
            "It should have created https://github.com/haiven-dev/haiven-sdk/pull/228"
        ));
        assert!(!response_shows_created_pull_request(
            "Command to run later:\ngh pr create --title 'setup'\nhttps://github.com/haiven-dev/haiven-sdk/pull/228\n"
        ));
        assert!(response_shows_created_pull_request(
            "Ran the command:\ngh pr create --title 'setup'\nhttps://github.com/haiven-dev/haiven-sdk/pull/229\n"
        ));
        assert!(!response_shows_created_pull_request(
            "Historical example from the existing release:\nOpened https://github.com/haiven-dev/haiven-sdk/pull/228"
        ));
        assert!(!response_shows_created_pull_request(
            "Historical example from the existing release:\n**Created pull request:** https://github.com/haiven-dev/haiven-sdk/pull/228"
        ));
        assert!(response_shows_created_pull_request(
            "Opened https://github.com/haiven-dev/haiven-sdk/pull/230"
        ));
    }

    /// `#externalblockerhandback`: the sdk-dev.md (2026-12-06) hand-back named
    /// the incomplete work as a field, not as a gated `[/]` item.
    #[test]
    fn incomplete_work_field_parses_as_the_gated_item() {
        let blocker = parse_prompt_blocker(concat!(
            "<!-- agent-doc:prompt-blocker -->\n",
            "- **Incomplete work:** the written fixes are in PR 461 and not yet on the head.\n",
            "- **Complete by:** a reviewer merges PR 461; then re-run this row.\n",
            "- **Prompt:** https://github.com/o/r/pull/448: #address |> #adversarial | #pr-ready\n",
            "- **Evidence:** at 10:37Z:\n",
            "  - PR 461 is OPEN.\n",
            "<!-- /agent-doc:prompt-blocker -->\n",
        ))
        .expect("a field-form structure is a blocker");
        assert_eq!(
            blocker.incomplete,
            "the written fixes are in PR 461 and not yet on the head."
        );
        assert_eq!(blocker.evidence.as_deref(), Some("at 10:37Z:"));
        assert!(blocker.matches_prompt(
            "https://github.com/o/r/pull/448: #address |> #adversarial | #pr-ready"
        ));
    }
}
