//! Third-party discussion polling (`#thirdpartypoll`, agent-doc GH #481).
//!
//! A third-party wait (`#thirdpartywait`) is a live `human (<who>)` row whose
//! `<who>` is not the operator. When such a row cites a GitHub or GitLab
//! discussion note, the note's discussion decides what happens next:
//!
//! - a newer note by `<who>` hands the row to an agent: the row gains an
//!   inline answer after its tag (`#opverifyanswered`), `: <who> replied
//!   <note url> (#thirdpartypoll)`, so it is no longer undrainable;
//! - a resolved thread strikes the row (`done, <url> resolved`);
//! - a newer note by the operator's account that answers the row strikes it
//!   (`answered by <login> at <url>`). An operator note that `@`-mentions
//!   `<who>` is a nudge, not an answer, and keeps the row waiting.
//!
//! "Newer" is by note id: GitHub comment database ids and GitLab note ids
//! increase over time, so a note is newer than the cited one when its id is
//! larger. When several notes are newer, the newest note by `<who>` or the
//! operator decides; notes by anyone else (bots, other reviewers) are ignored.
//! `<who>` names an account when one of its words, with any leading `@`, is
//! the note author's login (case-insensitive); a role such as `fpe
//! maintainer` names no account, so only the resolved and operator-answer
//! transitions apply to it.
//!
//! The caller supplies the observations and the operator's account, so this
//! module never reads a forge. The preflight pass
//! (`agent_doc_preflight_io::discussion_poll`) reads them from a cache that
//! the deferred admission reconcile refreshes.

use std::collections::BTreeSet;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use agent_doc_element_queue::struck_work_text;
use agent_doc_queue::document_queue::{self, QueueEntry};
use agent_doc_queue::queue_set::QueueSet;

use super::operator_verify_pr::{attempt_held, in_flight};

/// The tag every note this pass writes carries.
pub const DISCUSSION_POLL_TAG: &str = "(#thirdpartypoll)";

/// The forge a discussion lives on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscussionForge {
    Github,
    Gitlab,
}

/// Pull/merge request or issue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscussionTarget {
    /// A GitHub pull request or a GitLab merge request.
    Change,
    Issue,
}

/// What the cited note is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscussionNoteKind {
    /// A GitHub pull-request review comment (`#discussion_r<id>`): its review
    /// thread is the discussion, and it can be resolved.
    ReviewComment,
    /// A GitHub conversation comment (`#issuecomment-<id>`): the pull
    /// request's or issue's conversation is the discussion. It has no
    /// resolution.
    IssueComment,
    /// A GitLab note (`#note_<id>`): its discussion, resolvable when GitLab
    /// says so.
    Note,
}

/// One cited discussion note. Host and project are lowercase.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct DiscussionRef {
    pub forge: DiscussionForge,
    /// `github.com`, or the GitLab host (`gitlab.com`, a self-hosted one).
    pub host: String,
    /// `owner/repo` on GitHub; the full project path on GitLab.
    pub project: String,
    pub target: DiscussionTarget,
    pub number: u64,
    pub kind: DiscussionNoteKind,
    pub note_id: u64,
}

impl DiscussionRef {
    /// The pull/merge request or issue URL, without the note fragment.
    pub fn target_url(&self) -> String {
        match self.forge {
            DiscussionForge::Github => format!(
                "https://{}/{}/{}/{}",
                self.host,
                self.project,
                match self.target {
                    DiscussionTarget::Change => "pull",
                    DiscussionTarget::Issue => "issues",
                },
                self.number
            ),
            DiscussionForge::Gitlab => format!(
                "https://{}/{}/-/{}/{}",
                self.host,
                self.project,
                match self.target {
                    DiscussionTarget::Change => "merge_requests",
                    DiscussionTarget::Issue => "issues",
                },
                self.number
            ),
        }
    }

    /// The note URL.
    pub fn url(&self) -> String {
        format!("{}#{}", self.target_url(), self.fragment())
    }

    fn fragment(&self) -> String {
        match self.kind {
            DiscussionNoteKind::ReviewComment => format!("discussion_r{}", self.note_id),
            DiscussionNoteKind::IssueComment => format!("issuecomment-{}", self.note_id),
            DiscussionNoteKind::Note => format!("note_{}", self.note_id),
        }
    }

    /// Cache key: `github:<owner>/<repo>/pull/<n>#discussion_r<id>`,
    /// `gitlab:<host>/<path>/merge_requests/<n>#note_<id>`.
    pub fn node_id(&self) -> String {
        let target = match (self.forge, self.target) {
            (DiscussionForge::Github, DiscussionTarget::Change) => "pull",
            (DiscussionForge::Gitlab, DiscussionTarget::Change) => "merge_requests",
            (_, DiscussionTarget::Issue) => "issues",
        };
        match self.forge {
            DiscussionForge::Github => format!(
                "github:{}/{target}/{}#{}",
                self.project,
                self.number,
                self.fragment()
            ),
            DiscussionForge::Gitlab => format!(
                "gitlab:{}/{}/{target}/{}#{}",
                self.host,
                self.project,
                self.number,
                self.fragment()
            ),
        }
    }
}

/// One note newer than the cited one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscussionNote {
    pub id: u64,
    /// Author login, lowercase. A deleted account reads `ghost`.
    pub author: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Logins the note `@`-mentions, lowercase ([`note_mentions`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mentions: Vec<String>,
}

/// What a reader saw of one cited note's discussion.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscussionObservation {
    /// `Some(true)` resolved, `Some(false)` open, `None` when the discussion
    /// cannot be resolved (a conversation comment).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved: Option<bool>,
    /// Notes newer than the cited one, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub newer: Vec<DiscussionNote>,
}

/// What a discussion says about its row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscussionTransition {
    /// `<who>` wrote a newer note: the row is agent work.
    Replied(DiscussionNote),
    /// The thread is resolved: the row is done.
    Resolved,
    /// The operator's account wrote the newest relevant note: answered.
    Answered(DiscussionNote),
}

/// `@login` mentions in a note body, lowercase, deduplicated, in order. An
/// email address (`a@b.c`) is not a mention.
pub fn note_mentions(body: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let bytes = body.as_bytes();
    for (index, _) in body.match_indices('@') {
        if index > 0 {
            let before = bytes[index - 1];
            if before.is_ascii_alphanumeric() || before == b'_' || before == b'.' {
                continue;
            }
        }
        let login: String = body[index + 1..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            .collect();
        let login = login.trim_end_matches('.').to_ascii_lowercase();
        if !login.is_empty() && !out.contains(&login) {
            out.push(login);
        }
    }
    out
}

/// The account-shaped words of a `<who>` label: each word, leading `@`
/// removed, lowercase.
fn waiter_logins(who: &str) -> Vec<String> {
    who.split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '@')))
        .map(|word| word.trim_start_matches('@').trim_matches('.'))
        .filter(|word| !word.is_empty())
        .map(str::to_ascii_lowercase)
        .collect()
}

/// What `observation` says about a row waiting on `who`, given the
/// operator's `operator` login on that forge (if known). See the module docs.
pub fn discussion_transition(
    who: &str,
    operator: Option<&str>,
    observation: &DiscussionObservation,
) -> Option<DiscussionTransition> {
    if observation.resolved == Some(true) {
        return Some(DiscussionTransition::Resolved);
    }
    let waiter = waiter_logins(who);
    let operator = operator
        .map(|login| login.trim().trim_start_matches('@').to_ascii_lowercase())
        .filter(|login| !login.is_empty());
    for note in observation.newer.iter().rev() {
        let author = note.author.to_ascii_lowercase();
        if operator.as_deref() == Some(author.as_str()) {
            let nudges_waiter = note.mentions.iter().any(|mention| waiter.contains(mention));
            return (!nudges_waiter).then(|| DiscussionTransition::Answered(note.clone()));
        }
        if waiter.contains(&author) {
            return Some(DiscussionTransition::Replied(note.clone()));
        }
    }
    None
}

/// Every GitHub or GitLab discussion note `text` cites, in order, once each.
///
/// GitHub: `https://github.com/<owner>/<repo>/pull/<n>#discussion_r<id>` (also
/// `/pull/<n>/files#r<id>` and `/changes#r<id>`) is a review comment;
/// `…/pull/<n>#issuecomment-<id>` and `…/issues/<n>#issuecomment-<id>` are
/// conversation comments. GitLab, on any host:
/// `https://<host>/<project path>/-/merge_requests/<n>#note_<id>` and
/// `…/-/issues/<n>#note_<id>`.
pub fn discussion_refs(text: &str) -> Vec<DiscussionRef> {
    let mut out: Vec<DiscussionRef> = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("http") {
        let tail = &rest[start..];
        let after_scheme = tail
            .strip_prefix("https://")
            .or_else(|| tail.strip_prefix("http://"));
        let Some(after_scheme) = after_scheme else {
            rest = &tail[4..];
            continue;
        };
        let end = after_scheme
            .find(|c: char| {
                c.is_whitespace() || matches!(c, ')' | '>' | '<' | ']' | '"' | '\'' | '`' | '|')
            })
            .unwrap_or(after_scheme.len());
        let url = after_scheme[..end].trim_end_matches(['.', ',', ';', ':', '!', '?']);
        if let Some(found) = parse_note_url(url)
            && !out.contains(&found)
        {
            out.push(found);
        }
        rest = &after_scheme[end..];
    }
    out
}

/// `url` without its scheme.
fn parse_note_url(url: &str) -> Option<DiscussionRef> {
    let (path, fragment) = url.split_once('#')?;
    let (host, path) = path.split_once('/')?;
    let host = host.to_ascii_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host).to_string();
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if host == "github.com" {
        let [owner, repo, kind, number, tail @ ..] = segments.as_slice() else {
            return None;
        };
        let target = match *kind {
            "pull" => DiscussionTarget::Change,
            "issues" => DiscussionTarget::Issue,
            _ => return None,
        };
        let number = number.parse::<u64>().ok().filter(|n| *n > 0)?;
        let (kind, note_id) = if let Some(id) = fragment.strip_prefix("discussion_r") {
            (DiscussionNoteKind::ReviewComment, id)
        } else if let Some(id) = fragment.strip_prefix("issuecomment-") {
            (DiscussionNoteKind::IssueComment, id)
        } else if let Some(id) = fragment.strip_prefix('r')
            && tail
                .first()
                .is_some_and(|view| matches!(*view, "files" | "changes"))
        {
            (DiscussionNoteKind::ReviewComment, id)
        } else {
            return None;
        };
        if kind == DiscussionNoteKind::ReviewComment && target != DiscussionTarget::Change {
            return None;
        }
        let note_id = note_id.parse::<u64>().ok().filter(|n| *n > 0)?;
        return Some(DiscussionRef {
            forge: DiscussionForge::Github,
            host,
            project: format!("{owner}/{repo}").to_ascii_lowercase(),
            target,
            number,
            kind,
            note_id,
        });
    }
    let note_id = fragment
        .strip_prefix("note_")?
        .parse::<u64>()
        .ok()
        .filter(|n| *n > 0)?;
    let dash = segments.iter().position(|segment| *segment == "-")?;
    if dash == 0 {
        return None;
    }
    let target = match segments.get(dash + 1).copied()? {
        "merge_requests" => DiscussionTarget::Change,
        "issues" => DiscussionTarget::Issue,
        _ => return None,
    };
    let number = segments
        .get(dash + 2)?
        .parse::<u64>()
        .ok()
        .filter(|n| *n > 0)?;
    Some(DiscussionRef {
        forge: DiscussionForge::Gitlab,
        host,
        project: segments[..dash].join("/").to_ascii_lowercase(),
        target,
        number,
        kind: DiscussionNoteKind::Note,
        note_id,
    })
}

/// One live third-party wait row that cites at least one discussion.
struct PollRow {
    index: usize,
    who: String,
    refs: Vec<DiscussionRef>,
}

fn poll_rows(entries: &[QueueEntry]) -> Vec<PollRow> {
    let mut rows = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        let QueueEntry::Prompt(prompt) = entry else {
            continue;
        };
        if prompt.multiline
            || attempt_held(&prompt.text)
            || in_flight(&prompt.text)
            || !agent_doc_queue::third_party_wait::is_third_party_wait_row(&prompt.text)
        {
            continue;
        }
        let Some(who) = agent_doc_queue::third_party_wait::row_third_party_waiter(&prompt.text)
        else {
            continue;
        };
        let refs = discussion_refs(&prompt.text);
        if !refs.is_empty() {
            rows.push(PollRow { index, who, refs });
        }
    }
    rows
}

/// The discussions the live third-party wait rows cite. Empty when the
/// document has none. This is the only set a refresh may look up.
pub fn discussion_poll_watches(content: &str) -> Result<BTreeSet<DiscussionRef>> {
    let components = agent_doc_element::element::parse(content)?;
    let queues = QueueSet::parse(content, &components).map_err(|err| anyhow::anyhow!("{err}"))?;
    let mut watches = BTreeSet::new();
    for block in queues.blocks() {
        for row in poll_rows(&block.entries) {
            watches.extend(row.refs);
        }
    }
    Ok(watches)
}

/// Document after one discussion pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscussionPoll {
    /// Successor document.
    pub content: String,
    /// Rows handed to an agent.
    pub flipped: usize,
    /// Rows struck.
    pub struck: usize,
}

/// Apply every cited discussion's transition to its row.
///
/// A row that cites several discussions flips when any of them has a newer
/// note by `<who>`, and is struck only when every one is resolved or
/// answered; an unobserved discussion keeps it. `observed` is the caller's
/// cached observation, `operator` the operator's login on a discussion's
/// host. A second call over the output is a no-op. `None` when nothing
/// changes.
pub fn reevaluate_discussion_rows(
    content: &str,
    observed: &dyn Fn(&DiscussionRef) -> Option<DiscussionObservation>,
    operator: &dyn Fn(&DiscussionRef) -> Option<String>,
) -> Result<Option<DiscussionPoll>> {
    let components = agent_doc_element::element::parse(content)?;
    let queues = QueueSet::parse(content, &components).map_err(|err| anyhow::anyhow!("{err}"))?;
    let mut replacements = Vec::new();
    let (mut flipped, mut struck) = (0usize, 0usize);
    for block in queues.blocks() {
        let rows = poll_rows(&block.entries);
        if rows.is_empty() {
            continue;
        }
        let mut entries = block.entries.clone();
        let (mut block_flipped, mut block_struck) = (0usize, 0usize);
        for row in rows {
            let transitions: Vec<Option<(DiscussionRef, DiscussionTransition)>> = row
                .refs
                .iter()
                .map(|reference| {
                    let observation = observed(reference)?;
                    let login = operator(reference);
                    discussion_transition(&row.who, login.as_deref(), &observation)
                        .map(|transition| (reference.clone(), transition))
                })
                .collect();
            let QueueEntry::Prompt(prompt) = &entries[row.index] else {
                continue;
            };
            let replied = transitions.iter().flatten().find_map(|(reference, t)| {
                matches!(t, DiscussionTransition::Replied(_)).then_some((reference, t))
            });
            if let Some((reference, DiscussionTransition::Replied(note))) = replied {
                let mut next = prompt.clone();
                let url = note.url.clone().unwrap_or_else(|| reference.url());
                next.text = format!(
                    "{}: {} replied {url} {DISCUSSION_POLL_TAG}",
                    prompt.text.trim_end(),
                    note.author
                );
                entries[row.index] = QueueEntry::Prompt(next);
                block_flipped += 1;
                continue;
            }
            if transitions.iter().any(Option::is_none) {
                continue;
            }
            let settled: Vec<String> = transitions
                .iter()
                .flatten()
                .map(|(reference, transition)| match transition {
                    DiscussionTransition::Answered(note) => format!(
                        "answered by {} at {}",
                        note.author,
                        note.url.clone().unwrap_or_else(|| reference.url())
                    ),
                    _ => format!("{} resolved", reference.url()),
                })
                .collect();
            let mut completed = prompt.clone();
            completed.text = struck_work_text(&completed.text).to_string();
            completed.note = Some(format!(
                "done, {} {DISCUSSION_POLL_TAG}",
                settled.join(", ")
            ));
            entries[row.index] = QueueEntry::Completed(completed);
            block_struck += 1;
        }
        if block_flipped + block_struck == 0 {
            continue;
        }
        let body = document_queue::render(&entries);
        if body == block.component.content(content) {
            continue;
        }
        flipped += block_flipped;
        struck += block_struck;
        replacements.push((block.component.open_end, block.component.close_start, body));
    }
    if replacements.is_empty() {
        return Ok(None);
    }
    replacements.sort_by_key(|(start, _, _)| std::cmp::Reverse(*start));
    let mut projected = content.to_string();
    for (start, end, body) in replacements {
        projected.replace_range(start..end, &body);
    }
    Ok(Some(DiscussionPoll {
        content: projected,
        flipped,
        struck,
    }))
}

#[cfg(test)]
#[path = "discussion_poll_tests.rs"]
mod tests;
