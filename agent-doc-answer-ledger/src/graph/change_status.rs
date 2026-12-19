//! Change-request status markers on pull-request queue trees
//! (`#prstatusmarker`).
//!
//! A pull-request queue tree is a live top-level `agent:run` / `agent:queue`
//! head whose whole work text is one GitHub pull-request URL or one GitLab
//! merge-request URL, with at least one child row:
//!
//! ```text
//! - ### https://github.com/o/r/pull/12
//!   - %% feat: add the thing %%
//!   - %% feat/add-the-thing %%
//!   - %% open %%
//!   - #review
//! ```
//!
//! The binary keeps one child comment, `%% <status> %%`, equal to the change
//! request's last observed workflow status (`open`, `draft`,
//! `review required`, `changes requested`, `review requested`,
//! `unresolved threads`, `approved`, `merged`, `closed`). This
//! module is the pure half: [`merge_change_status_markers`] rewrites the
//! document from a status lookup, and [`change_status_watches`] lists the
//! change requests whose status the observer must look up. The status
//! vocabulary and its precedence are
//! [`agent_doc_element_queue::change_status`].
//!
//! Rules, each chosen so the marker never changes what the queue does:
//!
//! - **Idempotent.** An existing status comment among the head's direct
//!   children (any status spelling or alias, any case and spacing) is
//!   rewritten in place; a second one is never appended.
//! - **Inert.** A list comment is not a queue item (`#commentleaf`), so the
//!   marker adds no work. A head with no children is skipped: a comment
//!   child would turn an executable leaf into a note-only heading
//!   (`#prurlcommentnote`, `#commentonlyoutbox`).
//! - **Unclaimed only.** A head a worker attempt handle holds is left as it
//!   is until the claim ends.
//! - **Observed only.** An unknown state (never looked up, or every lookup
//!   failed) writes nothing, so a network or auth failure leaves the row
//!   unchanged.
//! - **Placement.** A new status marker goes after the head's leading
//!   single-line comment children (the title, author, and branch notes),
//!   before its first other child.
//! - **Title.** The same pass keeps the request title as the first direct
//!   child, `%% <title> %% <!-- agent-doc:pr-title -->`. A hand-placed
//!   `%% <title> %%` with the same text is left alone. A rename rewrites the
//!   previous title comment in place. The first bare note is adopted when it
//!   is not an author, branch, parked, or status comment. A title that cannot
//!   be shown writes nothing. A claim marker, a strike, a tree-delete glyph,
//!   a trailing effect id, or a generated `[#q-…]` on a title comment is not
//!   part of it: the pass rewrites that row back to the bare comment and
//!   drops a repeated copy. A title comment with children is rewritten in
//!   place and kept. A mark inside the `%% %%` pair is the same title.
//! - **Branch.** The same pass keeps one child comment `%% <branch-name> %%`
//!   for the head branch. A new one goes after the leading notes and before
//!   the status marker. The previous branch spelling is rewritten in place.
//!   A branch named `parked` or a status word is not written.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use super::upstream::GithubUpstream;
use crate::extract::observe;
pub use agent_doc_element_queue::change_status::{
    ChangeLifecycle, ChangeObservation, ChangeStatus, ReviewDecision,
};

/// Signal tag of the status marker.
pub const CHANGE_STATUS_TAG: &str = "#prstatusmarker";

/// One GitLab merge request. `host` and `project` are lowercase.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct GitlabMergeRequest {
    pub host: String,
    /// The project path (`group/subgroup/project`).
    pub project: String,
    pub iid: u64,
}

impl GitlabMergeRequest {
    /// Cache key, beside the GitHub node ids of the upstream cache.
    pub fn node_id(&self) -> String {
        format!(
            "gitlab:{}/{}/merge_requests/{}",
            self.host, self.project, self.iid
        )
    }

    pub fn url(&self) -> String {
        format!(
            "https://{}/{}/-/merge_requests/{}",
            self.host, self.project, self.iid
        )
    }

    /// The REST path `glab api` reads the merge request from.
    pub fn api_path(&self) -> String {
        let encoded: String = self
            .project
            .bytes()
            .map(|byte| {
                if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
                    (byte as char).to_string()
                } else {
                    format!("%{byte:02X}")
                }
            })
            .collect();
        format!("projects/{encoded}/merge_requests/{}", self.iid)
    }
}

/// A GitHub pull request or a GitLab merge request.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum ChangeRequest {
    Github(GithubUpstream),
    Gitlab(GitlabMergeRequest),
}

impl ChangeRequest {
    pub fn url(&self) -> String {
        match self {
            Self::Github(upstream) => upstream.url(),
            Self::Gitlab(request) => request.url(),
        }
    }
}

/// The change request `text` names when `text` is only that URL (optionally
/// in angle brackets, optionally with a trailing view path, query or
/// fragment such as `/files`). Anything else is `None`.
pub fn bare_change_request(text: &str) -> Option<ChangeRequest> {
    let token = text.trim();
    let token = token
        .strip_prefix('<')
        .and_then(|inner| inner.strip_suffix('>'))
        .unwrap_or(token);
    if token.is_empty() || token.split_whitespace().count() != 1 {
        return None;
    }
    let rest = token
        .strip_prefix("https://")
        .or_else(|| token.strip_prefix("http://"))?;
    let (host, path) = rest.split_once('/')?;
    let host = host.to_ascii_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host).to_string();
    let path = path.split(['?', '#']).next().unwrap_or_default();
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if host == "github.com" {
        let [owner, repo, kind, number, ..] = segments.as_slice() else {
            return None;
        };
        if !matches!(*kind, "pull" | "pulls") {
            return None;
        }
        let number = parse_number(number)?;
        return Some(ChangeRequest::Github(GithubUpstream::pull_request(
            owner, repo, number,
        )));
    }
    let dash = segments.iter().position(|segment| *segment == "-")?;
    if dash == 0 || segments.get(dash + 1).copied()? != "merge_requests" {
        return None;
    }
    let iid = parse_number(segments.get(dash + 2)?)?;
    Some(ChangeRequest::Gitlab(GitlabMergeRequest {
        host,
        project: segments[..dash].join("/").to_ascii_lowercase(),
        iid,
    }))
}

fn parse_number(text: &str) -> Option<u64> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse::<u64>().ok().filter(|number| *number > 0)
}

/// One pull-request queue tree of a document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeStatusHead {
    /// 0-based document line of the head row.
    pub line: usize,
    pub request: ChangeRequest,
    /// A worker attempt handle is on the row.
    pub claimed: bool,
}

/// Every live top-level queue head of `content` whose work text is one
/// change-request URL, in document order.
pub fn change_status_heads(content: &str) -> Vec<ChangeStatusHead> {
    if !may_cite_change_request(content) {
        return Vec::new();
    }
    let lines: Vec<&str> = content.lines().collect();
    observe(content, &[])
        .queue_heads
        .into_iter()
        .filter_map(|head| {
            let request = bare_change_request(&head.text)?;
            let reported = head.line.checked_sub(1)?;
            // The observation counts a CRLF marker line's `\r\n` as a line of
            // its own, one past the head. Take the reported line or the one
            // before it, and fail closed when neither holds the head row.
            let tail = url_tail(&request);
            let line = [Some(reported), reported.checked_sub(1)]
                .into_iter()
                .flatten()
                .find(|&line| {
                    lines.get(line).is_some_and(|row| {
                        list_body(row).is_some() && row.to_ascii_lowercase().contains(&tail)
                    })
                })?;
            Some(ChangeStatusHead {
                line,
                request,
                claimed: head.claimed,
            })
        })
        .collect()
}

/// A lowercase fragment every spelling of the request's URL contains.
fn url_tail(request: &ChangeRequest) -> String {
    match request {
        ChangeRequest::Github(upstream) => format!("/{}/", upstream.repo),
        ChangeRequest::Gitlab(request) => format!("/merge_requests/{}", request.iid),
    }
}

/// Cheap prefilter: whether `content` can hold a change-request URL at all.
pub fn may_cite_change_request(content: &str) -> bool {
    content.contains("/pull/")
        || content.contains("/pulls/")
        || content.contains("/merge_requests/")
}

/// The change requests the unclaimed pull-request queue trees of `content`
/// name: the ones a status marker is kept for. Heads without children are
/// left out: they get no marker.
pub fn change_status_watches(content: &str) -> BTreeSet<ChangeRequest> {
    let lines: Vec<&str> = content.lines().collect();
    change_status_heads(content)
        .into_iter()
        .filter(|head| !head.claimed && tree_of(&lines, head.line).has_children())
        .map(|head| head.request)
        .collect()
}

/// The direct children of one head row.
struct Tree {
    /// 0-based lines of the head's direct child rows, in order.
    children: Vec<usize>,
    /// Indentation (the leading whitespace bytes) of the first child row.
    child_indent: Option<String>,
}

impl Tree {
    fn has_children(&self) -> bool {
        !self.children.is_empty()
    }
}

fn indent_width(line: &str) -> usize {
    line.len() - line.trim_start_matches([' ', '\t']).len()
}

/// The list body of `line` after its bullet, or `None` for a non-list line.
fn list_body(line: &str) -> Option<(&str, &str)> {
    let trimmed = line.trim_start_matches([' ', '\t']);
    let indent = &line[..line.len() - trimmed.len()];
    let body = trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))
        .or_else(|| trimmed.strip_prefix("+ "))?;
    Some((indent, body))
}

fn tree_of(lines: &[&str], head: usize) -> Tree {
    let own = indent_width(lines[head]);
    let mut end = head + 1;
    while end < lines.len() && (lines[end].trim().is_empty() || indent_width(lines[end]) > own) {
        end += 1;
    }
    let child_width = lines[head + 1..end]
        .iter()
        .filter(|line| list_body(line).is_some())
        .map(|line| indent_width(line))
        .min();
    let mut tree = Tree {
        children: Vec::new(),
        child_indent: None,
    };
    let Some(width) = child_width else {
        return tree;
    };
    for (offset, line) in lines[head + 1..end].iter().enumerate() {
        if indent_width(line) == width
            && let Some((indent, _)) = list_body(line)
        {
            if tree.child_indent.is_none() {
                tree.child_indent = Some(indent.to_string());
            }
            tree.children.push(head + 1 + offset);
        }
    }
    tree
}

/// The status a status comment body (`%% merged %%`) names.
fn status_comment(body: &str) -> Option<ChangeStatus> {
    ChangeStatus::parse_comment(body)
}

/// A one-line `%% note %%` with a body, including a decorated title comment.
fn is_single_line_comment(body: &str) -> bool {
    // Struck, delete-glyph, trailing-id, and inside-mark title comments do
    // not look like `%% … %%`. Recognize them before the generic note check.
    if agent_doc_element_queue::change_status::comment_is_title_marker(body) {
        return true;
    }
    // A claimed note still leads the tree. Strip the projection so a status
    // marker is not inserted in front of it.
    let body = agent_doc_element_queue::strip_attempt_projection_prefix(body.trim()).trim();
    let body = body
        .strip_suffix(agent_doc_element_queue::change_status::PR_TITLE_MARK)
        .map(str::trim)
        .unwrap_or(body);
    body.len() > 4
        && body.starts_with("%%")
        && body.ends_with("%%")
        && !body[2..body.len() - 2].trim().is_empty()
}

fn marker(state: ChangeStatus) -> String {
    state.marker()
}

fn rewrite_comment(raw: &str, marker: &str) -> Option<String> {
    let eol = &raw[raw.trim_end_matches(['\n', '\r']).len()..];
    let text = raw.trim_end_matches(['\n', '\r']);
    let (indent, body) = list_body(text)?;
    let bullet = &text[indent.len()..text.len() - body.len()];
    Some(format!("{indent}{bullet}{marker}{eol}"))
}

fn child_body<'a>(plain: &'a [&str], line: usize) -> &'a str {
    list_body(plain[line]).map_or("", |(_, body)| body)
}

fn next_is_deeper(plain: &[&str], line: usize) -> bool {
    plain.get(line + 1).is_some_and(|next| {
        !next.trim().is_empty() && indent_width(next) > indent_width(plain[line])
    })
}

/// The descendant lines of the title copy at `line` when
/// every one of them is debris an older binary left by treating the comment
/// as work: a response tree (`**Response [#r-…]**` and everything under it)
/// or an unclaimed binary follow-up (`Complete the remaining work for the
/// parent item.` and its variants, pending, seen, or struck). `None` when the
/// copy has no descendants or any descendant is something else, such as an
/// operator's note or a follow-up a worker still holds.
fn title_copy_debris(plain: &[&str], line: usize) -> Option<Vec<usize>> {
    let own = indent_width(plain[line]);
    let mut end = line + 1;
    let mut last = None;
    while end < plain.len() && (plain[end].trim().is_empty() || indent_width(plain[end]) > own) {
        if !plain[end].trim().is_empty() {
            last = Some(end);
        }
        end += 1;
    }
    let last = last?;
    let mut response: Option<usize> = None;
    for &row in &plain[line + 1..=last] {
        if row.trim().is_empty() {
            continue;
        }
        let width = indent_width(row);
        if response.is_some_and(|at| width > at) {
            continue;
        }
        response = None;
        let (_, body) = list_body(row)?;
        let body = body.trim();
        if body.starts_with("**Response [#") {
            response = Some(width);
            continue;
        }
        if !unclaimed_binary_follow_up(body) {
            return None;
        }
    }
    Some((line + 1..=last).collect())
}

/// A binary follow-up row no worker holds: no marker, `📥`, `👀`, or struck.
fn unclaimed_binary_follow_up(body: &str) -> bool {
    if let Some(inner) = body
        .strip_prefix("~~")
        .and_then(|rest| rest.strip_suffix("~~"))
    {
        return agent_doc_queue::waiting_packet::is_binary_follow_up(inner);
    }
    let work = body
        .strip_prefix("📥")
        .or_else(|| body.strip_prefix("👀"))
        .unwrap_or(body)
        .trim_start();
    agent_doc_element_queue::strip_attempt_projection_prefix(work) == work
        && agent_doc_queue::waiting_packet::is_binary_follow_up(work)
}

/// After every leading one-line note, including an existing status comment.
fn status_insert_at(plain: &[&str], head: usize, tree: &Tree) -> usize {
    let mut at = head + 1;
    for &child in &tree.children {
        let body = child_body(plain, child);
        if is_single_line_comment(body) && !next_is_deeper(plain, child) {
            at = child + 1;
        } else {
            break;
        }
    }
    at
}

/// After leading notes and before the status comment, so the branch sits with
/// the title and author lines.
fn branch_insert_at(plain: &[&str], head: usize, tree: &Tree) -> usize {
    let mut at = head + 1;
    for &child in &tree.children {
        let body = child_body(plain, child);
        if is_single_line_comment(body)
            && status_comment(body).is_none()
            && !next_is_deeper(plain, child)
        {
            at = child + 1;
        } else {
            break;
        }
    }
    at
}

/// Status and head branch for one change request. `None` fields are unknown
/// and left untouched.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ChangeMarkerFacts {
    pub status: Option<ChangeStatus>,
    /// Current head branch (`headRefName` / `source_branch`).
    pub branch: Option<String>,
    /// The branch spelling a previous observation wrote, when it differs.
    pub previous_branch: Option<String>,
    /// Current request title.
    pub title: Option<String>,
    /// The title a previous observation wrote, when it differs.
    pub previous_title: Option<String>,
}

/// One marker change [`merge_change_status_markers`] made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeStatusUpdate {
    pub url: String,
    pub state: ChangeStatus,
    /// The state the marker named before, `None` when it was added.
    pub previous: Option<ChangeStatus>,
    /// Set when the branch comment was added or rewritten.
    pub branch_written: Option<String>,
    /// Set when the title comment was added or rewritten.
    pub title_written: Option<String>,
}

fn author_note(body: &str) -> bool {
    agent_doc_element_queue::change_status::comment_inner(body).is_some_and(|inner| {
        inner
            .trim_start()
            .to_ascii_lowercase()
            .starts_with("author:")
    })
}

fn parked_note(body: &str) -> bool {
    agent_doc_element_queue::change_status::comment_inner(body)
        .is_some_and(|inner| inner.eq_ignore_ascii_case("parked"))
}

/// A direct child that already shows `want`: a binary title comment or a
/// hand-placed `%% want %%` that is not a status, author, branch, or parked note.
fn child_shows_title(body: &str, want: &str) -> bool {
    if agent_doc_element_queue::change_status::title_comment_inner(body) == Some(want) {
        return true;
    }
    // A branch comment is the head branch, even when its text equals the title.
    if agent_doc_element_queue::change_status::comment_is_branch_marker(body) {
        return false;
    }
    agent_doc_element_queue::change_status::comment_inner(body) == Some(want)
        && status_comment(body).is_none()
        && !author_note(body)
        && !parked_note(body)
}

/// The first bare note can be adopted as the title slot. A branch-shaped
/// note stays the head branch, including when it is the current or previous
/// branch spelling. Same-text titles are handled by [`child_shows_title`].
fn adoptable_title_note(plain: &[&str], line: usize) -> bool {
    if next_is_deeper(plain, line) {
        return false;
    }
    let body = child_body(plain, line);
    if agent_doc_element_queue::change_status::comment_is_title_marker(body)
        || agent_doc_element_queue::change_status::comment_is_branch_marker(body)
        || status_comment(body).is_some()
        || author_note(body)
        || parked_note(body)
    {
        return false;
    }
    agent_doc_element_queue::change_status::comment_inner(body).is_some()
}

/// The document and the title facts [`place_title_comment`] reads.
#[derive(Clone, Copy)]
struct TitlePlacement<'a> {
    plain: &'a [&'a str],
    lines: &'a [String],
    tree: &'a Tree,
    head: usize,
    indent: &'a str,
    url: &'a str,
    status: Option<ChangeStatus>,
    title: &'a str,
    previous_title: Option<&'a str>,
}

/// The edit buffers [`place_title_comment`] writes.
struct TitleEdits<'a> {
    replacements: &'a mut Vec<(usize, String)>,
    insertions: &'a mut Vec<(usize, String)>,
    updates: &'a mut Vec<ChangeStatusUpdate>,
}

/// Keep `title` as the first direct child. Pushed after branch insertions so
/// an equal index lands above the branch and the status comment.
fn place_title_comment(place: TitlePlacement<'_>, edits: &mut TitleEdits<'_>) {
    let TitlePlacement {
        plain,
        lines,
        tree,
        head,
        indent,
        url,
        status,
        title,
        previous_title,
    } = place;
    let Some(marker_text) = agent_doc_element_queue::change_status::title_marker(title) else {
        return;
    };
    let mut binary = Vec::new();
    let mut hand = false;
    for &line in &tree.children {
        let body = child_body(plain, line);
        if agent_doc_element_queue::change_status::title_comment_inner(body) == Some(title) {
            binary.push(line);
        } else if child_shows_title(body, title) {
            hand = true;
        }
    }
    // A marked copy whose descendants are only a response
    // tree and binary follow-ups from an older binary claiming the comment
    // loses them and is a leaf copy below, so the copies fold to one.
    let mut debris_copies = Vec::new();
    for &line in &tree.children {
        if agent_doc_element_queue::change_status::title_comment_inner(child_body(plain, line))
            .is_none()
        {
            continue;
        }
        if let Some(rows) = title_copy_debris(plain, line) {
            for row in rows {
                edits.replacements.push((row, String::new()));
            }
            debris_copies.push(line);
        }
    }
    let healed = !debris_copies.is_empty();
    let has_children = |line: usize| next_is_deeper(plain, line) && !debris_copies.contains(&line);
    if !binary.is_empty() {
        // One bare title comment. A hand-placed note, or a copy that has
        // children, already shows it, so every other leaf copy goes. A copy
        // with children is rewritten in place, which also removes a strike,
        // a claim marker, and a trailing id. A struck title is never left
        // struck.
        let mut changed = healed;
        let groups: Vec<usize> = binary
            .iter()
            .copied()
            .filter(|&line| has_children(line))
            .collect();
        let leaves: Vec<usize> = binary
            .iter()
            .copied()
            .filter(|&line| !has_children(line))
            .collect();
        let drop_leaves = hand || !groups.is_empty();
        for line in groups {
            if let Some(rewritten) = rewrite_comment(&lines[line], &marker_text)
                && rewritten != lines[line]
            {
                edits.replacements.push((line, rewritten));
                changed = true;
            }
        }
        if drop_leaves {
            for line in leaves {
                edits.replacements.push((line, String::new()));
                changed = true;
            }
        } else if let Some((keep, rest)) = leaves.split_first() {
            if let Some(rewritten) = rewrite_comment(&lines[*keep], &marker_text)
                && rewritten != lines[*keep]
            {
                edits.replacements.push((*keep, rewritten));
                changed = true;
            }
            for line in rest {
                edits.replacements.push((*line, String::new()));
                changed = true;
            }
        }
        if changed {
            edits.updates.push(ChangeStatusUpdate {
                url: url.to_string(),
                state: status.unwrap_or(ChangeStatus::Open),
                previous: status,
                branch_written: None,
                title_written: Some(title.to_string()),
            });
        }
        return;
    }
    let record = |updates: &mut Vec<ChangeStatusUpdate>| {
        updates.push(ChangeStatusUpdate {
            url: url.to_string(),
            state: status.unwrap_or(ChangeStatus::Open),
            previous: status,
            branch_written: None,
            title_written: Some(title.to_string()),
        });
    };
    // A hand-placed `%% <title> %%` already shows the title. Leave it.
    if hand {
        if healed {
            record(edits.updates);
        }
        return;
    }
    // Every marked copy is binary-owned and a heading has one title, so a
    // rename folds the marked copies of any older title as well. A copy that
    // has children carries the title and is rewritten in place; then every
    // marked leaf goes.
    let marked: Vec<usize> = tree
        .children
        .iter()
        .copied()
        .filter(|&line| {
            agent_doc_element_queue::change_status::title_comment_inner(child_body(plain, line))
                .is_some()
        })
        .collect();
    if marked.iter().any(|&line| has_children(line)) {
        let mut changed = healed;
        for &line in &marked {
            if !has_children(line) {
                edits.replacements.push((line, String::new()));
                changed = true;
            } else if let Some(rewritten) = rewrite_comment(&lines[line], &marker_text)
                && rewritten != lines[line]
            {
                edits.replacements.push((line, rewritten));
                changed = true;
            }
        }
        if changed {
            record(edits.updates);
        }
        return;
    }
    let rewrite_at = previous_title
        .and_then(|previous| {
            tree.children
                .iter()
                .copied()
                .find(|&line| child_shows_title(child_body(plain, line), previous))
        })
        .or_else(|| marked.first().copied())
        .or_else(|| {
            let first = *tree.children.first()?;
            adoptable_title_note(plain, first).then_some(first)
        });
    if let Some(line) = rewrite_at
        && let Some(rewritten) = rewrite_comment(&lines[line], &marker_text)
    {
        edits.replacements.push((line, rewritten));
        for &other in marked.iter().filter(|&&other| other != line) {
            edits.replacements.push((other, String::new()));
        }
        record(edits.updates);
        return;
    }
    if rewrite_at.is_some() {
        if healed {
            record(edits.updates);
        }
        return;
    }
    edits
        .insertions
        .push((head + 1, format!("{indent}- {marker_text}\n")));
    record(edits.updates);
}

/// `content` with every unclaimed pull-request queue tree's status marker
/// and branch comment set from `facts`, or `None` when nothing changes. A
/// fact `facts` does not know is left as it is.
pub fn merge_change_status_markers(
    content: &str,
    facts: &dyn Fn(&ChangeRequest) -> ChangeMarkerFacts,
) -> Option<(String, Vec<ChangeStatusUpdate>)> {
    let heads = change_status_heads(content);
    if heads.is_empty() {
        return None;
    }
    let mut lines: Vec<String> = content.split_inclusive('\n').map(str::to_string).collect();
    let plain: Vec<&str> = content.lines().collect();
    // Line edits, applied bottom-up so earlier indexes stay valid.
    let mut replacements: Vec<(usize, String)> = Vec::new();
    let mut insertions: Vec<(usize, String)> = Vec::new();
    let mut updates = Vec::new();
    for head in heads {
        if head.claimed {
            continue;
        }
        let found = facts(&head.request);
        let branch = found
            .branch
            .as_deref()
            .and_then(agent_doc_element_queue::change_status::display_branch)
            .map(str::to_string);
        let previous_branch = found
            .previous_branch
            .as_deref()
            .and_then(agent_doc_element_queue::change_status::display_branch)
            .map(str::to_string)
            .filter(|previous| branch.as_ref().is_some_and(|current| previous != current));
        let title = found
            .title
            .as_deref()
            .and_then(agent_doc_element_queue::change_status::display_title)
            .map(str::to_string);
        let previous_title = found
            .previous_title
            .as_deref()
            .and_then(agent_doc_element_queue::change_status::display_title)
            .map(str::to_string)
            .filter(|previous| title.as_ref().is_some_and(|current| previous != current));
        if found.status.is_none() && branch.is_none() && title.is_none() {
            continue;
        }
        let tree = tree_of(&plain, head.line);
        if !tree.has_children() {
            continue;
        }
        let indent = tree
            .child_indent
            .clone()
            .unwrap_or_else(|| "  ".to_string());
        if let Some(observed) = found.status {
            let existing: Vec<(usize, ChangeStatus)> = tree
                .children
                .iter()
                .filter_map(|&line| {
                    let (_, body) = list_body(plain[line])?;
                    status_comment(body).map(|found| (line, found))
                })
                .collect();
            if existing.is_empty() {
                let at = status_insert_at(&plain, head.line, &tree);
                insertions.push((at, format!("{indent}- {}\n", marker(observed))));
                updates.push(ChangeStatusUpdate {
                    url: head.request.url(),
                    state: observed,
                    previous: None,
                    branch_written: None,
                    title_written: None,
                });
            } else {
                for (line, found_status) in existing {
                    if found_status == observed {
                        continue;
                    }
                    if let Some(rewritten) = rewrite_comment(&lines[line], &marker(observed)) {
                        replacements.push((line, rewritten));
                        updates.push(ChangeStatusUpdate {
                            url: head.request.url(),
                            state: observed,
                            previous: Some(found_status),
                            branch_written: None,
                            title_written: None,
                        });
                    }
                }
            }
        }
        if let Some(branch_name) = branch.clone() {
            let marker_text = format!("%% {branch_name} %%");
            let inner_is = |line: usize, want: &str| {
                list_body(plain[line]).is_some_and(|(_, body)| {
                    agent_doc_element_queue::change_status::comment_inner(body) == Some(want)
                        && status_comment(body).is_none()
                })
            };
            let present = tree
                .children
                .iter()
                .any(|&line| inner_is(line, branch_name.as_str()));
            if !present {
                let rewritten = previous_branch.as_deref().and_then(|previous| {
                    let line = tree
                        .children
                        .iter()
                        .find(|&&line| inner_is(line, previous))?;
                    rewrite_comment(&lines[*line], &marker_text).map(|text| (*line, text))
                });
                if let Some((line, text)) = rewritten {
                    replacements.push((line, text));
                    updates.push(ChangeStatusUpdate {
                        url: head.request.url(),
                        state: found.status.unwrap_or(ChangeStatus::Open),
                        previous: found.status,
                        branch_written: Some(branch_name),
                        title_written: None,
                    });
                } else {
                    let at = branch_insert_at(&plain, head.line, &tree);
                    insertions.push((at, format!("{indent}- {marker_text}\n")));
                    updates.push(ChangeStatusUpdate {
                        url: head.request.url(),
                        state: found.status.unwrap_or(ChangeStatus::Open),
                        previous: found.status,
                        branch_written: Some(branch_name),
                        title_written: None,
                    });
                }
            }
        }
        if let Some(ref title) = title {
            let url = head.request.url();
            place_title_comment(
                TitlePlacement {
                    plain: &plain,
                    lines: &lines,
                    tree: &tree,
                    head: head.line,
                    indent: &indent,
                    url: &url,
                    status: found.status,
                    title,
                    previous_title: previous_title.as_deref(),
                },
                &mut TitleEdits {
                    replacements: &mut replacements,
                    insertions: &mut insertions,
                    updates: &mut updates,
                },
            );
        }
    }
    if replacements.is_empty() && insertions.is_empty() {
        return None;
    }
    for (line, text) in replacements {
        lines[line] = text;
    }
    insertions.sort_by_key(|insertion| std::cmp::Reverse(insertion.0));
    for (at, text) in insertions {
        if at > 0 && at == lines.len() && !lines[at - 1].ends_with('\n') {
            lines[at - 1].push('\n');
        }
        lines.insert(at.min(lines.len()), text);
    }
    Some((lines.concat(), updates))
}

#[cfg(test)]
#[path = "change_status_tests.rs"]
mod tests;
