//! `#consolidateasks`: a new `🙋` follow-up updates a live row that already
//! asks the same thing, instead of appending another copy.
//!
//! A re-review or approval of one pull request is one human ask. Workers file
//! it again at every new head (`re-review <url> at <sha>`), and the sha makes
//! the text miss the exact-row dedupe, so the queue grows one `🙋` line per
//! head. The same happens to any other operator ask whose only change is the
//! commit. Matching ignores the origin id, the generated `[#q-…]`, and commit
//! shas. A named person matches only that same person. An ask with no person
//! matches another ask with no person, and it does not strike a named row.
//! The earliest live unclaimed match (the origin row, when that row is
//! itself the ask) keeps its trailing id and takes the new text, which is the
//! current head. Other live unclaimed copies of that same ask are struck. A
//! struck row stays struck: the person already finished that one, so a later
//! head is a new row. Agent-owned follow-ups are not folded. A claimed row is
//! left alone; its attempt is keyed by its text.
//!
//! `#consolidateasks`: an ask that matches no live row by text, but names the
//! live ask it continues (`the existing row [#q-…]`, `updates [#q-…]`), is
//! added to that row as an `Update:` instead of a second row. The cited row
//! keeps its own text, so the options a decision listed stay on it.

use std::collections::BTreeSet;

use agent_doc_document::queue_projection::{self, operator_action_marker};

use crate::followup_owner::{
    ActionItemOwner, OPERATOR_OWNED_TAG, carries_operator_owned_tag, explicit_owner_label,
    followup_row_action_item, human_owner_signal,
};

/// What [`consolidate_operator_asks`] did to the document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsolidatedAsks {
    pub content: String,
    /// Incoming rows that updated a live ask instead of needing a new line.
    pub absorbed: Vec<String>,
    /// The origin row's new prompt text when that row was the survivor.
    /// Placement must look for this instead of the origin text it was given.
    pub origin_text: Option<String>,
}

/// Fold operator asks in `rows` into live matches in queue `queue_id`.
///
/// `origin` is the follow-up placement origin (prompt text, no list marker).
/// When that row is itself a match it becomes the survivor, and
/// [`ConsolidatedAsks::origin_text`] is its new prompt text. Rows that are
/// not operator asks, and asks with no live match, are left for the caller
/// to append.
pub fn consolidate_operator_asks(
    content: &str,
    queue_id: &str,
    origin: &str,
    rows: &[String],
) -> ConsolidatedAsks {
    let mut content = content.to_string();
    let mut absorbed = Vec::new();
    let mut origin_text = None;
    for row in rows {
        if !is_operator_ask(row) {
            continue;
        }
        let applied = ask_key(row)
            .and_then(|key| apply_one(&content, queue_id, origin, &key, row))
            .or_else(|| apply_cited(&content, queue_id, origin, row));
        let Some(applied) = applied else {
            continue;
        };
        content = applied.content;
        if applied.origin_text.is_some() {
            origin_text = applied.origin_text;
        }
        absorbed.push(row.clone());
    }
    ConsolidatedAsks {
        content,
        absorbed,
        origin_text,
    }
}

struct Applied {
    content: String,
    origin_text: Option<String>,
}

fn apply_one(
    content: &str,
    queue_id: &str,
    origin: &str,
    key: &AskKey,
    new_row: &str,
) -> Option<Applied> {
    let lines = queue_lines(content, queue_id)?;
    let wanted_origin = origin_key(origin);
    let mut matches = Vec::new();
    for line in &lines {
        let Some(prompt) = list_prompt(&line.text) else {
            continue;
        };
        if !is_live_unclaimed(prompt) || !is_operator_ask(prompt) {
            continue;
        }
        let Some(row_key) = ask_key(prompt) else {
            continue;
        };
        if asks_match(key, &row_key) {
            matches.push(line.clone());
        }
    }
    if matches.is_empty() {
        return None;
    }
    let survivor_at = matches
        .iter()
        .position(|line| {
            list_prompt(&line.text).is_some_and(|prompt| origin_key(prompt) == wanted_origin)
        })
        .unwrap_or(0);
    let survivor = matches[survivor_at].clone();
    let mut edits = Vec::new();
    let mut origin_text = None;
    if let Some(prompt) = list_prompt(&survivor.text) {
        let body = replacement_body(prompt, new_row);
        let replaced = rebuild_line(&survivor.text, &body);
        if replaced != survivor.text {
            edits.push((survivor.start, survivor.end, replaced.clone()));
        }
        if origin_key(prompt) == wanted_origin {
            origin_text = Some(body);
        }
    }
    for (index, line) in matches.iter().enumerate() {
        if index == survivor_at {
            continue;
        }
        let Some(prompt) = list_prompt(&line.text) else {
            continue;
        };
        let struck = agent_doc_element_queue::render_struck_row_body(prompt);
        let replaced = rebuild_line(&line.text, &struck);
        if replaced != line.text {
            edits.push((line.start, line.end, replaced));
        }
    }
    let mut updated = content.to_string();
    edits.sort_by_key(|(start, _, _)| std::cmp::Reverse(*start));
    for (start, end, text) in edits {
        updated.replace_range(start..end, &text);
    }
    Some(Applied {
        content: updated,
        origin_text,
    })
}

/// `#consolidateasks`: the worker named the live ask this row continues
/// (`the existing row [#q-…]`, `updates [#q-…]`). The cited row keeps its own
/// text, which holds the question and its options, and gains this row as an
/// `Update:`. Replacing it would drop those options; appending a second row
/// would leave a question with none. The update embeds the incoming row
/// verbatim (without its owner tag), so the landed-row and repeated-report
/// checks see it as held.
fn apply_cited(content: &str, queue_id: &str, origin: &str, new_row: &str) -> Option<Applied> {
    let cited = cited_ask_ids(&action_text(&display_work(new_row)));
    if cited.is_empty() {
        return None;
    }
    let lines = queue_lines(content, queue_id)?;
    let targets: Vec<&QueueLine> = lines
        .iter()
        .filter(|line| {
            list_prompt(&line.text).is_some_and(|prompt| {
                is_live_unclaimed(prompt)
                    && is_operator_ask(prompt)
                    && agent_doc_element_queue::generated_queue_prompt_id(prompt)
                        .is_some_and(|id| cited.contains(&id))
            })
        })
        .collect();
    // One cited live ask. Two would be a guess about which one this updates.
    let [target] = targets.as_slice() else {
        return None;
    };
    let prompt = list_prompt(&target.text)?;
    let addition = strip_operator_tag(
        agent_doc_element_queue::strip_generated_queue_prompt_id_annotation(new_row.trim())
            .trim()
            .trim_start_matches(operator_action_marker())
            .trim(),
    );
    let body = if crate::handback_followups::followup_rows_match(prompt, &addition) {
        prompt.to_string()
    } else {
        cited_update_body(prompt, &addition)
    };
    let mut updated = content.to_string();
    if body != prompt {
        updated.replace_range(target.start..target.end, &rebuild_line(&target.text, &body));
    }
    let origin_text = (origin_key(prompt) == origin_key(origin)).then_some(body);
    Some(Applied {
        content: updated,
        origin_text,
    })
}

/// `prompt` with `Update: <addition>` before its owner tag and trailing id.
fn cited_update_body(prompt: &str, addition: &str) -> String {
    let id = agent_doc_element_queue::generated_queue_prompt_id(prompt);
    let without_id = agent_doc_element_queue::strip_generated_queue_prompt_id_annotation(prompt);
    let tagged = carries_operator_owned_tag(&without_id);
    let mut body = format!("{} Update: {addition}", strip_operator_tag(&without_id));
    if tagged {
        body.push(' ');
        body.push_str(OPERATOR_OWNED_TAG);
    }
    if let Some(id) = id {
        body.push_str(&format!(" [#{id}]"));
    }
    body
}

/// Phrases that make a `[#id]` mean "this is that ask", not a mention.
const UPDATE_CITE_PHRASES: &[&str] = &[
    "existing row",
    "existing ask",
    "existing 🙋 row",
    "existing 🙋 ask",
    "updates",
    "update",
    "same ask as",
    "same row as",
];

/// Lowercased ids of `[#id]` tokens in `action` that an update phrase
/// introduces (`the existing row [#q-…]`, `updates [#q-…]`).
fn cited_ask_ids(action: &str) -> Vec<String> {
    let mut ids = Vec::new();
    let mut from = 0;
    while let Some(at) = action[from..].find("[#") {
        let start = from + at;
        from = start + 2;
        let Some(close) = action[from..].find(']') else {
            break;
        };
        let id = &action[from..from + close];
        if id.is_empty()
            || !id
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
        {
            continue;
        }
        let before = action[..start]
            .trim_end_matches(|ch: char| ch.is_whitespace() || matches!(ch, '(' | '`' | ':'))
            .to_lowercase();
        if UPDATE_CITE_PHRASES
            .iter()
            .any(|phrase| before.ends_with(phrase))
        {
            ids.push(id.to_ascii_lowercase());
        }
    }
    ids
}

#[derive(Clone)]
struct QueueLine {
    start: usize,
    end: usize,
    text: String,
}

fn queue_lines(content: &str, queue_id: &str) -> Option<Vec<QueueLine>> {
    let components = agent_doc_element::element::parse(content).ok()?;
    let queue = crate::queue_graph::component_for_id(content, &components, queue_id)
        .ok()
        .flatten()?;
    let mut offset = queue.open_end;
    let mut lines = Vec::new();
    for line in queue.content(content).split_inclusive('\n') {
        let without_eol = line.trim_end_matches(['\n', '\r']);
        let end = offset + without_eol.len();
        lines.push(QueueLine {
            start: offset,
            end,
            text: without_eol.to_string(),
        });
        offset += line.len();
    }
    Some(lines)
}

fn list_prompt(line: &str) -> Option<&str> {
    let rest = line.trim_start();
    rest.strip_prefix("- ")
        .or_else(|| rest.strip_prefix("* "))
        .or_else(|| rest.strip_prefix("+ "))
}

fn rebuild_line(line: &str, body: &str) -> String {
    let indent_len = line.len() - line.trim_start_matches([' ', '\t']).len();
    let indent = &line[..indent_len];
    let rest = &line[indent_len..];
    let marker = if rest.starts_with("- ") {
        "- "
    } else if rest.starts_with("* ") {
        "* "
    } else if rest.starts_with("+ ") {
        "+ "
    } else {
        ""
    };
    format!("{indent}{marker}{body}")
}

fn replacement_body(old_prompt: &str, new_row: &str) -> String {
    let keep_id = agent_doc_element_queue::generated_queue_prompt_id(old_prompt);
    let stripped =
        agent_doc_element_queue::strip_generated_queue_prompt_id_annotation(new_row.trim());
    let marker = operator_action_marker();
    let without_glyph = stripped
        .trim()
        .strip_prefix(marker)
        .map(str::trim_start)
        .unwrap_or(stripped.trim());
    let mut body = without_glyph.to_string();
    let old_visible = old_prompt
        .trim_start()
        .strip_prefix("### ")
        .unwrap_or(old_prompt.trim_start())
        .trim_start();
    if queue_projection::operator_action_marked(old_visible) && !body.starts_with(marker) {
        body = format!("{marker} {body}");
    }
    if old_prompt.trim_start().starts_with("### ") {
        body = format!("### {body}");
    }
    if let Some(id) = keep_id {
        let annotation = format!("[#{id}]");
        if !body.contains(&annotation) {
            body.push(' ');
            body.push_str(&annotation);
        }
    }
    body
}

fn is_live_unclaimed(prompt: &str) -> bool {
    let visible = prompt.trim_start();
    if visible.starts_with("~~") {
        return false;
    }
    let unheaded = crate::document_queue::strip_top_level_queue_heading(visible);
    if unheaded.trim_start().starts_with("~~")
        || crate::document_queue::parse_completed_inline(unheaded).is_some()
    {
        return false;
    }
    queue_projection::owner_projection(prompt).is_none()
}

fn origin_key(text: &str) -> String {
    crate::queue_head_alignment::normalize_queue_head_text(
        crate::document_queue::strip_top_level_queue_heading(text),
    )
}

pub(crate) fn is_operator_ask(row: &str) -> bool {
    let work = display_work(row);
    if work.contains("subagent-operator-request") {
        return false;
    }
    let action = action_text(&work);
    match explicit_owner_label(&action) {
        Some(ActionItemOwner::Agent) => false,
        Some(ActionItemOwner::Human) => true,
        None => {
            carries_operator_owned_tag(&work)
                || queue_projection::operator_action_marked(row)
                || human_owner_signal(&action).is_some()
        }
    }
}

fn action_text(work: &str) -> String {
    let work = work.trim();
    if let Some(item) = followup_row_action_item(work) {
        return strip_operator_tag(item);
    }
    // A legacy or bare row. Drop a leading origin reference the caller already
    // unwrapped, then the tag.
    strip_operator_tag(work)
}

fn strip_operator_tag(text: &str) -> String {
    text.split_whitespace()
        .filter(|token| !token.eq_ignore_ascii_case(OPERATOR_OWNED_TAG))
        .collect::<Vec<_>>()
        .join(" ")
}

fn display_work(text: &str) -> String {
    let text = text.trim();
    let text = text.strip_prefix("### ").unwrap_or(text).trim();
    let text = agent_doc_element_queue::strip_attempt_projection_prefix(text).trim();
    text.strip_prefix("### ").unwrap_or(text).trim().to_string()
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AskKey {
    owner: String,
    review: Option<PrSet>,
    residual: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PrSet {
    full: BTreeSet<String>,
    bare: BTreeSet<u32>,
}

fn ask_key(row: &str) -> Option<AskKey> {
    let action = action_text(&display_work(row));
    if action.is_empty() {
        return None;
    }
    // An explicit agent label never reaches here (`is_operator_ask`), but a
    // row the vocabulary would call human while the worker said `agent:`
    // must not fold. `action_item_owner` is the same classifier the inserter
    // uses, so a parked human row and a new human item share a key.
    if explicit_owner_label(&action) == Some(ActionItemOwner::Agent) {
        return None;
    }
    let owner = owner_key(&action);
    if owner == "agent" {
        return None;
    }
    let review = review_prs(&action);
    let residual = residual(&action);
    if review.is_none() && residual.len() < 24 {
        return None;
    }
    Some(AskKey {
        owner,
        review,
        residual,
    })
}

fn asks_match(left: &AskKey, right: &AskKey) -> bool {
    match (&left.review, &right.review) {
        (Some(left_pr), Some(right_pr)) => {
            owners_compatible(&left.owner, &right.owner) && pr_sets_match(left_pr, right_pr)
        }
        (None, None) => {
            left.owner == right.owner
                && !left.residual.is_empty()
                && left.residual == right.residual
        }
        _ => false,
    }
}

fn owners_compatible(left: &str, right: &str) -> bool {
    if left == right {
        return true;
    }
    // `re-review …` and `human:` name no person. They match each other.
    // They do not match `human:<who>`: that would strike every other
    // person's live re-review of the same pull request.
    let loose = |owner: &str| owner == "signal" || owner == "human";
    loose(left) && loose(right)
}

fn pr_sets_match(left: &PrSet, right: &PrSet) -> bool {
    if !left.full.is_empty() && !right.full.is_empty() {
        return left.full == right.full;
    }
    if !left.full.is_empty() && right.full.is_empty() {
        return full_matches_bare(left, &right.bare);
    }
    if left.full.is_empty() && !right.full.is_empty() {
        return full_matches_bare(right, &left.bare);
    }
    !left.bare.is_empty() && left.bare == right.bare
}

/// A bare `PR 12` matches one repository's pull request 12, not two repos
/// that happen to use the same number.
fn full_matches_bare(full: &PrSet, bare: &BTreeSet<u32>) -> bool {
    if bare.is_empty() || full.full.is_empty() {
        return false;
    }
    let numbers: BTreeSet<u32> = full
        .full
        .iter()
        .filter_map(|pr| pr.rsplit('#').next()?.parse().ok())
        .collect();
    numbers == *bare && numbers.len() == full.full.len()
}

fn owner_key(item: &str) -> String {
    let emphasis = |ch: char| ch == '*' || ch == '_';
    let rest = item.trim_start().trim_start_matches(emphasis);
    let word_end = rest
        .find(|ch: char| !ch.is_ascii_alphabetic())
        .unwrap_or(rest.len());
    let word = rest[..word_end].to_ascii_lowercase();
    match word.as_str() {
        "operator" => "operator".to_string(),
        "agent" => "agent".to_string(),
        "human" => {
            let tail = rest[word_end..].trim_start_matches(emphasis).trim_start();
            if let Some(inner) = tail.strip_prefix('(')
                && let Some(close) = inner.find(')')
            {
                let who = normalize_space(&inner[..close]);
                if !who.is_empty() {
                    return format!("human:{who}");
                }
            }
            "human".to_string()
        }
        _ => "signal".to_string(),
    }
}

fn review_prs(action: &str) -> Option<PrSet> {
    if !is_review_verb(action) {
        return None;
    }
    let set = pr_set(action);
    (!set.full.is_empty() || !set.bare.is_empty()).then_some(set)
}

fn is_review_verb(text: &str) -> bool {
    const WORDS: &[&str] = &[
        "re-review",
        "re-reviews",
        "rereview",
        "re-approve",
        "re-approves",
        "reapprove",
        "approve",
        "approves",
    ];
    tokens(text)
        .iter()
        .any(|token| WORDS.contains(&token.as_str()))
}

fn pr_set(text: &str) -> PrSet {
    let mut full = BTreeSet::new();
    let mut bare = BTreeSet::new();
    let lower = text.to_ascii_lowercase();
    let marker = "github.com/";
    let mut rest = lower.as_str();
    while let Some(at) = rest.find(marker) {
        let after = &rest[at + marker.len()..];
        if let Some((owner, repo, number, consumed)) = parse_pull_url(after) {
            full.insert(format!("{owner}/{repo}#{number}"));
            rest = &after[consumed..];
            continue;
        }
        let skip = after.chars().next().map(char::len_utf8).unwrap_or(1);
        if skip > after.len() {
            break;
        }
        rest = &after[skip..];
    }
    let chars: Vec<char> = lower.chars().collect();
    let mut index = 0;
    while index < chars.len() {
        if chars[index] == '#' {
            let prev_ok = index == 0
                || (!chars[index - 1].is_ascii_alphanumeric() && chars[index - 1] != '[');
            if prev_ok {
                let start = index + 1;
                let mut end = start;
                while end < chars.len() && chars[end].is_ascii_digit() {
                    end += 1;
                }
                if end > start
                    && let Ok(number) = chars[start..end].iter().collect::<String>().parse()
                {
                    bare.insert(number);
                }
            }
        }
        index += 1;
    }
    for window in tokens(&lower).windows(2) {
        if window[0] == "pr"
            && let Ok(number) = window[1].trim_start_matches('#').parse::<u32>()
        {
            bare.insert(number);
        }
    }
    PrSet { full, bare }
}

fn parse_pull_url(after: &str) -> Option<(String, String, u32, usize)> {
    let (owner, rest) = take_repo_piece(after)?;
    let rest = rest.strip_prefix('/')?;
    let (repo, rest) = take_repo_piece(rest)?;
    let rest = rest.strip_prefix("/pull/")?;
    let digits: String = rest.chars().take_while(|ch| ch.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    let number = digits.parse().ok()?;
    let consumed = owner.len() + 1 + repo.len() + "/pull/".len() + digits.len();
    Some((owner, repo, number, consumed))
}

fn take_repo_piece(text: &str) -> Option<(String, &str)> {
    let piece: String = text
        .chars()
        .take_while(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
        .collect();
    if piece.is_empty() {
        return None;
    }
    let rest = &text[piece.len()..];
    Some((piece, rest))
}

fn residual(action: &str) -> String {
    let body = strip_owner_prefix(action);
    let mut kept = String::new();
    for token in body.split_whitespace() {
        if token.eq_ignore_ascii_case(OPERATOR_OWNED_TAG) || is_sha_token(token) {
            continue;
        }
        if is_generated_id_token(token) {
            continue;
        }
        kept.push_str(token);
        kept.push(' ');
    }
    let mut normalized = String::new();
    let mut space = false;
    for ch in kept.chars() {
        if ch.is_ascii_alphanumeric() {
            normalized.push(ch.to_ascii_lowercase());
            space = false;
        } else if !space && !normalized.is_empty() {
            normalized.push(' ');
            space = true;
        }
    }
    normalized.trim().to_string()
}

fn strip_owner_prefix(item: &str) -> String {
    let emphasis = |ch: char| ch == '*' || ch == '_';
    let rest = item.trim_start().trim_start_matches(emphasis);
    let word_end = rest
        .find(|ch: char| !ch.is_ascii_alphabetic())
        .unwrap_or(rest.len());
    let word = rest[..word_end].to_ascii_lowercase();
    if !matches!(word.as_str(), "human" | "operator" | "agent") {
        return item.to_string();
    }
    let mut tail = rest[word_end..].trim_start_matches(emphasis).trim_start();
    if let Some(inner) = tail.strip_prefix('(')
        && let Some(close) = inner.find(')')
    {
        tail = inner[close + 1..].trim_start_matches(emphasis).trim_start();
    }
    tail.strip_prefix(':')
        .map(|rest| rest.trim_start().to_string())
        .unwrap_or_else(|| item.to_string())
}

fn is_sha_token(token: &str) -> bool {
    // Punctuation around a commit (`abc1234,`) is not part of the sha.
    // Trimming letters would turn `feedback` into `feedbac`. A decimal
    // invoice id is all digits, so a commit also needs a hex letter.
    let token = token.trim_matches(|ch: char| !ch.is_ascii_alphanumeric());
    (7..=40).contains(&token.len())
        && token.chars().all(|ch| ch.is_ascii_hexdigit())
        && token.chars().any(|ch| matches!(ch, 'a'..='f' | 'A'..='F'))
}

fn is_generated_id_token(token: &str) -> bool {
    // Same spelling as a trailing `[#q-…]` prompt id: `q-` plus alphanumerics,
    // hyphens, and underscores. Hex-only would leave a fixture id such as
    // `[#q-keep]` inside the residual and miss the row.
    let token = token.trim_matches(|ch: char| matches!(ch, '[' | ']' | '#' | ',' | '.' | '`'));
    let Some(body) = token.strip_prefix("q-") else {
        return false;
    };
    !body.is_empty()
        && body
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
}

fn tokens(text: &str) -> Vec<String> {
    text.split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '-' && ch != '#')
        .filter(|token| !token.is_empty())
        .map(|token| token.to_ascii_lowercase())
        .collect()
}

fn normalize_space(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    const OLD_SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const NEW_SHA: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn doc(queue: &str) -> String {
        format!("<!-- agent:queue id=main -->\n{queue}<!-- /agent:queue -->\n")
    }

    fn live_rereviews(content: &str) -> Vec<&str> {
        content
            .lines()
            .filter(|line| line.contains("re-review") && !line.contains("~~"))
            .collect()
    }

    #[test]
    fn rereview_at_a_new_head_updates_one_row_and_strikes_the_copies() {
        let content = doc(&format!(
            "- ### https://github.com/example/demo/pull/12 [#q-parent]\n  \
             - 🙋 [#q-parent] follow-up: human (reviewer other than the author): re-review https://github.com/example/demo/pull/12 at {OLD_SHA}. Do not merge. [operator-verify] [#q-keep]\n  \
             - 🙋 [#q-other] follow-up: human (reviewer other than the author): re-review PR 12 at {OLD_SHA}. Do not merge. [operator-verify] [#q-extra]\n"
        ));
        let new_row = format!(
            "[#q-parent] follow-up: human (reviewer other than the author): re-review https://github.com/example/demo/pull/12 at {NEW_SHA}. Do not merge. [operator-verify]"
        );
        let applied = consolidate_operator_asks(
            &content,
            "main",
            "https://github.com/example/demo/pull/12",
            std::slice::from_ref(&new_row),
        );
        assert_eq!(applied.absorbed, vec![new_row]);
        assert!(applied.origin_text.is_none(), "{applied:?}");
        let live = live_rereviews(&applied.content);
        assert_eq!(live.len(), 1, "{}", applied.content);
        assert!(live[0].contains(NEW_SHA), "{}", applied.content);
        assert!(!live[0].contains(OLD_SHA), "{}", applied.content);
        assert!(live[0].contains("[#q-keep]"), "{}", applied.content);
        assert!(applied.content.contains("~~"), "{}", applied.content);
        assert_eq!(applied.content.matches("[#q-extra]").count(), 1);
    }

    #[test]
    fn a_different_pull_request_stays_its_own_row() {
        let content = doc(&format!(
            "- 🙋 [#q-parent] follow-up: human (reviewer other than the author): re-review https://github.com/example/demo/pull/12 at {OLD_SHA}. Do not merge. [operator-verify] [#q-keep]\n"
        ));
        let other = "[#q-parent] follow-up: human (reviewer other than the author): re-review https://github.com/example/demo/pull/13 at bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb. Do not merge. [operator-verify]".to_string();
        let applied = consolidate_operator_asks(&content, "main", "do [#task]", &[other]);
        assert!(applied.absorbed.is_empty(), "{applied:?}");
        assert_eq!(applied.content, content);
    }

    #[test]
    fn a_different_person_is_not_the_same_ask() {
        let content = doc(
            "- 🙋 [#q-parent] follow-up: human (org owner): re-review https://github.com/example/demo/pull/12 at aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa. Do not merge. [operator-verify] [#q-keep]\n",
        );
        let other = "[#q-parent] follow-up: human (reviewer other than the author): re-review https://github.com/example/demo/pull/12 at bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb. Do not merge. [operator-verify]".to_string();
        let applied = consolidate_operator_asks(&content, "main", "do [#task]", &[other]);
        assert!(applied.absorbed.is_empty(), "{applied:?}");
    }

    #[test]
    fn an_unlabeled_rereview_does_not_strike_another_persons_row() {
        let content = doc(&format!(
            "- 🙋 [#q-org] follow-up: human (org owner): re-review https://github.com/example/demo/pull/12 at {OLD_SHA}. Do not merge. [operator-verify] [#q-org-id]\n\
             - 🙋 [#q-rev] follow-up: human (reviewer other than the author): re-review https://github.com/example/demo/pull/12 at {OLD_SHA}. Do not merge. [operator-verify] [#q-rev-id]\n"
        ));
        let next = format!(
            "[#q-parent] follow-up: re-review https://github.com/example/demo/pull/12 at {NEW_SHA}. Do not merge. [operator-verify]"
        );
        let applied =
            consolidate_operator_asks(&content, "main", "do [#task]", std::slice::from_ref(&next));
        assert!(
            applied.absorbed.is_empty(),
            "an unlabeled re-review is not either named person's ask: {applied:?}"
        );
        assert!(
            !applied.content.contains("~~"),
            "named rows must stay live:\n{}",
            applied.content
        );
        assert!(applied.content.contains(OLD_SHA), "{}", applied.content);
    }

    #[test]
    fn two_unlabeled_rereviews_of_one_pull_request_stay_one_row() {
        let content = doc(&format!(
            "- 🙋 follow-up: re-review https://github.com/example/demo/pull/12 at {OLD_SHA}. Do not merge. [operator-verify] [#q-keep]\n"
        ));
        let next = format!(
            "follow-up: re-review https://github.com/example/demo/pull/12 at {NEW_SHA}. Do not merge. [operator-verify]"
        );
        let applied =
            consolidate_operator_asks(&content, "main", "do [#task]", std::slice::from_ref(&next));
        assert_eq!(applied.absorbed, vec![next]);
        let live = live_rereviews(&applied.content);
        assert_eq!(live.len(), 1, "{}", applied.content);
        assert!(live[0].contains(NEW_SHA), "{}", applied.content);
        assert!(live[0].contains("[#q-keep]"), "{}", applied.content);
        assert!(!applied.content.contains("~~"), "{}", applied.content);
    }

    #[test]
    fn a_nameless_human_label_updates_an_unlabeled_row_only() {
        let content = doc(&format!(
            "- 🙋 follow-up: re-review https://github.com/example/demo/pull/12 at {OLD_SHA}. Do not merge. [operator-verify] [#q-keep]\n\
             - 🙋 [#q-org] follow-up: human (org owner): re-review https://github.com/example/demo/pull/12 at {OLD_SHA}. Do not merge. [operator-verify] [#q-org-id]\n"
        ));
        let next = format!(
            "follow-up: human: re-review https://github.com/example/demo/pull/12 at {NEW_SHA}. Do not merge. [operator-verify]"
        );
        let applied =
            consolidate_operator_asks(&content, "main", "do [#task]", std::slice::from_ref(&next));
        assert_eq!(applied.absorbed, vec![next.clone()]);
        assert!(
            applied.content.contains(&format!(
                "human: re-review https://github.com/example/demo/pull/12 at {NEW_SHA}"
            )),
            "{}",
            applied.content
        );
        assert!(
            applied.content.contains("[#q-org-id]"),
            "the named person stays: {}",
            applied.content
        );
        assert!(
            !applied
                .content
                .lines()
                .any(|line| line.contains("[#q-org-id]") && line.contains("~~")),
            "the named row must not be struck:\n{}",
            applied.content
        );
        assert!(
            applied.content.contains(OLD_SHA),
            "the named row keeps its head:\n{}",
            applied.content
        );
    }

    #[test]
    fn a_word_that_is_not_a_commit_does_not_fold_two_asks() {
        let content = doc(
            "- 🙋 [#q-parent] follow-up: operator: paste the feedback token printed by the release job [operator-verify] [#q-keep]\n",
        );
        let next = "[#q-parent] follow-up: operator: paste the token printed by the release job [operator-verify]".to_string();
        let applied = consolidate_operator_asks(&content, "main", "do [#task]", &[next]);
        assert!(
            applied.absorbed.is_empty(),
            "dropping the word feedback must not make these one ask: {applied:?}"
        );
    }

    #[test]
    fn an_invoice_number_is_not_a_commit() {
        let content = doc(
            "- 🙋 [#q-parent] follow-up: operator: approve the payout for invoice 1234567 before friday noon [operator-verify] [#q-keep]\n",
        );
        let next = "[#q-parent] follow-up: operator: approve the payout for invoice 7654321 before friday noon [operator-verify]".to_string();
        let applied = consolidate_operator_asks(&content, "main", "do [#task]", &[next]);
        assert!(
            applied.absorbed.is_empty(),
            "decimal invoice ids must stay distinct: {applied:?}"
        );
    }

    #[test]
    fn a_short_hex_commit_still_updates_the_row() {
        let content = doc(
            "- 🙋 [#q-parent] follow-up: operator: paste the signing token printed by commit abc1234 [operator-verify] [#q-keep]\n",
        );
        let next = "[#q-parent] follow-up: operator: paste the signing token printed by commit def5678 [operator-verify]".to_string();
        let applied =
            consolidate_operator_asks(&content, "main", "do [#task]", std::slice::from_ref(&next));
        assert_eq!(applied.absorbed, vec![next]);
        assert!(applied.content.contains("def5678"), "{}", applied.content);
        assert!(!applied.content.contains("abc1234"), "{}", applied.content);
        assert!(applied.content.contains("[#q-keep]"), "{}", applied.content);
    }

    #[test]
    fn an_agent_follow_up_is_not_folded() {
        let content = doc(&format!(
            "- [#q-parent] follow-up: agent: wait for checks on {OLD_SHA} [#q-keep]\n"
        ));
        let next = format!("[#q-parent] follow-up: agent: wait for checks on {NEW_SHA}");
        let applied = consolidate_operator_asks(&content, "main", "do [#task]", &[next]);
        assert!(applied.absorbed.is_empty(), "{applied:?}");
    }

    #[test]
    fn a_claimed_rereview_stays_and_the_unclaimed_copy_takes_the_new_head() {
        let claimed = format!(
            "- 🙋 [#subagent:worker#1] [#q-parent] follow-up: human (reviewer other than the author): re-review https://github.com/example/demo/pull/12 at {OLD_SHA}. Do not merge. [operator-verify] [#q-claimed]\n"
        );
        let content = doc(&format!(
            "{claimed}  - 🙋 [#q-other] follow-up: human (reviewer other than the author): re-review PR 12 at {OLD_SHA}. Do not merge. [operator-verify] [#q-extra]\n"
        ));
        let next = format!(
            "[#q-parent] follow-up: human (reviewer other than the author): re-review https://github.com/example/demo/pull/12 at {NEW_SHA}. Do not merge. [operator-verify]"
        );
        let applied =
            consolidate_operator_asks(&content, "main", "do [#task]", std::slice::from_ref(&next));
        assert_eq!(applied.absorbed, vec![next]);
        assert!(
            applied.content.contains(&claimed.trim_end()[2..])
                || applied.content.contains("[#q-claimed]"),
            "claimed row must keep its text and id:\n{}",
            applied.content
        );
        assert!(
            applied.content.contains("[#subagent:worker#1]"),
            "{}",
            applied.content
        );
        assert!(
            applied.content.contains(OLD_SHA),
            "claimed row keeps the old head:\n{}",
            applied.content
        );
        let live = live_rereviews(&applied.content);
        let updated: Vec<_> = live
            .into_iter()
            .filter(|line| line.contains(NEW_SHA))
            .collect();
        assert_eq!(updated.len(), 1, "{}", applied.content);
        assert!(updated[0].contains("[#q-extra]"), "{}", applied.content);
        assert!(
            !updated[0].contains("[#subagent:worker#1]"),
            "{}",
            applied.content
        );
    }

    #[test]
    fn a_struck_rereview_does_not_swallow_the_next_head() {
        let content = doc(&format!(
            "- ~~[#q-parent] follow-up: human (reviewer other than the author): re-review https://github.com/example/demo/pull/12 at {OLD_SHA}. Do not merge. [operator-verify] [#q-keep]~~\n"
        ));
        let next = format!(
            "[#q-parent] follow-up: human (reviewer other than the author): re-review https://github.com/example/demo/pull/12 at {NEW_SHA}. Do not merge. [operator-verify]"
        );
        let applied = consolidate_operator_asks(&content, "main", "do [#task]", &[next]);
        assert!(applied.absorbed.is_empty(), "{applied:?}");
    }

    #[test]
    fn the_same_operator_ask_at_a_new_commit_updates_the_row() {
        let content = doc(&format!(
            "- 🙋 [#q-parent] follow-up: operator: paste the signing token printed by commit {OLD_SHA} [operator-verify] [#q-keep]\n"
        ));
        let next = format!(
            "[#q-parent] follow-up: operator: paste the signing token printed by commit {NEW_SHA} [operator-verify]"
        );
        let applied =
            consolidate_operator_asks(&content, "main", "do [#task]", std::slice::from_ref(&next));
        assert_eq!(applied.absorbed, vec![next]);
        assert!(applied.content.contains(NEW_SHA), "{}", applied.content);
        assert!(!applied.content.contains(OLD_SHA), "{}", applied.content);
        assert!(applied.content.contains("[#q-keep]"), "{}", applied.content);
    }

    #[test]
    fn different_operator_decisions_stay_separate() {
        let content = doc(
            "- 🙋 [#q-parent] follow-up: operator: decide whether the worker stays at two vcpu [operator-verify] [#q-keep]\n",
        );
        let other = "[#q-parent] follow-up: operator: decide whether the empty state says contact us [operator-verify]".to_string();
        let applied = consolidate_operator_asks(&content, "main", "do [#task]", &[other]);
        assert!(applied.absorbed.is_empty(), "{applied:?}");
    }

    const DECISION_ROW: &str = "[#q-tree-b] follow-up: operator: before the cache change or the retry change merges, decide the retry policy. Option A: retry three times, then fail the job. Option B: retry forever with backoff. Whichever merges second carries out the choice. [operator-verify] [#q-decide]";

    /// `#consolidateasks`: an operator ask that names a live `🙋` row as the
    /// one it continues (`the existing row [#q-…]`) is that ask. Appending it
    /// as its own row left a decision with no options in another tree, so
    /// the operator could not tell what to decide. The cited row keeps its
    /// options and gains the new text; no second row is added.
    #[test]
    fn an_ask_citing_the_existing_row_updates_that_row_and_keeps_its_options() {
        let content = doc(&format!(
            "- ### do [#tree-a] [#q-tree-a]\n\
             - ### do [#tree-b] [#q-tree-b]\n  \
             - 🙋 {DECISION_ROW}\n"
        ));
        let next = "[#q-tree-a] follow-up: operator: decide the retry policy (the existing row [#q-decide]). The decision now also decides how the cache change sits on the retry change. [operator-verify]".to_string();
        let applied = consolidate_operator_asks(
            &content,
            "main",
            "do [#tree-a] [#q-tree-a]",
            std::slice::from_ref(&next),
        );
        assert_eq!(applied.absorbed, vec![next], "{}", applied.content);
        assert!(applied.origin_text.is_none(), "{applied:?}");
        let asks: Vec<_> = applied
            .content
            .lines()
            .filter(|line| line.contains("decide the retry policy"))
            .collect();
        assert_eq!(
            asks.len(),
            1,
            "one row for one decision:\n{}",
            applied.content
        );
        let row = asks[0];
        assert!(row.contains("Option A: retry three times"), "{row}");
        assert!(row.contains("Option B: retry forever"), "{row}");
        assert!(row.contains("how the cache change sits"), "{row}");
        assert!(
            row.trim_end().ends_with("[operator-verify] [#q-decide]"),
            "{row}"
        );
        assert_eq!(row.matches("[operator-verify]").count(), 1, "{row}");
        assert!(row.contains("🙋"), "{row}");
        assert!(!applied.content.contains("~~"), "{}", applied.content);
    }

    /// The same report twice adds the update once.
    #[test]
    fn a_repeated_cited_update_is_added_once() {
        let content = doc(&format!("- 🙋 {DECISION_ROW}\n"));
        let next = "[#q-tree-a] follow-up: operator: decide the retry policy (updates [#q-decide]); the cache change now depends on it. [operator-verify]".to_string();
        let once = consolidate_operator_asks(
            &content,
            "main",
            "do [#tree-a]",
            std::slice::from_ref(&next),
        );
        assert_eq!(once.absorbed.len(), 1, "{}", once.content);
        let twice = consolidate_operator_asks(&once.content, "main", "do [#tree-a]", &[next]);
        assert_eq!(twice.absorbed.len(), 1);
        assert_eq!(twice.content, once.content);
    }

    /// A row id mentioned for another reason (an ordering, a dependency) is
    /// not a claim that this is the same ask.
    #[test]
    fn a_row_id_cited_without_an_update_phrase_stays_its_own_ask() {
        let content = doc(&format!("- 🙋 {DECISION_ROW}\n"));
        let next = "[#q-tree-a] follow-up: operator: after [#q-decide] is answered, decide the log retention: keep 7 days or keep 30 days. [operator-verify]".to_string();
        let applied = consolidate_operator_asks(&content, "main", "do [#tree-a]", &[next]);
        assert!(applied.absorbed.is_empty(), "{applied:?}");
        assert_eq!(applied.content, content);
    }

    /// A struck (answered) or claimed row is not reopened by a citation.
    #[test]
    fn a_cited_row_that_is_struck_or_claimed_is_not_updated() {
        let next = "[#q-tree-a] follow-up: operator: decide the retry policy (the existing row [#q-decide]). The cache change now depends on it. [operator-verify]".to_string();
        let struck = doc(&format!("- ~~{DECISION_ROW}~~\n"));
        let applied =
            consolidate_operator_asks(&struck, "main", "do [#tree-a]", std::slice::from_ref(&next));
        assert!(applied.absorbed.is_empty(), "{applied:?}");
        let claimed = doc(&format!("- 🙋 [#subagent:worker#1] {DECISION_ROW}\n"));
        let applied = consolidate_operator_asks(&claimed, "main", "do [#tree-a]", &[next]);
        assert!(applied.absorbed.is_empty(), "{applied:?}");
    }

    /// An agent item that cites a live ask is agent work, not that ask.
    #[test]
    fn an_agent_item_citing_a_live_ask_is_not_folded() {
        let content = doc(&format!("- 🙋 {DECISION_ROW}\n"));
        let next = "[#q-tree-a] follow-up: agent: once the existing row [#q-decide] is answered, rebase the cache change".to_string();
        let applied = consolidate_operator_asks(&content, "main", "do [#tree-a]", &[next]);
        assert!(applied.absorbed.is_empty(), "{applied:?}");
    }

    /// When the cited row is the follow-up origin, placement must find it by
    /// its new text.
    #[test]
    fn citing_the_origin_row_reports_its_new_text() {
        let content = doc(&format!("- 🙋 {DECISION_ROW}\n"));
        let next = "[#q-decide] follow-up: operator: decide the retry policy (the existing row [#q-decide]); the cache change now depends on it. [operator-verify]".to_string();
        let applied = consolidate_operator_asks(&content, "main", DECISION_ROW, &[next]);
        let origin_now = applied.origin_text.expect("origin was the cited row");
        assert!(origin_now.contains("Option A"), "{origin_now}");
        assert!(
            origin_now.contains("cache change now depends"),
            "{origin_now}"
        );
        assert!(origin_now.ends_with("[#q-decide]"), "{origin_now}");
    }

    #[test]
    fn updating_the_origin_row_reports_its_new_text() {
        let origin = format!(
            "[#q-parent] follow-up: human (reviewer other than the author): re-review https://github.com/example/demo/pull/12 at {OLD_SHA}. Do not merge. [operator-verify] [#q-keep]"
        );
        let content = doc(&format!("- 🙋 {origin}\n"));
        let next = format!(
            "[#q-parent] follow-up: human (reviewer other than the author): re-review https://github.com/example/demo/pull/12 at {NEW_SHA}. Do not merge. [operator-verify]"
        );
        let applied = consolidate_operator_asks(&content, "main", &origin, &[next]);
        let origin_now = applied.origin_text.expect("origin was the survivor");
        assert!(origin_now.contains(NEW_SHA), "{origin_now}");
        assert!(origin_now.contains("[#q-keep]"), "{origin_now}");
    }
}
