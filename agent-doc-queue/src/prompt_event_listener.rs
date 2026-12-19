//! `#prompteventlistener`: encode "after this pull request merges, do agent
//! work" as a typed `until=` listener on the queue row.
//!
//! A hand-back that says `operator: after #1028 merges, re-run Preflight`
//! becomes an `[operator-verify]` row. That row is never drained, and
//! `#prverify` does not watch `#1028` (the settle word follows the hash) and
//! would strike the row done if it borrowed the parent heading. The work is
//! agent work gated on an event. This module rewrites the live row to
//! `agent:` with `until=pr:merged:<url>` (or `until=issue:closed:<url>`),
//! drops `🙋` and `[operator-verify]`, and leaves parking to the admission
//! pass. A row that asks a person to decide, approve, or re-review stays an
//! operator wait.

use std::collections::BTreeSet;
use std::ops::Range;

use agent_doc_element_queue::followup_origin_reference;
use anyhow::Result;

use crate::document_queue::{self, QueueEntry, QueuePrompt};
use crate::followup_owner::{ActionItemOwner, explicit_owner_label, human_owner_signal};
use crate::queue_set::QueueSet;
use crate::until_condition::{self, UntilCondition, UntilGithubRef};

const LEADS: &[&str] = &["after", "once", "when", "until"];
const PULL_SETTLES: &[&str] = &["merge", "merges", "merged", "lands", "landed"];
const ISSUE_SETTLES: &[&str] = &["closes", "closed"];

#[derive(Clone, Copy, PartialEq, Eq)]
enum SettleKind {
    Pull,
    Issue,
}

struct ListenerSpan {
    cond: Range<usize>,
    action: String,
    kind: SettleKind,
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Repo {
    owner: String,
    repo: String,
}

/// A live row admission may park: agent work gated on these conditions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParkableListener {
    /// The row's work text, list marker excluded.
    pub prompt: String,
    pub conditions: Vec<UntilCondition>,
}

/// Whether `text` is agent work that should run once a named artifact
/// settles: a lead (`after`, `once`, `when`, `until`), then in the same
/// clause a settle word (`merge`/`merges`/`merged`, `lands`/`landed`,
/// `closes`/`closed`), then a non-empty action that is not a person's
/// (`decide`, `approve`, `re-review`). An `until=` token is not a lead.
/// A `human (…):` label stays a person's row. Whole words only, so
/// `hereafter` and `mergesort` do not match. Inline code is skipped.
pub fn is_deferred_agent_action(text: &str) -> bool {
    let Some(found) = listener_span(text) else {
        return false;
    };
    action_is_agent(&found.action) && !owner_word_is_human(text)
}

/// Rewrite live deferred-agent rows whose condition resolves to a URL.
///
/// `None` when nothing changes, or when the queue does not parse. A second
/// call is a no-op. In-flight and attempt-held rows are left alone. A row
/// whose repository cannot be resolved is left alone (it is still not a
/// `#prverify` strike).
pub fn rewrite_prompt_event_listeners(content: &str) -> Result<Option<String>> {
    Ok(rewrite_owned(content))
}

/// Live rows whose agent work is gated on a pull request merging or an issue
/// closing. Includes rows already carrying `until=pr:merged:` or
/// `until=issue:closed:` without the prose lead.
pub fn parkable_listeners(content: &str) -> Result<Vec<ParkableListener>> {
    Ok(parkable_owned(content).unwrap_or_default())
}

fn rewrite_owned(content: &str) -> Option<String> {
    let components = agent_doc_element::element::parse(content).ok()?;
    let queues = QueueSet::parse(content, &components).ok()?;
    let mut replacements = Vec::new();
    for block in queues.blocks() {
        let block_repo = block_repo(&block.entries);
        let mut entries = block.entries.clone();
        let mut parents: Vec<(usize, Repo)> = Vec::new();
        let mut changed = false;
        for entry in &mut entries {
            let Some(prompt) = prompt_of(entry).cloned() else {
                continue;
            };
            while parents
                .last()
                .is_some_and(|(indent, _)| *indent >= prompt.indent)
            {
                parents.pop();
            }
            let parent = parents.last().map(|(_, repo)| repo.clone());
            if matches!(entry, QueueEntry::Prompt(_))
                && !prompt.multiline
                && !held_or_running(&prompt.text)
                && let Some(next) =
                    rewrite_prompt(&prompt.text, parent.as_ref(), block_repo.as_ref())
                && let QueueEntry::Prompt(slot) = entry
            {
                slot.text = next;
                changed = true;
            }
            if let Some(repo) = sole_pull_repo(&prompt.text) {
                parents.push((prompt.indent, repo));
            }
        }
        if !changed {
            continue;
        }
        let body = document_queue::render(&entries);
        if body != block.component.content(content) {
            replacements.push((block.component.open_end, block.component.close_start, body));
        }
    }
    if replacements.is_empty() {
        return None;
    }
    replacements.sort_by_key(|(start, _, _)| std::cmp::Reverse(*start));
    let mut projected = content.to_string();
    for (start, end, body) in replacements {
        projected.replace_range(start..end, &body);
    }
    Some(projected)
}

fn parkable_owned(content: &str) -> Option<Vec<ParkableListener>> {
    let components = agent_doc_element::element::parse(content).ok()?;
    let queues = QueueSet::parse(content, &components).ok()?;
    let mut out = Vec::new();
    for block in queues.blocks() {
        let block_repo = block_repo(&block.entries);
        let mut parents: Vec<(usize, Repo)> = Vec::new();
        for entry in &block.entries {
            let Some(prompt) = prompt_of(entry) else {
                continue;
            };
            while parents
                .last()
                .is_some_and(|(indent, _)| *indent >= prompt.indent)
            {
                parents.pop();
            }
            let parent = parents.last().map(|(_, repo)| repo.clone());
            if matches!(entry, QueueEntry::Prompt(_))
                && !prompt.multiline
                && !held_or_running(&prompt.text)
                && let Some(conditions) =
                    park_conditions(&prompt.text, parent.as_ref(), block_repo.as_ref())
            {
                out.push(ParkableListener {
                    prompt: prompt.text.clone(),
                    conditions,
                });
            }
            if let Some(repo) = sole_pull_repo(&prompt.text) {
                parents.push((prompt.indent, repo));
            }
        }
    }
    Some(out)
}

fn park_conditions(
    text: &str,
    parent: Option<&Repo>,
    block: Option<&Repo>,
) -> Option<Vec<UntilCondition>> {
    let prose = if is_deferred_agent_action(text) {
        conditions_of(text, parent, block)
    } else {
        Vec::new()
    };
    let conditions = if !prose.is_empty() {
        prose
    } else if agent_token_row(text) {
        token_conditions(text)
    } else {
        Vec::new()
    };
    (!conditions.is_empty()).then_some(conditions)
}

fn rewrite_prompt(text: &str, parent: Option<&Repo>, block: Option<&Repo>) -> Option<String> {
    if !is_deferred_agent_action(text) {
        return None;
    }
    let conditions = conditions_of(text, parent, block);
    if conditions.is_empty() {
        return None;
    }
    let next = encode(text, &conditions);
    (next != text).then_some(next)
}

fn encode(text: &str, conditions: &[UntilCondition]) -> String {
    let text = strip_leading_wait_glyphs(text);
    let text = replace_operator_owner(&text);
    let text = strip_operator_verify(&text);
    insert_until_tokens(&text, conditions)
}

fn conditions_of(text: &str, parent: Option<&Repo>, block: Option<&Repo>) -> Vec<UntilCondition> {
    let Some(found) = listener_span(text) else {
        return Vec::new();
    };
    let code = code_ranges(text);
    let scanned = collect_refs(text, found.cond.clone(), &code);
    let repo = (scanned.repos.len() == 1)
        .then(|| scanned.repos.iter().next().cloned())
        .flatten()
        .or_else(|| parent.cloned())
        .or_else(|| block.cloned());
    let mut out = Vec::new();
    match found.kind {
        SettleKind::Pull => {
            for pull in scanned.pulls {
                push_unique(&mut out, UntilCondition::PrMerged(pull));
            }
            for (owner, repo, number) in scanned.shorthands {
                push_unique(
                    &mut out,
                    UntilCondition::PrMerged(UntilGithubRef {
                        owner,
                        repo,
                        number,
                    }),
                );
            }
            if let Some(repo) = repo {
                for number in scanned.bare {
                    push_unique(
                        &mut out,
                        UntilCondition::PrMerged(UntilGithubRef {
                            owner: repo.owner.clone(),
                            repo: repo.repo.clone(),
                            number,
                        }),
                    );
                }
            }
        }
        SettleKind::Issue => {
            for issue in scanned.issues {
                push_unique(&mut out, UntilCondition::IssueClosed(issue));
            }
            for (owner, repo, number) in scanned.shorthands {
                push_unique(
                    &mut out,
                    UntilCondition::IssueClosed(UntilGithubRef {
                        owner,
                        repo,
                        number,
                    }),
                );
            }
            if let Some(repo) = repo {
                for number in scanned.bare {
                    push_unique(
                        &mut out,
                        UntilCondition::IssueClosed(UntilGithubRef {
                            owner: repo.owner.clone(),
                            repo: repo.repo.clone(),
                            number,
                        }),
                    );
                }
            }
        }
    }
    out
}

fn push_unique(out: &mut Vec<UntilCondition>, condition: UntilCondition) {
    if out.iter().all(|have| have.key() != condition.key()) {
        out.push(condition);
    }
}

fn token_conditions(text: &str) -> Vec<UntilCondition> {
    until_condition::item_until_clauses(text)
        .into_iter()
        .filter_map(|clause| match clause.parsed.ok()? {
            UntilCondition::PrMerged(pull) => Some(UntilCondition::PrMerged(pull)),
            UntilCondition::IssueClosed(issue) => Some(UntilCondition::IssueClosed(issue)),
            _ => None,
        })
        .collect()
}

/// An agent row that already names its listener as a token, without the
/// prose lead. A `🙋` or `[operator-verify]` row is still a person's wait.
fn agent_token_row(text: &str) -> bool {
    if text.contains("[operator-verify]") || text.contains('🙋') || owner_word_is_human(text) {
        return false;
    }
    let region = &text[owner_region_start(text)..];
    if explicit_owner_label(region) == Some(ActionItemOwner::Human) {
        return false;
    }
    !token_conditions(text).is_empty()
}

/// `#untilcondition`: whether a live queue row is agent work, so its own
/// `until=` tokens gate it. A `🙋` or `[operator-verify]` row, and a row
/// whose owner label is `operator:` or `human (…):`, is a person's wait.
/// The lifecycle projection (`👀`, `⛔ ⟦…⟧`, an attempt handle) is read past.
pub(crate) fn is_agent_work_row(text: &str) -> bool {
    if text.contains("[operator-verify]") || text.contains('🙋') {
        return false;
    }
    let work = agent_doc_element_queue::strip_attempt_projection_prefix(text);
    let region = &work[owner_region_start(work)..];
    explicit_owner_label(region) != Some(ActionItemOwner::Human)
}

fn listener_span(text: &str) -> Option<ListenerSpan> {
    let code = code_ranges(text);
    for clause in clause_ranges(text, &code) {
        let words = words_in(text, clause.clone(), &code);
        let Some(lead_at) = words.iter().position(|word| {
            let lower = text[word.start..word.end].to_ascii_lowercase();
            if !LEADS.contains(&lower.as_str()) {
                return false;
            }
            // `until=pr:merged:…` is a token, not a prose lead.
            !(lower == "until" && text[word.end..].starts_with('='))
        }) else {
            continue;
        };
        let lead = &words[lead_at];
        for word in words.iter().skip(lead_at + 1) {
            let lower = text[word.start..word.end].to_ascii_lowercase();
            let kind = if PULL_SETTLES.contains(&lower.as_str()) {
                Some(SettleKind::Pull)
            } else if ISSUE_SETTLES.contains(&lower.as_str()) {
                Some(SettleKind::Issue)
            } else {
                None
            };
            let Some(kind) = kind else {
                continue;
            };
            return Some(ListenerSpan {
                cond: lead.start..word.end,
                action: text[word.end..clause.end].trim().to_string(),
                kind,
            });
        }
    }
    None
}

fn action_is_agent(action: &str) -> bool {
    let action = action.trim_start_matches(|ch: char| {
        ch.is_whitespace() || matches!(ch, ',' | ';' | ':' | '-' | '.' | '—')
    });
    let action = action.trim();
    if action.is_empty() {
        return false;
    }
    if explicit_owner_label(action) == Some(ActionItemOwner::Human) {
        return false;
    }
    human_owner_signal(action).is_none()
}

fn owner_word_is_human(text: &str) -> bool {
    let item = &text[owner_region_start(text)..];
    if explicit_owner_label(item) != Some(ActionItemOwner::Human) {
        return false;
    }
    let rest = item.trim_start().trim_start_matches(['*', '_']);
    rest.len() >= 5 && rest[..5].eq_ignore_ascii_case("human")
}

struct ScannedRefs {
    pulls: Vec<UntilGithubRef>,
    issues: Vec<UntilGithubRef>,
    shorthands: Vec<(String, String, u64)>,
    bare: Vec<u64>,
    repos: BTreeSet<Repo>,
}

fn owner_region_start(text: &str) -> usize {
    let mut start = text.len() - text.trim_start().len();
    let rest = &text[start..];
    if let Some(after) = rest.strip_prefix("### ") {
        start += rest.len() - after.len();
    }
    let rest = text[start..].trim_start();
    start = text.len() - rest.len();
    let rest = &text[start..];
    if rest.starts_with('🙋') || rest.starts_with('⏳') {
        let glyph = if rest.starts_with('🙋') {
            '🙋'
        } else {
            '⏳'
        };
        start += glyph.len_utf8();
        start += text[start..].len() - text[start..].trim_start().len();
    }
    let rest = &text[start..];
    if let Some((_, item)) = followup_origin_reference(rest) {
        start += item.as_ptr() as usize - rest.as_ptr() as usize;
    }
    start
}

fn clause_ranges(text: &str, code: &[Range<usize>]) -> Vec<Range<usize>> {
    let bytes = text.as_bytes();
    let mut ranges = Vec::new();
    let mut start = 0;
    let mut index = 0;
    while index + 1 < bytes.len() {
        if in_code(code, index) {
            index += 1;
            continue;
        }
        if matches!(bytes[index], b'.' | b';' | b':') && bytes[index + 1] == b' ' {
            ranges.push(start..index);
            start = index + 2;
            index = start;
            continue;
        }
        index += 1;
    }
    ranges.push(start..text.len());
    ranges
}

struct Word {
    start: usize,
    end: usize,
}

fn words_in(text: &str, span: Range<usize>, code: &[Range<usize>]) -> Vec<Word> {
    let bytes = text.as_bytes();
    let mut words = Vec::new();
    let mut index = span.start;
    while index < span.end {
        if in_code(code, index) || !bytes[index].is_ascii_alphanumeric() {
            index += 1;
            continue;
        }
        let start = index;
        while index < span.end && bytes[index].is_ascii_alphanumeric() && !in_code(code, index) {
            index += 1;
        }
        words.push(Word { start, end: index });
    }
    words
}

fn code_ranges(text: &str) -> Vec<Range<usize>> {
    if text.contains('`') {
        agent_doc_markdown_ast::inline_code_ranges(text)
    } else {
        Vec::new()
    }
}

fn in_code(code: &[Range<usize>], at: usize) -> bool {
    code.iter().any(|range| range.contains(&at))
}

fn collect_refs(text: &str, span: Range<usize>, code: &[Range<usize>]) -> ScannedRefs {
    let mut found = ScannedRefs {
        pulls: Vec::new(),
        issues: Vec::new(),
        shorthands: Vec::new(),
        bare: Vec::new(),
        repos: BTreeSet::new(),
    };
    let slice = &text[span.clone()];
    let lower = slice.to_ascii_lowercase();
    let mut search = 0;
    while let Some(rel) = lower[search..].find("github.com/") {
        let at = span.start + search + rel;
        if !in_code(code, at) {
            // `parse_github_url` accepts a string that starts at `github.com/`.
            if let Some(pull) = until_condition::parse_github_url(&text[at..], "pull") {
                found.repos.insert(Repo {
                    owner: pull.owner.clone(),
                    repo: pull.repo.clone(),
                });
                found.pulls.push(pull);
            } else if let Some(issue) = until_condition::parse_github_url(&text[at..], "issues") {
                found.repos.insert(Repo {
                    owner: issue.owner.clone(),
                    repo: issue.repo.clone(),
                });
                found.issues.push(issue);
            }
        }
        search += rel + "github.com/".len();
    }
    let bytes = text.as_bytes();
    let mut index = span.start;
    while index < span.end {
        if bytes[index] == b'#' && !in_code(code, index) && (index == 0 || bytes[index - 1] != b'[')
        {
            let number_start = index + 1;
            let mut number_end = number_start;
            while number_end < span.end && bytes[number_end].is_ascii_digit() {
                number_end += 1;
            }
            if number_end > number_start
                && (number_end == bytes.len() || !bytes[number_end].is_ascii_alphanumeric())
                && let Ok(number) = text[number_start..number_end].parse::<u64>()
                && number > 0
            {
                if let Some((owner, repo)) = owner_repo_before(text, index) {
                    found.repos.insert(Repo {
                        owner: owner.clone(),
                        repo: repo.clone(),
                    });
                    found.shorthands.push((owner, repo, number));
                } else if !bytes
                    .get(index.saturating_sub(1))
                    .is_some_and(u8::is_ascii_alphanumeric)
                {
                    found.bare.push(number);
                }
            }
            index = number_end;
        } else {
            index += 1;
        }
    }
    found.bare.sort();
    found.bare.dedup();
    found
}

fn owner_repo_before(text: &str, hash: usize) -> Option<(String, String)> {
    let bytes = text.as_bytes();
    if hash == 0 || !is_name_byte(bytes[hash - 1]) {
        return None;
    }
    let mut repo_start = hash;
    while repo_start > 0 && is_name_byte(bytes[repo_start - 1]) {
        repo_start -= 1;
    }
    if repo_start == 0 || bytes[repo_start - 1] != b'/' {
        return None;
    }
    let repo = text[repo_start..hash].to_ascii_lowercase();
    let owner_end = repo_start - 1;
    let mut owner_start = owner_end;
    while owner_start > 0 && is_name_byte(bytes[owner_start - 1]) {
        owner_start -= 1;
    }
    if owner_start == owner_end {
        return None;
    }
    let owner = text[owner_start..owner_end].to_ascii_lowercase();
    if owner == "github.com" || owner.is_empty() || repo.is_empty() {
        return None;
    }
    Some((owner, repo))
}

fn is_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')
}

fn sole_pull_repo(text: &str) -> Option<Repo> {
    let code = code_ranges(text);
    let found = collect_refs(text, 0..text.len(), &code);
    // A heading is one explicit pull URL. Shorthands and issues do not make
    // a parent heading, and neither does a row that names several pulls.
    if found.pulls.len() == 1 && found.shorthands.is_empty() {
        let pull = &found.pulls[0];
        return Some(Repo {
            owner: pull.owner.clone(),
            repo: pull.repo.clone(),
        });
    }
    None
}

fn block_repo(entries: &[QueueEntry]) -> Option<Repo> {
    let mut repos = BTreeSet::new();
    for entry in entries {
        let Some(text) = entry_text(entry) else {
            continue;
        };
        if let Some(repo) = sole_pull_repo(text) {
            repos.insert(repo);
        }
        let code = code_ranges(text);
        repos.extend(collect_refs(text, 0..text.len(), &code).repos);
    }
    (repos.len() == 1).then(|| repos.into_iter().next())?
}

fn entry_text(entry: &QueueEntry) -> Option<&str> {
    match entry {
        QueueEntry::Prompt(prompt) | QueueEntry::Completed(prompt) => Some(prompt.text.as_str()),
        QueueEntry::Freeform(line) => Some(line.as_str()),
        _ => None,
    }
}

fn prompt_of(entry: &QueueEntry) -> Option<&QueuePrompt> {
    match entry {
        QueueEntry::Prompt(prompt) | QueueEntry::Completed(prompt) if !prompt.multiline => {
            Some(prompt)
        }
        _ => None,
    }
}

fn held_or_running(text: &str) -> bool {
    attempt_held(text) || in_flight(text)
}

fn attempt_held(text: &str) -> bool {
    let mut rest = text;
    while let Some(start) = rest.find("[#") {
        let after = &rest[start + 2..];
        let Some(end) = after.find(']') else {
            break;
        };
        if after[..end].contains(':') {
            return true;
        }
        rest = &after[end + 1..];
    }
    false
}

fn in_flight(text: &str) -> bool {
    let mut rest = text.trim_start();
    if let Some(after) = rest.strip_prefix("### ") {
        rest = after.trim_start();
    }
    if let Some(after) = rest.strip_prefix('🙋') {
        rest = after.trim_start();
    }
    const MARKERS: &[&str] = &["🚧", "🟡", "☑️", "⚠️", "⛔", "🔄"];
    MARKERS.iter().any(|marker| rest.starts_with(marker))
}

fn strip_leading_wait_glyphs(text: &str) -> String {
    let mut text = text.to_string();
    loop {
        let body = {
            let trimmed = text.trim_start();
            trimmed.strip_prefix("### ").unwrap_or(trimmed).trim_start()
        };
        let glyph = if body.starts_with('🙋') {
            '🙋'
        } else if body.starts_with('⏳') {
            '⏳'
        } else {
            break;
        };
        let glyph_at = text.len() - body.len();
        text.replace_range(glyph_at..glyph_at + glyph.len_utf8(), "");
    }
    if let Some(rest) = text.trim_start().strip_prefix("### ") {
        let prefix_end = text.len() - rest.len();
        format!("{}{}", &text[..prefix_end], rest.trim_start())
    } else {
        text.trim_start().to_string()
    }
}

fn replace_operator_owner(text: &str) -> String {
    let start = owner_region_start(text);
    let Some(len) = leading_operator_label_len(&text[start..]) else {
        return text.to_string();
    };
    let mut out = String::with_capacity(text.len());
    out.push_str(&text[..start]);
    out.push_str("agent:");
    out.push_str(&text[start + len..]);
    out
}

fn leading_operator_label_len(item: &str) -> Option<usize> {
    let bytes = item.as_bytes();
    let mut index = 0;
    while index < bytes.len() && matches!(bytes[index], b'*' | b'_') {
        index += 1;
    }
    let word_start = index;
    while index < bytes.len() && bytes[index].is_ascii_alphabetic() {
        index += 1;
    }
    if !item[word_start..index].eq_ignore_ascii_case("operator") {
        return None;
    }
    while index < bytes.len() && matches!(bytes[index], b'*' | b'_') {
        index += 1;
    }
    while index < bytes.len() && bytes[index].is_ascii_whitespace() {
        index += 1;
    }
    if index < bytes.len() && bytes[index] == b'(' {
        let close = item[index..].find(')')?;
        index += close + 1;
        while index < bytes.len() && matches!(bytes[index], b'*' | b'_') {
            index += 1;
        }
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
    }
    (index < bytes.len() && bytes[index] == b':').then_some(index + 1)
}

fn strip_operator_verify(text: &str) -> String {
    const TAG: &str = "[operator-verify]";
    if !text.contains(TAG) {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(TAG) {
        out.push_str(&rest[..at]);
        rest = &rest[at + TAG.len()..];
        if out.ends_with(' ') && rest.starts_with(' ') {
            rest = rest.trim_start_matches(' ');
        }
    }
    out.push_str(rest);
    out
}

fn insert_until_tokens(text: &str, conditions: &[UntilCondition]) -> String {
    let existing = until_condition::item_until_clauses(text);
    let missing: Vec<String> = conditions
        .iter()
        .filter(|condition| {
            let key = condition.key();
            !existing
                .iter()
                .any(|clause| clause.raw == key || clause.key() == key)
        })
        .map(|condition| format!("until={}", condition.key()))
        .collect();
    if missing.is_empty() {
        return text.to_string();
    }
    let insertion = missing.join(" ");
    let base = agent_doc_element_queue::strip_generated_queue_prompt_id_annotation(text);
    if base == text {
        return format!("{} {insertion}", text.trim_end());
    }
    let mut split = text
        .char_indices()
        .zip(base.chars())
        .find(|((_, left), right)| *left != *right)
        .map_or(base.len().min(text.len()), |((index, _), _)| index);
    while !text.is_char_boundary(split) {
        split -= 1;
    }
    let (work, annotation) = text.split_at(split);
    format!(
        "{} {insertion} {}",
        work.trim_end(),
        annotation.trim_start()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn document(queue: &str) -> String {
        format!("<!-- agent:queue id=\"main\" -->\n{queue}<!-- /agent:queue -->\n")
    }

    const BUG: &str = "\
- ### https://github.com/other/tools/pull/2
- ### https://github.com/haiven-dev/haiven-api/pull/1006
  - 🙋 [#q-9de94fe993f6] follow-up: operator: after #1028 merges, re-run Preflight on haiven-api #1006. [operator-verify] [#q-3eba8a96803b]
";

    #[test]
    fn the_sdk_follow_up_listens_on_1028_not_the_parent_pull() {
        let rewritten = rewrite_prompt_event_listeners(&document(BUG))
            .unwrap()
            .expect("the row encodes a listener");
        let row = rewritten
            .lines()
            .find(|line| line.contains("re-run Preflight"))
            .expect("row survives");
        assert!(row.contains("follow-up: agent:"), "{row}");
        assert!(
            row.contains("until=pr:merged:https://github.com/haiven-dev/haiven-api/pull/1028"),
            "{row}"
        );
        assert!(!row.contains("🙋"), "{row}");
        assert!(!row.contains("[operator-verify]"), "{row}");
        assert!(!row.contains("operator:"), "{row}");
        assert!(!row.contains("pull/1006"), "{row}");
        assert!(row.contains("[#q-9de94fe993f6]"), "{row}");
        assert!(row.contains("[#q-3eba8a96803b]"), "{row}");
        assert!(rewritten.contains("https://github.com/haiven-dev/haiven-api/pull/1006"));
        assert!(
            rewrite_prompt_event_listeners(&rewritten)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn a_person_action_after_the_merge_stays_an_operator_wait() {
        for action in [
            "decide whether to keep the flag",
            "approve the release",
            "re-review the diff",
        ] {
            let queue = format!(
                "- ### https://github.com/haiven-dev/haiven-api/pull/1006\n  - 🙋 [#q-origin] follow-up: operator: after #1028 merges, {action}. [operator-verify] [#q-own]\n"
            );
            assert!(
                !is_deferred_agent_action(&format!(
                    "🙋 [#q-origin] follow-up: operator: after #1028 merges, {action}. [operator-verify] [#q-own]"
                )),
                "{action}"
            );
            assert!(
                rewrite_prompt_event_listeners(&document(&queue))
                    .unwrap()
                    .is_none(),
                "{action}"
            );
        }
    }

    #[test]
    fn a_human_label_is_not_rewritten_even_when_the_action_is_agent_work() {
        let queue = "\
- ### https://github.com/haiven-dev/haiven-api/pull/1006
  - 🙋 [#q-origin] follow-up: human (reviewer): after #1028 merges, re-run Preflight. [operator-verify] [#q-own]
";
        assert!(
            rewrite_prompt_event_listeners(&document(queue))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn an_explicit_url_and_an_issue_close_encode_their_own_artifact() {
        let queue = "\
- ### 🙋 [#q-a] follow-up: operator: after https://github.com/acme/widgets/pull/482 merges, run the smoke test. [operator-verify] [#q-smoke]
- ### 🙋 [#q-b] follow-up: operator: once https://github.com/acme/widgets/issues/7 is closed, rotate the token. [operator-verify] [#q-issue]
";
        let rewritten = rewrite_prompt_event_listeners(&document(queue))
            .unwrap()
            .unwrap();
        assert!(
            rewritten.contains("until=pr:merged:https://github.com/acme/widgets/pull/482"),
            "{rewritten}"
        );
        assert!(
            rewritten.contains("until=issue:closed:https://github.com/acme/widgets/issues/7"),
            "{rewritten}"
        );
        assert!(!rewritten.contains("[operator-verify]"), "{rewritten}");
    }

    #[test]
    fn several_pulls_in_one_condition_each_get_a_token() {
        let queue = "\
- ### https://github.com/acme/widgets/pull/1
  - 🙋 follow-up: operator: after #498, #511 and #508 have merged, rebase the branch. [operator-verify] [#q-many]
";
        let rewritten = rewrite_prompt_event_listeners(&document(queue))
            .unwrap()
            .unwrap();
        for number in [498, 511, 508] {
            assert!(
                rewritten.contains(&format!(
                    "until=pr:merged:https://github.com/acme/widgets/pull/{number}"
                )),
                "{rewritten}"
            );
        }
    }

    #[test]
    fn prose_that_is_not_a_listener_stays() {
        assert!(!is_deferred_agent_action(
            "approve and merge #1028 after CI is green"
        ));
        assert!(!is_deferred_agent_action(
            "hereafter the mergesort finishes, re-run the suite"
        ));
        assert!(!is_deferred_agent_action("after #1028 merges"));
        assert!(is_deferred_agent_action(
            "operator: after #1028 merges, re-run Preflight on haiven-api #1006."
        ));
    }

    #[test]
    fn an_in_flight_row_is_not_rewritten() {
        let queue = "\
- ### https://github.com/haiven-dev/haiven-api/pull/1006
  - 🚧 🙋 [#subagent:worker#1] [#q-origin] follow-up: operator: after #1028 merges, re-run Preflight. [operator-verify] [#q-own]
";
        assert!(
            rewrite_prompt_event_listeners(&document(queue))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn an_agent_token_without_the_prose_lead_is_parkable() {
        let queue = "\
- ### [#q-origin] follow-up: agent: rebase the branch until=pr:merged:https://github.com/acme/widgets/pull/240 [#q-own]
";
        let listeners = parkable_listeners(&document(queue)).unwrap();
        assert_eq!(listeners.len(), 1, "{listeners:?}");
        assert!(
            listeners[0].conditions.iter().any(|condition| {
                condition.key() == "pr:merged:https://github.com/acme/widgets/pull/240"
            }),
            "{listeners:?}"
        );
        assert!(
            rewrite_prompt_event_listeners(&document(queue))
                .unwrap()
                .is_none()
        );
    }
}
