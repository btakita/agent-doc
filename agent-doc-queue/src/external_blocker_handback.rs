//! `#externalblockerhandback`: a worker hand-back blocked on an outside
//! dependency.
//!
//! A subagent sometimes finds that its row cannot advance until something no
//! agent controls happens: another pull request merges, a coworker answers, a
//! vendor ships a fix. haiven-dev `tasks/sdk/sdk-dev.md` (2026-12-06) showed
//! the failure: the #448 worker's fix lived in PR #461, which a coworker would
//! merge the next day. The address gate rejected the hand-back because the fix
//! was not on #448's head, the row went back to `📥`, and closeout refused to
//! end with a pending subagent row undispatched. The coordinator could only
//! fail the row (terminal `❌`), keep a worker polling overnight, or leave the
//! row pending and be refused again.
//!
//! The worker now names the dependency on one line of its hand-back:
//!
//! ```text
//! BLOCKED-BEHIND #pr461 waiting on https://github.com/o/r/pull/461 to merge
//! ```
//!
//! `queue report-complete` then records the blocker where the queue already
//! reads blockers: a `(stays open: blocked behind #<id>; <reason>)` clause on
//! the row's tracked item ([`crate::queue_blocked`]). The row projects `⛔`,
//! drains and subagent dispatch skip it, closeout counts it as quiescent
//! `blocked`, and the claim is released. The row returns to `📥` on its own
//! when the clause changes, the operator disregards the edge, or the decision
//! graph settles the id (its linked pull request closes).
//!
//! A row that names an open tracked item (`do [#id]`, `[#id] ...`) gets the
//! clause on that item. A free-text row has no tracked item, so the plan adds
//! a backlog item `wait-<id>` that carries the clause and links the row to it
//! with a leading `[#wait-<id>]`, the same shape an operator writes by hand.
//!
//! An all-digit id (`#461`) is a pull request or issue number, which the
//! blocker derivation reads as a reference and never as a blocker, so it is
//! recorded as `#pr461`.
//!
//! `#untilcondition`: when the dependency is something the controller can
//! observe, the clause is a typed condition instead, `(stays open: until
//! <condition>; <reason>)`, which background maintenance settles with no model
//! turn ([`crate::until_condition`]). The worker may write it explicitly,
//!
//! ```text
//! BLOCKED-BEHIND until=pr:merged:https://github.com/o/r/pull/461 review fixes land there
//! BLOCKED-BEHIND #vendor until=time:2026-12-08T09:00Z the vendor ships Monday
//! ```
//!
//! or the plan recognizes it from the reason of a `#<id>` line: the pull
//! request (`pr:merged`) or issue (`issue:closed`) link whose number the id
//! carries, else the only one the reason links, skipping the row's own links;
//! failing that, one `until <iso>` / `after <iso>` instant (`time:<iso>`).
//! An ambiguous or unrecognized dependency keeps the `blocked behind` clause.
//! The row projects `⛔ ⟦blocked by until-<kind>⟧` and returns to `📥` once
//! the condition is recorded met.
//!
//! This module is pure: document text in, document text out.

use agent_doc_element::{element, todo};
use agent_doc_element_backlog::backlog::{self, PendingItem, PendingListMarker, PendingState};
use agent_doc_element_queue::QueueItemIdentity;
use anyhow::{Context, Result, bail};

use crate::until_condition::{self, UntilClause, UntilCondition, UntilGithubRef};

/// The line lead that names an outside dependency in a worker hand-back.
pub const BLOCKED_BEHIND_LEAD: &str = "BLOCKED-BEHIND";

/// Prefix of the backlog item created for a free-text row.
pub const WAIT_ITEM_PREFIX: &str = "wait-";

/// Longest reason, in characters, recorded in the clause.
const MAX_REASON_CHARS: usize = 400;

/// Most words an explicit `until=` condition spans (`issue:comment-after
/// <url> <ts>` is three).
const MAX_CONDITION_WORDS: usize = 4;

/// Separators accepted between the hand-back's fields.
const FIELD_SEPARATORS: [char; 6] = [':', ';', ',', '-', '\u{2013}', '\u{2014}'];

/// The outside dependency a hand-back names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalBlocker {
    /// Blocker id, lowercase, without `#`. Never all digits. For a typed
    /// hand-back without a `#<id>` it is derived from the condition
    /// (`pr461`, `issue12`, `time-2026-12-07`) and names only the created
    /// `wait-<id>` item.
    pub id: String,
    /// One-line reason, sanitized so the clause stays balanced and cites no
    /// other id. Empty only for a typed hand-back that gave none.
    pub reason: String,
    /// `#untilcondition`: the typed condition that releases the row, written
    /// as `until=<condition>` or recognized from the reason (a pull request
    /// or issue link, an `until <iso>` instant). `None` records the free-text
    /// `blocked behind #<id>` clause.
    pub until: Option<UntilCondition>,
}

impl ExternalBlocker {
    /// The stays-open clause recorded on the tracked item: `(stays open:
    /// until <condition>; <reason>)` for a typed blocker, else `(stays open:
    /// blocked behind #<id>; <reason>)`.
    pub fn clause(&self) -> String {
        match &self.until {
            Some(condition) if self.reason.is_empty() => {
                format!("(stays open: until {})", condition.key())
            }
            Some(condition) => {
                format!("(stays open: until {}; {})", condition.key(), self.reason)
            }
            None => format!("(stays open: blocked behind #{}; {})", self.id, self.reason),
        }
    }

    /// The label the queue's blocker derivation reports for the recorded
    /// clause: the blocker id, or `until-<kind>` for a typed condition.
    pub fn blocker_label(&self) -> String {
        match &self.until {
            Some(condition) => UntilClause {
                raw: condition.key(),
                parsed: Ok(condition.clone()),
                form: until_condition::ClauseForm::Until,
            }
            .blocker_label(),
            None => self.id.clone(),
        }
    }

    /// This blocker with a typed condition recognized from its reason, when
    /// it has none yet (`#untilcondition`).
    ///
    /// A GitHub pull request link becomes `pr:merged`, an issue link
    /// `issue:closed`. When the id carries a number (`#pr461`, `#461`,
    /// `#issue12`), the link with that number is chosen; otherwise the reason
    /// must link exactly one pull request or issue. Links in `own_text` (the
    /// row and its tracked item) are the row's own work, never its
    /// dependency, and are skipped. Without a link, one `until <iso>` or
    /// `after <iso>` instant becomes `time:<iso>`. Anything ambiguous keeps
    /// the free-text clause.
    pub fn with_recognized_condition(mut self, own_text: &str) -> Self {
        if self.until.is_none() {
            self.until = recognize_condition(&self.id, &self.reason, own_text);
        }
        self
    }
}

/// Parse the first `BLOCKED-BEHIND` line of `response`.
///
/// Two shapes are accepted:
///
/// - `BLOCKED-BEHIND #<id> <reason>`: both the id and the reason are required;
/// - `BLOCKED-BEHIND [#<id>] until=<condition> [<reason>]`: a typed
///   condition (`#untilcondition`) in the document's token form, such as
///   `until=pr:merged:<pull URL>`, `until=issue:closed:<issue URL>` or
///   `until=time:<iso>`. The space-separated `until=pr:merged <pull URL>` is
///   also accepted here. Either way the recorded clause spells the condition
///   canonically, so it round-trips through
///   [`until_condition::item_until_clauses`]. The condition
///   ends at the first `;` or after the fewest words that parse.
///
/// The line may carry a list marker or backticks. A separator (`:`, `;`,
/// `,`, or a dash) after the id is optional. A line that is not a blocker
/// yields `Ok(None)`; a line whose explicit `until=` condition is
/// unsupported or malformed is an error naming the vocabulary, so the worker
/// fixes the condition instead of the hand-back silently requeueing.
pub fn parse_external_blocker(response: &str) -> Result<Option<ExternalBlocker>> {
    for line in response.lines() {
        if let Some(parsed) = parse_line(line) {
            return parsed.map(Some);
        }
    }
    Ok(None)
}

fn parse_line(line: &str) -> Option<Result<ExternalBlocker>> {
    let mut text = line.trim();
    for marker in ["- ", "* ", "+ "] {
        if let Some(rest) = text.strip_prefix(marker) {
            text = rest.trim_start();
            break;
        }
    }
    let text = text.trim_matches('`').trim();
    let rest = text.strip_prefix(BLOCKED_BEHIND_LEAD)?;
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let mut rest = rest.trim_start();
    let mut id = None;
    if let Some(after_hash) = rest.strip_prefix('#') {
        let raw_id: String = after_hash
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
            .collect();
        let normalized = raw_id
            .replace('_', "-")
            .trim_matches('-')
            .to_ascii_lowercase();
        if normalized.is_empty() {
            return None;
        }
        id = Some(if normalized.chars().all(|c| c.is_ascii_digit()) {
            format!("pr{normalized}")
        } else {
            normalized
        });
        rest = after_hash[raw_id.len()..]
            .trim_start_matches('`')
            .trim_start();
    }
    let mut until = None;
    let typed = rest.trim_start_matches(FIELD_SEPARATORS).trim_start();
    if typed.starts_with(until_condition::UNTIL_ATTR) {
        let (condition, after) = match take_until(typed) {
            Ok(taken) => taken,
            Err(err) => return Some(Err(err)),
        };
        until = Some(condition);
        rest = after;
    } else if id.is_none() {
        return None;
    }
    let reason = rest
        .trim_start_matches('`')
        .trim_start()
        .trim_start_matches(FIELD_SEPARATORS)
        .trim();
    let reason = sanitize_reason(reason);
    if reason.is_empty() && until.is_none() {
        return None;
    }
    let id = match (id, &until) {
        (Some(id), _) => id,
        (None, Some(condition)) => condition_id(condition),
        (None, None) => return None,
    };
    Some(Ok(ExternalBlocker { id, reason, until }))
}

/// Split `until=<condition> <rest>` into the parsed condition and the text
/// after it.
fn take_until(text: &str) -> Result<(UntilCondition, &str)> {
    let body = &text[until_condition::UNTIL_ATTR.len()..];
    let scope = &body[..body.find(';').unwrap_or(body.len())];
    let word_ends: Vec<usize> = scope
        .char_indices()
        .filter(|(at, ch)| {
            !ch.is_whitespace()
                && scope[at + ch.len_utf8()..]
                    .chars()
                    .next()
                    .is_none_or(char::is_whitespace)
        })
        .map(|(at, ch)| at + ch.len_utf8())
        .take(MAX_CONDITION_WORDS)
        .collect();
    let mut last_error = None;
    for end in &word_ends {
        let candidate = scope[..*end].trim().trim_end_matches([',', '.']);
        match until_condition::parse_condition(candidate) {
            Ok(condition) => return Ok((condition, &body[*end..])),
            Err(err) => last_error = Some((candidate.to_string(), err)),
        }
    }
    let (raw, parsed) = last_error.unwrap_or_else(|| {
        (
            String::new(),
            until_condition::parse_condition("").unwrap_err(),
        )
    });
    let diagnostic = UntilClause {
        raw: raw.clone(),
        parsed: Err(parsed),
        form: until_condition::ClauseForm::Until,
    }
    .diagnostic()
    .unwrap_or_else(|| format!("condition `{raw}` does not parse"));
    bail!(
        "the BLOCKED-BEHIND hand-back names `until={raw}`, which the queue cannot evaluate: \
         {diagnostic}. Hand back a supported condition, or `BLOCKED-BEHIND #<id> <reason>` \
         (#externalblockerhandback, #untilcondition)"
    )
}

/// The blocker id a typed hand-back without `#<id>` records: it names only
/// the created `wait-<id>` item.
fn condition_id(condition: &UntilCondition) -> String {
    match condition {
        UntilCondition::PrMerged(pr) => format!("pr{}", pr.number),
        UntilCondition::IssueClosed(issue) => format!("issue{}", issue.number),
        UntilCondition::Time { at } => {
            let day: String = until_condition::format_utc(*at).chars().take(10).collect();
            format!("time-{day}")
        }
        #[allow(unreachable_patterns)]
        _ => "until".to_string(),
    }
}

/// The number an id such as `pr461`, `issue12` or `461` carries.
fn id_number(id: &str) -> Option<u64> {
    let digits = id
        .strip_prefix("pr")
        .or_else(|| id.strip_prefix("issue"))
        .unwrap_or(id);
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// Every GitHub pull request or issue `text` links, as conditions, in order
/// and deduplicated.
fn linked_github_conditions(text: &str) -> Vec<UntilCondition> {
    const HOST: &str = "github.com/";
    let mut out: Vec<UntilCondition> = Vec::new();
    let lower = text.to_ascii_lowercase();
    let mut from = 0;
    while let Some(rel) = lower[from..].find(HOST) {
        let at = from + rel;
        from = at + HOST.len();
        let end = text[at..]
            .find(|c: char| {
                c.is_whitespace() || matches!(c, '\'' | '"' | '<' | '>' | '(' | ')' | '[' | ']')
            })
            .map_or(text.len(), |offset| at + offset);
        let url = text[at..end].trim_end_matches(['.', ',', ';', ':']);
        let condition = until_condition::parse_github_url(url, "pull")
            .map(UntilCondition::PrMerged)
            .or_else(|| {
                until_condition::parse_github_url(url, "issues").map(UntilCondition::IssueClosed)
            });
        if let Some(condition) = condition
            && !out.contains(&condition)
        {
            out.push(condition);
        }
    }
    out
}

fn github_ref(condition: &UntilCondition) -> Option<&UntilGithubRef> {
    match condition {
        UntilCondition::PrMerged(found) | UntilCondition::IssueClosed(found) => Some(found),
        #[allow(unreachable_patterns)]
        _ => None,
    }
}

/// See [`ExternalBlocker::with_recognized_condition`].
fn recognize_condition(id: &str, reason: &str, own_text: &str) -> Option<UntilCondition> {
    let own: Vec<UntilGithubRef> = linked_github_conditions(own_text)
        .iter()
        .filter_map(github_ref)
        .cloned()
        .collect();
    let links: Vec<UntilCondition> = linked_github_conditions(reason)
        .into_iter()
        .filter(|condition| github_ref(condition).is_some_and(|found| !own.contains(found)))
        .collect();
    let candidates: Vec<UntilCondition> = match id_number(id) {
        Some(number) => links
            .iter()
            .filter(|condition| github_ref(condition).is_some_and(|found| found.number == number))
            .cloned()
            .collect(),
        None => links.clone(),
    };
    if let [only] = candidates.as_slice() {
        return Some(only.clone());
    }
    if !links.is_empty() {
        return None;
    }
    let mut instants = Vec::new();
    let words: Vec<&str> = reason.split_whitespace().collect();
    for pair in words.windows(2) {
        let lead = pair[0].to_ascii_lowercase();
        if !matches!(lead.as_str(), "until" | "after") {
            continue;
        }
        let token = pair[1].trim_end_matches([',', '.', ';', ':', ']']);
        let dated = token.len() >= 10
            && token.as_bytes()[..4].iter().all(u8::is_ascii_digit)
            && token.as_bytes()[4] == b'-';
        if let Some(at) = dated
            .then(|| until_condition::parse_instant(token))
            .flatten()
            && !instants.contains(&at)
        {
            instants.push(at);
        }
    }
    match instants.as_slice() {
        [at] => Some(UntilCondition::Time { at: *at }),
        _ => None,
    }
}

/// One line, balanced, and citing no `#id` of its own: a `#id` in the reason
/// would join the clause's cited ids and could turn the external clause into
/// a tracked one that a closed item never blocks. A `#` inside a URL fragment
/// (`pull/448#issuecomment-1`) follows an alphanumeric and is not an id.
fn sanitize_reason(reason: &str) -> String {
    let mut out = String::with_capacity(reason.len());
    let mut previous: Option<char> = None;
    let mut chars = reason.chars().peekable();
    while let Some(ch) = chars.next() {
        let mapped = match ch {
            '(' => '[',
            ')' => ']',
            '\n' | '\r' | '\t' => ' ',
            '#' if !previous.is_some_and(char::is_alphanumeric)
                && chars
                    .peek()
                    .is_some_and(|next| next.is_ascii_alphanumeric()) =>
            {
                previous = Some(ch);
                continue;
            }
            other => other,
        };
        out.push(mapped);
        previous = Some(mapped);
    }
    let collapsed = out.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(MAX_REASON_CHARS).collect()
}

/// What [`plan_external_blocker`] changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalBlockerPlan {
    /// The successor document.
    pub content: String,
    /// The tracked item that carries the clause.
    pub tracked_id: String,
    /// True when the plan added the tracked item (a free-text row).
    pub created_item: bool,
    /// The relinked row's text before and after, for a free-text row.
    pub relinked_row: Option<(String, String)>,
    /// The blocker as recorded, with any typed condition recognized from its
    /// reason ([`ExternalBlocker::with_recognized_condition`]).
    pub blocker: ExternalBlocker,
}

/// Record `blocker` for the queue row whose claim identity is `identity`.
///
/// `item_text` is the claim's row text, used for the created backlog item's
/// description. A blocker without a typed condition gets one recognized from
/// its reason, skipping links the row or its tracked item already carry
/// (`#untilcondition`). The plan refuses when the row cannot be found, or
/// when the recorded clause would not block the row (for example, the id
/// names an item this document already closed).
pub fn plan_external_blocker(
    content: &str,
    identity: &QueueItemIdentity,
    item_text: &str,
    blocker: &ExternalBlocker,
) -> Result<ExternalBlockerPlan> {
    if let QueueItemIdentity::Id(id) = identity {
        let id = backlog::normalize_pending_id(id);
        if open_tracked_ids(content).contains(&id) {
            let own_text = format!("{item_text}\n{}", open_item_line(content, &id));
            let blocker = blocker.clone().with_recognized_condition(&own_text);
            let updated = annotate_tracked_item(content, &id, &blocker)?;
            ensure_blocked(&updated, &id, &blocker)?;
            let (updated, relinked_row) =
                match restate_met_row_condition(&updated, identity, &id, &blocker)? {
                    Some((restated, old_row, new_row)) => (restated, Some((old_row, new_row))),
                    None => (updated, None),
                };
            return Ok(ExternalBlockerPlan {
                content: updated,
                tracked_id: id,
                created_item: false,
                relinked_row,
                blocker,
            });
        }
    }
    if let Some(reused) = reuse_open_resume(content, identity, item_text, blocker)? {
        return Ok(reused);
    }
    let blocker = &blocker.clone().with_recognized_condition(item_text);
    let tracked_id = unique_wait_id(content, &blocker.id);
    let (relinked, old_row, new_row) = relink_row(content, identity, &tracked_id)?;
    let updated = append_backlog_item(&relinked, &tracked_id, item_text, blocker)?;
    ensure_blocked(&updated, &tracked_id, blocker)?;
    let blockers = crate::queue_blocked::QueueBlockers::from_content(&updated);
    anyhow::ensure!(
        blockers.tracked_item_blocks_row(&new_row),
        "the relinked row {new_row:?} does not resolve to tracked item #{tracked_id} \
         (#externalblockerhandback)"
    );
    Ok(ExternalBlockerPlan {
        content: updated,
        tracked_id,
        created_item: true,
        relinked_row: Some((old_row, new_row)),
        blocker: blocker.clone(),
    })
}

/// `#untilcondition`: when a typed park holds a row whose own `until=` token
/// names a condition already recorded met for `tracked_id`, rewrite that
/// token to the condition that now holds it. The tracked item decides the
/// gate either way (`queue_row_conditions` skips a tracked row's tokens), but
/// the row is what the operator reads: left alone, a row that ran after
/// `until=pr:merged:<A>` merged and was parked again on `<B>` paints `⛔
/// ⟦blocked by until-pr-merged⟧ ... until=pr:merged:<A>`, a met condition, and
/// reads as stuck. A token that is still pending is a live gate and stays.
///
/// Returns the successor and the row's text before and after, or `None` when
/// the row is not one live prompt, already names the condition, or states no
/// met token.
fn restate_met_row_condition(
    content: &str,
    identity: &QueueItemIdentity,
    tracked_id: &str,
    blocker: &ExternalBlocker,
) -> Result<Option<(String, String, String)>> {
    let Some(condition) = &blocker.until else {
        return Ok(None);
    };
    if !content.contains(until_condition::UNTIL_ATTR) {
        return Ok(None);
    }
    let hits = prompt_hits_for_identity(content, identity)?;
    let [(start, text)] = hits.as_slice() else {
        return Ok(None);
    };
    let start = *start;
    let line_end = content[start..]
        .find('\n')
        .map_or(content.len(), |offset| start + offset);
    let line = &content[start..line_end];
    let new_key = condition.key();
    let met = until_condition::met_keys(content);
    let mut stale = None;
    for span in until_condition::until_token_spans(line) {
        let Ok(parsed) = until_condition::parse_condition(&line[span.clone()]) else {
            continue;
        };
        let key = parsed.key();
        if key == new_key {
            return Ok(None);
        }
        if stale.is_none() && met.contains(&(tracked_id.to_string(), key)) {
            stale = Some(span);
        }
    }
    let Some(span) = stale else {
        return Ok(None);
    };
    let old_token = format!("{}{}", until_condition::UNTIL_ATTR, &line[span.clone()]);
    let new_token = format!("{}{new_key}", until_condition::UNTIL_ATTR);
    anyhow::ensure!(
        text.contains(&old_token),
        "locate `{old_token}` in queue row {text:?} (#untilcondition)"
    );
    let old_value = &line[span.clone()];
    let mut updated = String::with_capacity(content.len() + new_key.len());
    updated.push_str(&content[..start + span.start]);
    updated.push_str(&new_key);
    updated.push_str(&content[start + span.end..]);
    let updated = restate_resume_quote(&updated, tracked_id, old_value, &new_key);
    let new_text = text.replacen(&old_token, &new_token, 1);
    Ok(Some((updated, text.clone(), new_text)))
}

/// Rewrite the same `until=` token inside tracked item `tracked_id`'s
/// `Run queue row \`…\`` quote, so the quote keeps keying as the restated
/// row ([`parked_row_key`]) and the row still represents its resume item
/// (`#untilcondition`). The quote is inline code, so it never gates anything.
fn restate_resume_quote(
    content: &str,
    tracked_id: &str,
    old_value: &str,
    new_value: &str,
) -> String {
    const QUOTE_OPEN: &str = "Run queue row `";
    let old_short = shorten_github_links(old_value);
    let mut offset = 0;
    for line in content.split_inclusive('\n') {
        if !line_is_open_item(line, tracked_id) {
            offset += line.len();
            continue;
        }
        let Some(open) = line.find(QUOTE_OPEN).map(|at| at + QUOTE_OPEN.len()) else {
            return content.to_string();
        };
        let Some(close) = line[open..].find('`').map(|at| open + at) else {
            return content.to_string();
        };
        let quote = &line[open..close];
        let Some(span) = until_condition::until_token_spans(quote)
            .into_iter()
            .find(|span| shorten_github_links(&quote[span.clone()]) == old_short)
        else {
            return content.to_string();
        };
        let at = offset + open + span.start;
        let mut updated = String::with_capacity(content.len() + new_value.len());
        updated.push_str(&content[..at]);
        updated.push_str(&shorten_github_links(new_value));
        updated.push_str(&content[offset + open + span.end..]);
        return updated;
    }
    content.to_string()
}

/// Open ids the blocker derivation reads clauses from: backlog-family and
/// review items, and open Todos.
fn open_tracked_ids(content: &str) -> std::collections::HashSet<String> {
    let mut open = std::collections::HashSet::new();
    let Ok(components) = element::parse(content) else {
        return open;
    };
    for comp in &components {
        if !(element::is_backlog_component(&comp.name) || element::is_review_component(&comp.name))
        {
            continue;
        }
        let (_, items, _) = backlog::parse_items(comp.content(content));
        open.extend(
            items
                .into_iter()
                .filter(|item| !item.is_done())
                .map(|item| backlog::normalize_pending_id(&item.id))
                .filter(|id| !id.is_empty()),
        );
    }
    let todos = todo::OwnedTodoIndex::from_components(content, &components);
    open.extend(
        todos
            .open_ids()
            .iter()
            .map(|id| backlog::normalize_pending_id(id))
            .filter(|id| !id.is_empty()),
    );
    open
}

/// Refuse a plan whose clause does not block `tracked_id`.
fn ensure_blocked(content: &str, tracked_id: &str, blocker: &ExternalBlocker) -> Result<()> {
    let blockers = crate::queue_blocked::QueueBlockers::from_content(content);
    let blocked_by = blockers.blockers_for_id(tracked_id).unwrap_or_default();
    if let Some(condition) = &blocker.until {
        let label = blocker.blocker_label();
        let met =
            until_condition::met_keys(content).contains(&(tracked_id.to_string(), condition.key()));
        anyhow::ensure!(
            !met && blocked_by.contains(&label),
            "recording `until {}` does not block #{tracked_id}: the condition is already \
             recorded met, or `{label}` is disregarded in this document. Name a condition \
             that is still false (#externalblockerhandback, #untilcondition)",
            condition.key(),
        );
        return Ok(());
    }
    anyhow::ensure!(
        blocked_by.iter().any(|id| id == &blocker.id),
        "recording `blocked behind #{}` does not block #{tracked_id}: #{} is already closed, \
         settled, or disregarded in this document. Name the dependency that is still open \
         (#externalblockerhandback)",
        blocker.id,
        blocker.id,
    );
    Ok(())
}

/// Append the clause to the first line of tracked item `id`. A clause that
/// already cites the blocker is left alone.
fn annotate_tracked_item(content: &str, id: &str, blocker: &ExternalBlocker) -> Result<String> {
    let components = element::parse(content).context("parse document components")?;
    for comp in &components {
        let tracked = element::is_backlog_component(&comp.name)
            || element::is_review_component(&comp.name)
            || todo::is_todo_component(&comp.name);
        if !tracked {
            continue;
        }
        let body = comp.content(content);
        let mut offset = comp.open_end;
        for line in body.split_inclusive('\n') {
            if line_is_open_item(line, id) {
                let recorded = match &blocker.until {
                    Some(condition) => until_condition::item_until_clauses(line)
                        .iter()
                        .any(|clause| clause.key() == condition.key()),
                    None => {
                        crate::queue_blocked::stays_open_blocker_ids(line).contains(&blocker.id)
                    }
                };
                if recorded {
                    return Ok(content.to_string());
                }
                let end = offset + line.trim_end().len();
                let mut updated = String::with_capacity(content.len() + blocker.reason.len() + 48);
                updated.push_str(&content[..end]);
                updated.push(' ');
                updated.push_str(&blocker.clause());
                updated.push_str(&content[end..]);
                return Ok(updated);
            }
            offset += line.len();
        }
    }
    bail!("tracked item #{id} has no open item line to record the blocker on")
}

/// The first line of open tracked item `id` without its stays-open clauses,
/// or empty when there is none. A clause records a dependency (perhaps this
/// same one, from an earlier report), not the item's own work.
fn open_item_line(content: &str, id: &str) -> String {
    let line = content
        .lines()
        .find(|line| line_is_open_item(line, id))
        .unwrap_or_default();
    let mut out = String::with_capacity(line.len());
    let mut from = 0;
    for body in crate::queue_blocked::stays_open_clause_bodies(line) {
        // A body starts after the `(stays open:` phrase and ends before `)`.
        let body_at = body.as_ptr() as usize - line.as_ptr() as usize;
        let start = body_at.saturating_sub(crate::queue_blocked::STAYS_OPEN_CLAUSE_OPEN.len());
        out.push_str(&line[from.min(start)..start]);
        from = (body_at + body.len() + 1).min(line.len());
    }
    out.push_str(&line[from.min(line.len())..]);
    out
}

/// True when `line` is the open item line `- [ ] [#id] ...` (any open
/// checkbox state, bullet or ordered marker).
fn line_is_open_item(line: &str, id: &str) -> bool {
    let trimmed = line.trim_start();
    let after_marker = if let Some(rest) = trimmed.strip_prefix("- ") {
        rest
    } else if let Some(rest) = trimmed.strip_prefix("* ") {
        rest
    } else {
        let digits = trimmed.chars().take_while(char::is_ascii_digit).count();
        match trimmed[digits..].strip_prefix(". ") {
            Some(rest) if digits > 0 => rest,
            _ => return false,
        }
    };
    let Some(after_open) = after_marker.trim_start().strip_prefix('[') else {
        return false;
    };
    let Some((state, after_box)) = after_open.split_once(']') else {
        return false;
    };
    if state.eq_ignore_ascii_case("x") {
        return false;
    }
    let Some(rest) = after_box.trim_start().strip_prefix("[#") else {
        return false;
    };
    let Some((own, _)) = rest.split_once(']') else {
        return false;
    };
    backlog::normalize_pending_id(own) == id
}

/// A second park of the same free-text row reuses the open resume item.
///
/// `Ok(None)` lets the caller mint a new id: no open resume matches, the row
/// is already linked to a different id, or the reused clause would not block.
fn reuse_open_resume(
    content: &str,
    identity: &QueueItemIdentity,
    item_text: &str,
    blocker: &ExternalBlocker,
) -> Result<Option<ExternalBlockerPlan>> {
    let hits = prompt_hits_for_identity(content, identity)?;
    let [(.., text)] = hits.as_slice() else {
        return Ok(None);
    };
    let key = parked_key_for_row(content, identity).unwrap_or_else(|| parked_row_key(item_text));
    let open_ids = open_resume_ids_for_key(content, &key);
    if key.is_empty() || open_ids.is_empty() {
        return Ok(None);
    }
    let linked = leading_bracket_id(text);
    let Some(tracked_id) = linked
        .clone()
        .filter(|id| open_ids.iter().any(|open| open == id))
        .or_else(|| linked.is_none().then(|| open_ids[0].clone()))
    else {
        // The row already carries a different `[#id]`. Prefixing another one
        // would stack links. The mint path reports that row.
        return Ok(None);
    };
    let blocker = blocker.clone().with_recognized_condition(item_text);
    let (updated, relinked_row) = if contains_bracket_id(text, &tracked_id) {
        (content.to_string(), None)
    } else {
        let (relinked, old_row, new_row) = relink_row(content, identity, &tracked_id)?;
        (relinked, Some((old_row, new_row)))
    };
    let updated = annotate_tracked_item(&updated, &tracked_id, &blocker)?;
    if ensure_blocked(&updated, &tracked_id, &blocker).is_err() {
        return Ok(None);
    }
    let (updated, relinked_row) =
        match restate_met_row_condition(&updated, identity, &tracked_id, &blocker)? {
            Some((restated, old_row, new_row)) => (
                restated,
                Some((relinked_row.map_or(old_row, |(old, _)| old), new_row)),
            ),
            None => (updated, relinked_row),
        };
    Ok(Some(ExternalBlockerPlan {
        content: updated,
        tracked_id,
        created_item: false,
        relinked_row,
        blocker,
    }))
}

/// Parked-row key of the queue row `identity` names, including its parent
/// pull request. `None` when that row is not a single live prompt.
fn parked_key_for_row(content: &str, identity: &QueueItemIdentity) -> Option<String> {
    let components = element::parse(content).ok()?;
    let mut keys = Vec::new();
    for comp in components.iter().filter(|comp| comp.name == "queue") {
        let body = comp.content(content);
        let Ok(spans) = crate::document_queue::parse_spans(body) else {
            continue;
        };
        let entries: Vec<_> = spans.iter().map(|(entry, _)| entry.clone()).collect();
        for (index, (entry, _)) in spans.iter().enumerate() {
            let crate::document_queue::QueueEntry::Prompt(prompt) = entry else {
                continue;
            };
            if crate::queue_claim::claim_identity_at(&entries, index).as_ref() != Some(identity)
                && &crate::queue_claim::claim_identity(&prompt.text) != identity
            {
                continue;
            }
            let Some(nested) = crate::document_queue::resume_nest_text(&entries, index) else {
                continue;
            };
            keys.push(parked_row_key(&nested));
        }
    }
    (keys.len() == 1).then(|| keys.remove(0))
}

/// Open resume items whose quoted row keys as `key`, in id order.
fn open_resume_ids_for_key(content: &str, key: &str) -> Vec<String> {
    let mut ids: Vec<String> = open_resume_keys(content)
        .into_iter()
        .filter(|(_, item_key)| item_key == key)
        .map(|(id, _)| id)
        .collect();
    ids.sort();
    ids
}

/// Id of an open `Run queue row \`…\`` backlog item, keyed by its parked row.
pub(crate) fn open_resume_keys(content: &str) -> std::collections::HashMap<String, String> {
    let mut out = std::collections::HashMap::new();
    let Ok(components) = element::parse(content) else {
        return out;
    };
    for comp in &components {
        if !element::is_backlog_component(&comp.name) {
            continue;
        }
        let (_, items, _) = backlog::parse_items(comp.content(content));
        for item in items {
            if item.is_done() || item.id.is_empty() {
                continue;
            }
            let Some(quote) = external_blocker_resume_quote(&item.text) else {
                continue;
            };
            let key = parked_row_key(quote);
            if key.is_empty() {
                continue;
            }
            out.insert(backlog::normalize_pending_id(&item.id), key);
        }
    }
    out
}

/// Parked-row keys of live and completed queue rows that are not `do [#id]`
/// resume mirrors. A struck row still represents its work.
pub(crate) fn represented_parked_keys(content: &str) -> std::collections::HashSet<String> {
    let mut keys = std::collections::HashSet::new();
    let Ok(components) = element::parse(content) else {
        return keys;
    };
    for comp in components.iter().filter(|comp| comp.name == "queue") {
        let Ok(entries) = crate::document_queue::parse(comp.content(content)) else {
            continue;
        };
        for index in 0..entries.len() {
            let Some(nested) = crate::document_queue::resume_nest_text(&entries, index) else {
                continue;
            };
            if resume_mirror_text(&nested) {
                continue;
            }
            let key = parked_row_key(&nested);
            if !key.is_empty() {
                keys.insert(key);
            }
        }
    }
    keys
}

/// `do [#id]` with no further work, after attempt-projection stripping.
/// The id is normalized. A nest vector's leaf counts too.
pub(crate) fn resume_mirror_id(text: &str) -> Option<String> {
    let projected = agent_doc_element_queue::strip_attempt_projection_prefix(text);
    let work = projected.split_whitespace().collect::<Vec<_>>().join(" ");
    mirror_id_from_work(&work).or_else(|| {
        let (_, leaf) = work.rsplit_once(": ")?;
        mirror_id_from_work(leaf.trim())
    })
}

fn resume_mirror_text(text: &str) -> bool {
    resume_mirror_id(text).is_some()
}

fn mirror_id_from_work(work: &str) -> Option<String> {
    let rest = work
        .get(..3)
        .filter(|prefix| prefix.eq_ignore_ascii_case("do "))
        .and_then(|_| work.get(3..))?
        .trim_start();
    let rest = rest.strip_prefix("[#")?;
    let (id, tail) = rest.split_once(']')?;
    if !tail.trim().is_empty() {
        return None;
    }
    let id = backlog::normalize_pending_id(id);
    (!id.is_empty()).then_some(id)
}

/// The backtick quote in `Run queue row \`…\` once its outside dependency resolves`.
pub(crate) fn external_blocker_resume_quote(text: &str) -> Option<&str> {
    let rest = text.trim().strip_prefix("Run queue row `")?;
    let (quote, after) = rest.split_once('`')?;
    after
        .trim_start()
        .starts_with("once its outside dependency resolves")
        .then_some(quote)
}

/// Key shared by a live row and the resume item that quotes it.
///
/// Attempt projection and `[#id]` links are not part of the work. GitHub pull
/// links shorten the same way the created item does, so a parent URL matches
/// `owner/repo#N` in the quote.
pub(crate) fn parked_row_key(text: &str) -> String {
    let projected = agent_doc_element_queue::strip_attempt_projection_prefix(text);
    let without_effect = crate::document_queue::strip_queue_effect_annotation(projected);
    let without_ids = strip_bracket_ids(&without_effect);
    let quoted = without_ids.replace('`', "'");
    shorten_github_links(&quoted)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Drop `[#id]` tokens. Markdown `[text](url)` stays.
fn strip_bracket_ids(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("[#") {
        out.push_str(&rest[..at]);
        let after = &rest[at + 2..];
        if let Some(end) = after.find(']') {
            let id = &after[..end];
            if !id.is_empty()
                && !id.contains(char::is_whitespace)
                && id
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | ':' | '#'))
            {
                rest = &after[end + 1..];
                continue;
            }
        }
        out.push_str("[#");
        rest = after;
    }
    out.push_str(rest);
    out
}

fn leading_bracket_id(text: &str) -> Option<String> {
    let work = agent_doc_element_queue::strip_attempt_projection_prefix(text).trim();
    let rest = work.strip_prefix("[#")?;
    let (id, _) = rest.split_once(']')?;
    let id = backlog::normalize_pending_id(id);
    (!id.is_empty()).then_some(id)
}

fn contains_bracket_id(text: &str, id: &str) -> bool {
    let mut rest = text;
    while let Some(at) = rest.find("[#") {
        let after = &rest[at + 2..];
        let Some(end) = after.find(']') else {
            return false;
        };
        if backlog::normalize_pending_id(&after[..end]) == id {
            return true;
        }
        rest = &after[end + 1..];
    }
    false
}

/// `wait-<blocker>`, or `wait-<blocker>-<n>` when the document already gives
/// that id a meaning.
fn unique_wait_id(content: &str, blocker_id: &str) -> String {
    let reserved = backlog::document_reserved_identity_ids(content);
    let base = format!("{WAIT_ITEM_PREFIX}{blocker_id}");
    if !reserved.contains(&base) {
        return base;
    }
    (2..)
        .map(|n| format!("{base}-{n}"))
        .find(|candidate| !reserved.contains(candidate))
        .expect("an unbounded candidate range always yields a free id")
}

/// Live prompt rows whose claim identity is `identity`: `(byte start, text)`.
fn prompt_hits_for_identity(
    content: &str,
    identity: &QueueItemIdentity,
) -> Result<Vec<(usize, String)>> {
    let components = element::parse(content).context("parse document components")?;
    let mut hits = Vec::new();
    for comp in components.iter().filter(|comp| comp.name == "queue") {
        let body = comp.content(content);
        let Ok(spans) = crate::document_queue::parse_spans(body) else {
            continue;
        };
        let entries: Vec<_> = spans.iter().map(|(entry, _)| entry.clone()).collect();
        for (index, (entry, range)) in spans.iter().enumerate() {
            let crate::document_queue::QueueEntry::Prompt(prompt) = entry else {
                continue;
            };
            if crate::queue_claim::claim_identity_at(&entries, index).as_ref() != Some(identity)
                && &crate::queue_claim::claim_identity(&prompt.text) != identity
            {
                continue;
            }
            hits.push((comp.open_end + range.start, prompt.text.clone()));
        }
    }
    Ok(hits)
}

/// Prefix the live queue row whose claim identity is `identity` with
/// `[#tracked_id] `. Returns the successor and the row's text before and after.
fn relink_row(
    content: &str,
    identity: &QueueItemIdentity,
    tracked_id: &str,
) -> Result<(String, String, String)> {
    let hits = prompt_hits_for_identity(content, identity)?;
    let [(start, text)] = hits.as_slice() else {
        bail!(
            "found {} live queue rows for this claim; expected exactly one to link to the \
             blocked item (#externalblockerhandback)",
            hits.len()
        );
    };
    let work = agent_doc_element_queue::strip_attempt_projection_prefix(text);
    let work_first_line = work.lines().next().unwrap_or_default().trim();
    anyhow::ensure!(
        !work_first_line.is_empty(),
        "the queue row has no work text to link"
    );
    let line_end = content[*start..]
        .find('\n')
        .map_or(content.len(), |offset| start + offset);
    let line = &content[*start..line_end];
    let at = line
        .find(work_first_line)
        .map(|offset| start + offset)
        .with_context(|| format!("locate the work text of queue row {text:?}"))?;
    let link = format!("[#{tracked_id}] ");
    let mut updated = String::with_capacity(content.len() + link.len());
    updated.push_str(&content[..at]);
    updated.push_str(&link);
    updated.push_str(&content[at..]);
    let prefix_len = text.len() - work.len();
    let new_text = format!("{}{link}{}", &text[..prefix_len], work);
    Ok((updated, text.clone(), new_text))
}

/// Append the created tracked item to the first `agent:backlog` component.
fn append_backlog_item(
    content: &str,
    tracked_id: &str,
    item_text: &str,
    blocker: &ExternalBlocker,
) -> Result<String> {
    let components = element::parse(content).context("parse document components")?;
    let Some(backlog_comp) = components
        .iter()
        .find(|comp| element::is_backlog_component(&comp.name))
    else {
        bail!(
            "the document has no agent:backlog component to record the blocked row in \
             (#externalblockerhandback)"
        );
    };
    let row = agent_doc_element_queue::strip_queue_prompt_stable_id_annotation(item_text);
    let row = row.split_whitespace().collect::<Vec<_>>().join(" ");
    let row = shorten_github_links(&row.replace('`', "'"));
    let item = PendingItem {
        marker: PendingListMarker::Bullet,
        id: tracked_id.to_string(),
        state: PendingState::Open,
        gate_type: None,
        text: format!(
            "Run queue row `{row}` once its outside dependency resolves. {}",
            blocker.clause()
        ),
        continuation: String::new(),
    };
    let body = backlog::op_append_items(backlog_comp.content(content), &[item]);
    Ok(backlog_comp.replace_content(content, &body))
}

/// `https://github.com/<owner>/<repo>/pull/<n>` (or `/issues/<n>`) as
/// `<owner>/<repo>#<n>`.
///
/// The decision graph settles an external blocker when any GitHub link in
/// its item's text closes. The created item describes its row, and the row's
/// own pull request is the work, not the dependency, so the description keeps
/// the reference without the link. Only the reason links the dependency.
fn shorten_github_links(text: &str) -> String {
    const HOST: &str = "https://github.com/";
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(HOST) {
        out.push_str(&rest[..at]);
        let after = &rest[at + HOST.len()..];
        let end = after
            .find(|c: char| c.is_whitespace() || matches!(c, '\'' | '"' | '<' | '>'))
            .unwrap_or(after.len());
        let path = &after[..end];
        let parts: Vec<&str> = path
            .trim_end_matches(['.', ',', ';', ':'])
            .split('/')
            .collect();
        match parts.as_slice() {
            [owner, repo, "pull" | "issues", number, ..]
                if !owner.is_empty()
                    && !repo.is_empty()
                    && !number.is_empty()
                    && number.chars().all(|c| c.is_ascii_digit()) =>
            {
                out.push_str(&format!("{owner}/{repo}#{number}"));
                let consumed = format!("{owner}/{repo}/{}/{number}", parts[2]);
                rest = &after[consumed.len().min(after.len())..];
                // Drop the rest of a deeper link (`/files`, `#discussion_r1`).
                let tail = rest
                    .find(|c: char| c.is_whitespace() || c == ':')
                    .unwrap_or(rest.len());
                if rest[..tail].starts_with(['/', '#']) {
                    rest = &rest[tail..];
                }
            }
            _ => {
                out.push_str(HOST);
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Option<ExternalBlocker> {
        parse_external_blocker(text).unwrap()
    }

    fn blocker() -> ExternalBlocker {
        parse("Summary\nBLOCKED-BEHIND #461: waiting on https://github.com/o/r/pull/461 to merge\n")
            .unwrap()
    }

    /// A dependency with no observable link: the free-text clause.
    fn vendor_blocker() -> ExternalBlocker {
        parse("BLOCKED-BEHIND #vendor-fix waiting on the vendor's patch release\n").unwrap()
    }

    #[test]
    fn parses_the_line_and_records_a_pull_request_number_as_an_id() {
        let parsed = blocker();
        assert_eq!(parsed.id, "pr461");
        assert_eq!(
            parsed.reason,
            "waiting on https://github.com/o/r/pull/461 to merge"
        );
        assert_eq!(
            parsed.clause(),
            "(stays open: blocked behind #pr461; waiting on https://github.com/o/r/pull/461 to merge)"
        );
        assert_eq!(parsed.until, None, "recognition happens in the plan");
        let listed = parse(
            "- `BLOCKED-BEHIND #Vendor_Fix` \u{2014} the vendor (see PR #12) ships #pr9 next week\n",
        )
        .unwrap();
        assert_eq!(listed.id, "vendor-fix");
        assert_eq!(listed.reason, "the vendor [see PR 12] ships pr9 next week");
        let fragment = parse("BLOCKED-BEHIND #x https://h/pull/4#issuecomment-1").unwrap();
        assert_eq!(fragment.reason, "https://h/pull/4#issuecomment-1");
    }

    #[test]
    fn a_line_without_an_id_or_reason_is_not_a_blocker() {
        for text in [
            "BLOCKED-BEHIND #pr461",
            "BLOCKED-BEHIND pr461 waiting",
            "BLOCKED-BEHINDx #a b",
            "BLOCKED waiting on #a",
            "the worker said BLOCKED-BEHIND #a b",
        ] {
            assert!(parse(text).is_none(), "{text}");
        }
    }

    fn doc(queue: &str, backlog: &str) -> String {
        format!(
            "---\nagent_doc_format: template\n---\n\n\
             <!-- agent:run id=\"main\" subagents go -->\n{queue}<!-- /agent:run -->\n\n\
             <!-- agent:backlog -->\n{backlog}<!-- /agent:backlog -->\n"
        )
    }

    #[test]
    fn a_tracked_row_gets_the_clause_on_its_item() {
        let content = doc(
            "- do [#promote]\n",
            "- [ ] [#promote] Promote dev to main.\n- [ ] [#other] Other.\n",
        );
        let plan = plan_external_blocker(
            &content,
            &QueueItemIdentity::Id("promote".into()),
            "do [#promote]",
            &vendor_blocker(),
        )
        .unwrap();
        assert!(!plan.created_item);
        assert_eq!(plan.blocker.until, None, "no observable dependency");
        assert!(
            plan.content.contains(
                "- [ ] [#promote] Promote dev to main. (stays open: blocked behind #vendor-fix; \
                 waiting on the vendor's patch release)\n- [ ] [#other] Other.\n"
            ),
            "{}",
            plan.content
        );
        let blockers = crate::queue_blocked::QueueBlockers::from_content(&plan.content);
        assert_eq!(
            blockers.blockers_for_row("do [#promote]"),
            Some(&["vendor-fix".to_string()][..])
        );
        let again = plan_external_blocker(
            &plan.content,
            &QueueItemIdentity::Id("promote".into()),
            "do [#promote]",
            &vendor_blocker(),
        )
        .unwrap();
        assert_eq!(again.content, plan.content, "idempotent");
    }

    /// The sdk-dev.md shape: a nested `#address |> ...` leaf under a pull
    /// request heading, with no tracked item.
    #[test]
    fn a_free_text_row_is_linked_to_a_new_backlog_item() {
        let content = doc(
            "- ### https://github.com/o/r/pull/448\n  \
             - \u{1f6a7} [#subagent:pr448-wait#2] #address |> #adversarial | #pr-ready\n\
             - do [#other]\n",
            "- [ ] [#other] Other.\n",
        );
        let entries = crate::document_queue::parse(
            element::parse(&content)
                .unwrap()
                .iter()
                .find(|comp| comp.name == "queue")
                .unwrap()
                .content(&content),
        )
        .unwrap();
        let identity = crate::queue_claim::claim_identity_at(&entries, 1).unwrap();
        let item_text = crate::document_queue::lineage_claim_text(&entries, 1).unwrap();
        let plan = plan_external_blocker(&content, &identity, &item_text, &blocker()).unwrap();
        assert!(plan.created_item);
        assert_eq!(plan.tracked_id, "wait-pr461");
        assert!(
            plan.content.contains(
                "  - \u{1f6a7} [#subagent:pr448-wait#2] [#wait-pr461] #address |> #adversarial | #pr-ready\n"
            ),
            "{}",
            plan.content
        );
        assert!(
            plan.content.contains(
                "- [ ] [#wait-pr461] Run queue row `o/r#448: #address |> \
                 #adversarial | #pr-ready` once its outside dependency resolves. (stays open: \
                 until pr:merged:https://github.com/o/r/pull/461; waiting on \
                 https://github.com/o/r/pull/461 to merge)\n"
            ),
            "{}",
            plan.content
        );
        let blockers = crate::queue_blocked::QueueBlockers::from_content(&plan.content);
        assert_eq!(
            blockers.blockers_for_row("[#wait-pr461] #address |> #adversarial | #pr-ready"),
            Some(&["until-pr-merged".to_string()][..])
        );
        assert!(!blockers.blocks_row("do [#other]"));
        let second = plan_external_blocker(
            &content.replace(
                "- [ ] [#other] Other.\n",
                "- [ ] [#other] Other.\n- [x] [#wait-pr461] Earlier wait.\n",
            ),
            &identity,
            &item_text,
            &blocker(),
        )
        .unwrap();
        assert_eq!(second.tracked_id, "wait-pr461-2");
    }

    /// A later park of the same free-text row, after the link was dropped and
    /// the open resume item remains, reuses that item.
    #[test]
    fn a_second_park_of_the_same_free_text_row_reuses_the_open_wait_item() {
        let content = doc(
            "- ### https://github.com/o/r/pull/448\n  \
             - \u{1f6a7} [#subagent:pr448-wait#2] #address |> #adversarial | #pr-ready\n\
             - do [#other]\n",
            "- [ ] [#other] Other.\n",
        );
        let entries = crate::document_queue::parse(
            element::parse(&content)
                .unwrap()
                .iter()
                .find(|comp| comp.name == "queue")
                .unwrap()
                .content(&content),
        )
        .unwrap();
        let identity = crate::queue_claim::claim_identity_at(&entries, 1).unwrap();
        let item_text = crate::document_queue::lineage_claim_text(&entries, 1).unwrap();
        let plan = plan_external_blocker(&content, &identity, &item_text, &blocker()).unwrap();
        assert_eq!(plan.tracked_id, "wait-pr461");
        let unlinked = plan.content.replace(
            "[#subagent:pr448-wait#2] [#wait-pr461] ",
            "[#subagent:pr448-wait#2] ",
        );
        assert!(unlinked.contains("[#wait-pr461] Run queue row"));
        assert!(!unlinked.contains("[#subagent:pr448-wait#2] [#wait-pr461]"));
        let again = plan_external_blocker(&unlinked, &identity, &item_text, &blocker()).unwrap();
        assert!(!again.created_item);
        assert_eq!(again.tracked_id, "wait-pr461");
        assert!(!again.content.contains("wait-pr461-2"), "{}", again.content);
        assert!(
            again
                .content
                .contains("[#subagent:pr448-wait#2] [#wait-pr461] #address"),
            "{}",
            again.content
        );
        let quote = external_blocker_resume_quote(
            "Run queue row `o/r#448: #address |> #adversarial | #pr-ready` once its outside dependency resolves.",
        )
        .unwrap();
        let live =
            "https://github.com/o/r/pull/448: [#wait-pr461] #address |> #adversarial | #pr-ready";
        assert_eq!(parked_row_key(quote), parked_row_key(live));
    }

    #[test]
    fn the_own_item_line_drops_its_stays_open_clauses() {
        let content = doc(
            "- do [#promote]\n",
            "- [ ] [#promote] Promote https://github.com/o/r/pull/9 (stays open: until \
             pr:merged:https://github.com/o/r/pull/461; x) now (stays open: blocked behind #a)\n",
        );
        assert_eq!(
            open_item_line(&content, "promote"),
            "- [ ] [#promote] Promote https://github.com/o/r/pull/9  now "
        );
    }

    #[test]
    fn row_links_are_shortened_so_only_the_reason_links_the_dependency() {
        assert_eq!(
            shorten_github_links(
                "https://github.com/o/r/pull/448: #address and https://github.com/o/r/pull/9/files x \
                 https://github.com/o/r/issues/3. https://github.com/o/r"
            ),
            "o/r#448: #address and o/r#9 x o/r#3. https://github.com/o/r"
        );
    }

    #[test]
    fn a_blocker_this_document_already_closed_is_refused() {
        let content = doc(
            "- do [#promote]\n",
            "- [ ] [#promote] Promote.\n- [x] [#vendor-fix] Shipped.\n",
        );
        let err = plan_external_blocker(
            &content,
            &QueueItemIdentity::Id("promote".into()),
            "do [#promote]",
            &vendor_blocker(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("does not block #promote"), "{err}");
    }

    const PR461: &str = "https://github.com/o/r/pull/461";

    fn pr(number: u64) -> UntilCondition {
        UntilCondition::PrMerged(UntilGithubRef {
            owner: "o".into(),
            repo: "r".into(),
            number,
        })
    }

    #[test]
    fn an_explicit_until_condition_is_parsed_with_or_without_an_id() {
        let typed = parse(&format!(
            "- `BLOCKED-BEHIND until=pr:merged {PR461} review fixes land there`\n"
        ))
        .unwrap();
        assert_eq!(typed.id, "pr461", "derived from the condition");
        assert_eq!(typed.until, Some(pr(461)));
        assert_eq!(typed.reason, "review fixes land there");
        assert_eq!(
            typed.clause(),
            format!("(stays open: until pr:merged:{PR461}; review fixes land there)")
        );
        assert_eq!(typed.blocker_label(), "until-pr-merged");

        let joined = parse(&format!("BLOCKED-BEHIND until=pr:merged:{PR461}; the fix")).unwrap();
        assert_eq!(joined.until, Some(pr(461)));
        assert_eq!(joined.reason, "the fix");

        let timed =
            parse("BLOCKED-BEHIND #Vendor: until=time:2026-12-08T09:00Z the vendor ships Monday")
                .unwrap();
        assert_eq!(timed.id, "vendor");
        assert_eq!(timed.reason, "the vendor ships Monday");
        assert_eq!(
            timed.clause(),
            "(stays open: until time:2026-12-08T09:00:00Z; the vendor ships Monday)"
        );
        assert_eq!(timed.blocker_label(), "until-time");

        let bare =
            parse("BLOCKED-BEHIND until=issue:closed https://github.com/o/r/issues/7").unwrap();
        assert_eq!(bare.id, "issue7");
        assert_eq!(bare.reason, "");
        assert_eq!(
            bare.clause(),
            "(stays open: until issue:closed:https://github.com/o/r/issues/7)"
        );
        let day = parse("BLOCKED-BEHIND until=time:2026-12-08").unwrap();
        assert_eq!(day.id, "time-2026-12-08");
    }

    /// Every hand-back spelling records a clause the document parser reads
    /// back as the same, evaluable condition. A raw `until=pr:merged <url>`
    /// TOKEN in item text would be malformed, so the clause never copies the
    /// worker's spelling.
    #[test]
    fn every_hand_back_spelling_records_a_clause_that_round_trips() {
        for line in [
            format!("BLOCKED-BEHIND until=pr:merged:{PR461} review fixes"),
            format!("BLOCKED-BEHIND until=pr:merged {PR461} review fixes"),
            format!("BLOCKED-BEHIND #461 the review fixes are in {PR461}"),
            "BLOCKED-BEHIND until=issue:closed:https://github.com/o/r/issues/7".to_string(),
            "BLOCKED-BEHIND until=time:2026-12-08T04:00-05:00 the vendor ships".to_string(),
            "BLOCKED-BEHIND #vendor the vendor ships; re-check after 2026-12-08T09:00Z".to_string(),
        ] {
            let blocker = parse(&line).unwrap().with_recognized_condition("");
            let condition = blocker.until.clone().unwrap_or_else(|| panic!("{line}"));
            let clauses = until_condition::item_until_clauses(&format!(
                "Promote dev to main. {}",
                blocker.clause()
            ));
            assert_eq!(clauses.len(), 1, "{line}: {clauses:?}");
            assert_eq!(clauses[0].parsed, Ok(condition.clone()), "{line}");
            assert_eq!(clauses[0].key(), condition.key(), "{line}");
            assert_eq!(
                clauses[0].blocker_label(),
                blocker.blocker_label(),
                "{line}"
            );
        }
        // The space-separated TOKEN in item text is malformed, which is why
        // the clause does not copy it.
        let token = until_condition::item_until_clauses(&format!("x until=pr:merged {PR461}"));
        assert_eq!(token[0].blocker_label(), "until-malformed");
    }

    #[test]
    fn an_explicit_condition_the_queue_cannot_evaluate_is_an_error() {
        for line in [
            "BLOCKED-BEHIND until=moon:full the tide turns",
            "BLOCKED-BEHIND #pr461 until=pr:merged not-a-url",
            "BLOCKED-BEHIND until=time:someday",
        ] {
            let err = parse_external_blocker(line).unwrap_err().to_string();
            assert!(
                err.contains("cannot evaluate") && err.contains("BLOCKED-BEHIND #<id> <reason>"),
                "{line}: {err}"
            );
        }
    }

    fn recognized(line: &str, own: &str) -> Option<UntilCondition> {
        parse(line).unwrap().with_recognized_condition(own).until
    }

    #[test]
    fn a_reason_that_links_one_pull_request_issue_or_instant_is_typed() {
        // The id's number picks its link among several.
        assert_eq!(
            recognized(
                "BLOCKED-BEHIND #pr461 see https://github.com/o/r/pull/460 and \
                 https://github.com/O/R/pull/461/files.",
                ""
            ),
            Some(pr(461))
        );
        // A named id with one link.
        assert_eq!(
            recognized(
                "BLOCKED-BEHIND #coworker waiting on an answer in https://github.com/o/r/issues/7",
                ""
            ),
            Some(UntilCondition::IssueClosed(UntilGithubRef {
                owner: "o".into(),
                repo: "r".into(),
                number: 7,
            }))
        );
        // An instant the reason waits for.
        assert_eq!(
            recognized(
                "BLOCKED-BEHIND #vendor the vendor ships; re-check after 2026-12-08T09:00Z.",
                ""
            ),
            Some(UntilCondition::Time {
                at: until_condition::parse_instant("2026-12-08T09:00Z").unwrap()
            })
        );
        assert_eq!(
            recognized("BLOCKED-BEHIND #freeze code freeze until 2026-12-08", ""),
            Some(UntilCondition::Time {
                at: until_condition::parse_instant("2026-12-08").unwrap()
            })
        );
    }

    #[test]
    fn an_ambiguous_or_own_dependency_keeps_the_free_text_clause() {
        for (line, own) in [
            // Two links and no number to choose by.
            (
                "BLOCKED-BEHIND #coworker https://github.com/o/r/pull/1 and https://github.com/o/r/pull/2",
                "",
            ),
            // The id's number links nothing.
            (
                "BLOCKED-BEHIND #pr9 waiting on https://github.com/o/r/pull/461",
                "",
            ),
            // The only link is the row's own pull request: its work, not its dependency.
            (
                "BLOCKED-BEHIND #review a coworker must approve https://github.com/o/r/pull/448",
                "https://github.com/o/r/pull/448: #address",
            ),
            // A link that is not a pull request or issue.
            (
                "BLOCKED-BEHIND #docs see https://github.com/o/r/wiki/Plan",
                "",
            ),
            // A date that is not what the row waits for.
            ("BLOCKED-BEHIND #vendor filed 2026-12-05, no reply yet", ""),
            // Two instants.
            (
                "BLOCKED-BEHIND #vendor after 2026-12-08 or until 2026-12-09",
                "",
            ),
        ] {
            assert_eq!(recognized(line, own), None, "{line}");
        }
    }

    #[test]
    fn a_typed_clause_holds_the_tracked_row_until_its_condition_is_recorded_met() {
        let content = doc(
            "- do [#promote]\n",
            "- [ ] [#promote] Promote dev to main.\n- [ ] [#other] Other.\n",
        );
        let plan = plan_external_blocker(
            &content,
            &QueueItemIdentity::Id("promote".into()),
            "do [#promote]",
            &blocker(),
        )
        .unwrap();
        assert_eq!(plan.blocker.until, Some(pr(461)));
        assert!(
            plan.content.contains(&format!(
                "- [ ] [#promote] Promote dev to main. (stays open: until pr:merged:{PR461}; \
                 waiting on {PR461} to merge)\n"
            )),
            "{}",
            plan.content
        );
        let blockers = crate::queue_blocked::QueueBlockers::from_content(&plan.content);
        assert_eq!(
            blockers.blockers_for_row("do [#promote]"),
            Some(&["until-pr-merged".to_string()][..])
        );
        assert!(blockers.deferred_ids().contains("promote"), "quiescent ⛔");
        let again = plan_external_blocker(
            &plan.content,
            &QueueItemIdentity::Id("promote".into()),
            "do [#promote]",
            &blocker(),
        )
        .unwrap();
        assert_eq!(again.content, plan.content, "idempotent");

        // Background maintenance observes the merge: the row returns to 📥.
        let met =
            until_condition::newly_met(&plan.content, 0, &|found: &UntilGithubRef, pull: bool| {
                (pull && found.number == 461)
                    .then_some((until_condition::ObservedUpstream::Merged, 7))
            });
        assert_eq!(met.len(), 1, "{met:?}");
        let released = until_condition::merge_until_met_markers(&plan.content, &met).unwrap();
        assert!(
            !crate::queue_blocked::QueueBlockers::from_content(&released)
                .blocks_row("do [#promote]")
        );

        // A condition already recorded met does not block, so the plan refuses.
        let err = plan_external_blocker(
            &released,
            &QueueItemIdentity::Id("promote".into()),
            "do [#promote]",
            &blocker(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("already recorded met"), "{err}");
    }

    const PR534: &str = "https://github.com/o/r/pull/534";
    const PR520: &str = "https://github.com/o/r/pull/520";

    /// The first line of the live queue row that carries `id`.
    fn row_line<'a>(content: &'a str, id: &str) -> &'a str {
        content
            .lines()
            .find(|line| line.contains(&format!("[#{id}] [#q-")))
            .unwrap_or_else(|| panic!("no row for #{id}:\n{content}"))
    }

    /// `#untilcondition` (sdk-dev.md `[#wait-pr534-6]`): a row released by its
    /// own merged `until=` condition ran, and its worker parked it again on a
    /// later, still-open pull request. The row must name the condition that
    /// now holds it. Left alone it reads `⛔ ⟦blocked by until-pr-merged⟧ ...
    /// until=pr:merged:<534>` after #534 merged, so an operator reading the
    /// row sees a met condition and reports the row stuck.
    #[test]
    fn a_reparked_row_names_the_new_condition_instead_of_its_met_one() {
        let content = doc(
            &format!(
                "- ### \u{1f6a7} [#subagent:guides-anchor#1] [#wait-pr534-6] [#q-10eb41830a02] \
                 follow-up: agent: Verify the anchor. until=pr:merged:{PR534} [#q-154b882cd68f]\n\
                 - do [#other]\n"
            ),
            &format!(
                "- [ ] [#other] Other.\n\
                 - [ ] [#wait-pr534-6] Run queue row `[#q-10eb41830a02] follow-up: agent: \
                 Verify the anchor. until=pr:merged:o/r#534` once its outside dependency \
                 resolves. (stays open: until pr:merged:{PR534}; the anchor must deploy.)\n"
            ),
        );
        let merged = until_condition::newly_met(&content, 0, &|found: &UntilGithubRef, pull| {
            (pull && found.number == 534).then_some((until_condition::ObservedUpstream::Merged, 7))
        });
        assert_eq!(merged.len(), 1, "{merged:?}");
        let content = until_condition::merge_until_met_markers(&content, &merged).unwrap();
        let entries = crate::document_queue::parse(
            element::parse(&content)
                .unwrap()
                .iter()
                .find(|comp| comp.name == "queue")
                .unwrap()
                .content(&content),
        )
        .unwrap();
        let identity = crate::queue_claim::claim_identity_at(&entries, 0).unwrap();
        let item_text = crate::document_queue::lineage_claim_text(&entries, 0).unwrap();
        assert!(
            !crate::queue_blocked::QueueBlockers::from_content(&content).blocks_row(&item_text),
            "the merge released the row"
        );

        let reparked = parse(&format!(
            "BLOCKED-BEHIND until=pr:merged:{PR520} the anchor is not deployed yet"
        ))
        .unwrap();
        let plan = plan_external_blocker(&content, &identity, &item_text, &reparked).unwrap();
        assert_eq!(plan.tracked_id, "wait-pr534-6");
        assert!(!plan.created_item);
        let row = row_line(&plan.content, "wait-pr534-6");
        assert!(
            row.ends_with(&format!(
                "Verify the anchor. until=pr:merged:{PR520} [#q-154b882cd68f]"
            )),
            "the row names the condition that holds it: {row}"
        );
        assert!(!row.contains(PR534), "no met condition on the row: {row}");
        let (_, new_row) = plan.relinked_row.clone().expect("the row text changed");
        assert!(
            new_row.contains(&format!("until=pr:merged:{PR520}")),
            "{new_row}"
        );
        let blockers = crate::queue_blocked::QueueBlockers::from_content(&plan.content);
        assert_eq!(
            blockers.blockers_for_id("wait-pr534-6"),
            Some(&["until-pr-merged".to_string()][..])
        );
        assert!(blockers.blocks_row(&new_row), "held until #520 merges");
        // The resume item's quote restates the same token, so the restated
        // row still represents it and no `do [#wait-pr534-6]` mirror spawns.
        assert!(
            plan.content.contains(
                "Verify the anchor. until=pr:merged:o/r#520` once its outside dependency resolves."
            ),
            "{}",
            plan.content
        );
        let resume = open_resume_keys(&plan.content);
        assert_eq!(resume.get("wait-pr534-6"), Some(&parked_row_key(&new_row)));
        assert!(represented_parked_keys(&plan.content).contains(&parked_row_key(&new_row)));
        let entries = crate::document_queue::parse(
            element::parse(&plan.content)
                .unwrap()
                .iter()
                .find(|comp| comp.name == "queue")
                .unwrap()
                .content(&plan.content),
        )
        .unwrap();
        let identity = crate::queue_claim::claim_identity_at(&entries, 0).unwrap();
        let again = plan_external_blocker(&plan.content, &identity, &new_row, &reparked).unwrap();
        assert_eq!(again.content, plan.content, "idempotent");

        // #520 merges: background maintenance releases the row with no turn.
        let met = until_condition::newly_met(&plan.content, 0, &|found: &UntilGithubRef, pull| {
            (pull && found.number == 520).then_some((until_condition::ObservedUpstream::Merged, 9))
        });
        assert_eq!(met.len(), 1, "{met:?}");
        let released = until_condition::merge_until_met_markers(&plan.content, &met).unwrap();
        assert!(!crate::queue_blocked::QueueBlockers::from_content(&released).blocks_row(&new_row));
    }

    /// A row condition that is not yet met still gates the row, so a park on
    /// another condition leaves it as written.
    #[test]
    fn a_park_keeps_a_row_condition_that_is_still_pending() {
        let content = doc(
            &format!("- do [#promote] until=pr:merged:{PR461}\n"),
            &format!("- [ ] [#promote] Promote. (stays open: until pr:merged:{PR461})\n"),
        );
        let reparked = parse(&format!("BLOCKED-BEHIND until=pr:merged:{PR520} also")).unwrap();
        let plan = plan_external_blocker(
            &content,
            &QueueItemIdentity::Id("promote".into()),
            &format!("do [#promote] until=pr:merged:{PR461}"),
            &reparked,
        )
        .unwrap();
        assert!(
            plan.content
                .contains(&format!("- do [#promote] until=pr:merged:{PR461}\n")),
            "{}",
            plan.content
        );
        assert_eq!(plan.relinked_row, None);
    }
}
