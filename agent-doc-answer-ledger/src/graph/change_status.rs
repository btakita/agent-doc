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
//!   - %% open %%
//!   - #review
//! ```
//!
//! The binary keeps one child comment, `%% open %%`, `%% closed %%` or
//! `%% merged %%`, equal to the change request's last observed state. This
//! module is the pure half: [`merge_change_status_markers`] rewrites the
//! document from a state lookup, and [`gitlab_status_watches`] lists the
//! GitLab merge requests whose state the observer must look up (GitHub pull
//! requests already sit in the upstream watch set through
//! [`DecisionGraph::queue_head_upstreams`]).
//!
//! Rules, each chosen so the marker never changes what the queue does:
//!
//! - **Idempotent.** An existing status comment among the head's direct
//!   children (`%% open %%`, `%% closed %%` or `%% merged %%`, any case and
//!   spacing) is rewritten in place; a second one is never appended.
//! - **Inert.** A list comment is not a queue item (`#commentleaf`), so the
//!   marker adds no work. A head with no children is skipped: a comment
//!   child would turn an executable leaf into a note-only heading
//!   (`#prurlcommentnote`, `#commentonlyoutbox`).
//! - **Unclaimed only.** A head a worker attempt handle holds is left as it
//!   is until the claim ends.
//! - **Observed only.** An unknown state (never looked up, or every lookup
//!   failed) writes nothing, so a network or auth failure leaves the row
//!   unchanged.
//! - **Placement.** A new marker goes after the head's leading single-line
//!   comment children (the title and author notes), before its first other
//!   child.
//!
//! [`DecisionGraph::queue_head_upstreams`]: super::DecisionGraph::queue_head_upstreams

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use super::upstream::GithubUpstream;
use super::upstream_settled::UpstreamState;
use crate::extract::observe;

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

/// The GitLab merge requests the unclaimed pull-request queue trees of
/// `content` name. Heads without children are left out: they get no marker.
pub fn gitlab_status_watches(content: &str) -> BTreeSet<GitlabMergeRequest> {
    let lines: Vec<&str> = content.lines().collect();
    change_status_heads(content)
        .into_iter()
        .filter(|head| !head.claimed && tree_of(&lines, head.line).has_children())
        .filter_map(|head| match head.request {
            ChangeRequest::Gitlab(request) => Some(request),
            ChangeRequest::Github(_) => None,
        })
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

/// The state a status comment body (`%% merged %%`) names.
fn status_comment(body: &str) -> Option<UpstreamState> {
    let inner = body
        .trim()
        .strip_prefix("%%")?
        .strip_suffix("%%")?
        .trim()
        .to_ascii_lowercase();
    match inner.as_str() {
        "open" => Some(UpstreamState::Open),
        "closed" => Some(UpstreamState::Closed),
        "merged" => Some(UpstreamState::Merged),
        _ => None,
    }
}

/// A one-line `%% note %%` with a body.
fn is_single_line_comment(body: &str) -> bool {
    let body = body.trim();
    body.len() > 4
        && body.starts_with("%%")
        && body.ends_with("%%")
        && !body[2..body.len() - 2].trim().is_empty()
}

fn marker(state: UpstreamState) -> String {
    format!("%% {} %%", state.as_str())
}

/// One marker change [`merge_change_status_markers`] made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeStatusUpdate {
    pub url: String,
    pub state: UpstreamState,
    /// The state the marker named before, `None` when it was added.
    pub previous: Option<UpstreamState>,
}

/// `content` with every unclaimed pull-request queue tree's status marker
/// set to `state(request)`, or `None` when nothing changes. A request
/// `state` does not know is left as it is.
pub fn merge_change_status_markers(
    content: &str,
    state: &dyn Fn(&ChangeRequest) -> Option<UpstreamState>,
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
        let Some(observed) = state(&head.request) else {
            continue;
        };
        let tree = tree_of(&plain, head.line);
        if !tree.has_children() {
            continue;
        }
        let existing: Vec<(usize, UpstreamState)> = tree
            .children
            .iter()
            .filter_map(|&line| {
                let (_, body) = list_body(plain[line])?;
                status_comment(body).map(|found| (line, found))
            })
            .collect();
        if existing.is_empty() {
            let mut at = head.line + 1;
            for &child in &tree.children {
                let body = list_body(plain[child]).map_or("", |(_, body)| body);
                let next_deeper = plain.get(child + 1).is_some_and(|next| {
                    !next.trim().is_empty() && indent_width(next) > indent_width(plain[child])
                });
                if is_single_line_comment(body) && !next_deeper {
                    at = child + 1;
                } else {
                    break;
                }
            }
            let indent = tree
                .child_indent
                .clone()
                .unwrap_or_else(|| "  ".to_string());
            insertions.push((at, format!("{indent}- {}\n", marker(observed))));
            updates.push(ChangeStatusUpdate {
                url: head.request.url(),
                state: observed,
                previous: None,
            });
            continue;
        }
        for (line, found) in existing {
            if found == observed {
                continue;
            }
            let raw = &lines[line];
            let eol = &raw[raw.trim_end_matches(['\n', '\r']).len()..];
            let text = raw.trim_end_matches(['\n', '\r']);
            let Some((indent, body)) = list_body(text) else {
                continue;
            };
            let bullet = &text[indent.len()..text.len() - body.len()];
            replacements.push((line, format!("{indent}{bullet}{}{eol}", marker(observed))));
            updates.push(ChangeStatusUpdate {
                url: head.request.url(),
                state: observed,
                previous: Some(found),
            });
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
