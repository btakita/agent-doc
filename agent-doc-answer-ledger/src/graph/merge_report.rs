//! Operator merge reports and the rows they concern (`#mergereport`).
//!
//! The operator tells the session a pull request merged by writing, in a
//! queue (`agent:queue` / `agent:run` / `agent:loop`):
//!
//! - a row whose whole text is `<pull URL> merged` or `owner/repo#N merged`
//!   (`is merged` / `was merged` also read, a trailing `.` or `!` is ignored), or
//! - a child row whose whole text is `merged` under a `### <pull URL>` heading
//!   (a list heading `- ### <url>` or a markdown heading).
//!
//! A struck, checked, or fenced line is not a report. [`merge_reports`] finds
//! them; [`related_rows`] lists every live tracked row (queue, backlog, todo,
//! review) that concerns one pull request:
//!
//! - its line cites the URL, the `owner/repo#N` shorthand, or names it in an
//!   `until=` / `after=` condition ([`citation_role`]);
//! - it sits under that pull request's heading;
//! - one hop: its own leading `[#id]` is an id a directly related row carries.
//!
//! A label line (`**Prompt:** <url>`) counts for the row that owns it. Agent
//! response trees (`**Response …**` and their details), `%% … %%` metadata,
//! and HTML comments are not rows. Pure: no I/O.

use std::collections::BTreeSet;

use serde::Serialize;

use super::upstream::{
    CitationRole, GithubUpstream, GithubUpstreamKind, citation_role, explicit_upstreams,
    shorthand_refs,
};
use crate::extract::bracket_ids;

/// Components that hold operator queue rows.
const QUEUE_COMPONENTS: [&str; 3] = ["queue", "run", "loop"];
/// Components whose live rows are tracked work.
const TRACKED_COMPONENTS: [&str; 7] = [
    "queue", "run", "loop", "backlog", "pending", "todo", "review",
];

/// One operator statement that a pull request merged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MergeReport {
    pub upstream: GithubUpstream,
    /// 1-based line of the report.
    pub line: usize,
    /// The trimmed report line.
    pub text: String,
}

/// Why a row concerns the reported pull request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RelatedRole {
    /// The row (or a label line it owns) cites the URL.
    Cites,
    /// The row names it only in an `until=` / `after=` condition.
    Until,
    /// The row cites `owner/repo#N`.
    Shorthand,
    /// The row sits under the pull request's `### <url>` heading.
    UnderHeading,
    /// The row's own leading `[#id]` is carried by a directly related row.
    SharesId,
}

impl RelatedRole {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cites => "cites",
            Self::Until => "until",
            Self::Shorthand => "shorthand",
            Self::UnderHeading => "under_heading",
            Self::SharesId => "shares_id",
        }
    }

    fn from_citation(role: CitationRole) -> Self {
        match role {
            CitationRole::Cites => Self::Cites,
            CitationRole::Until => Self::Until,
            CitationRole::Shorthand => Self::Shorthand,
        }
    }
}

/// One live tracked row that concerns a pull request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RelatedRow {
    /// 1-based line of the row.
    pub line: usize,
    /// The component the row sits in (`run`, `backlog`, …).
    pub component: String,
    pub role: RelatedRole,
    /// The row's own leading `[#id]`s.
    pub ids: Vec<String>,
    /// The trimmed row, clipped.
    pub text: String,
}

/// Every operator merge report in `content`'s queue components, in document
/// order, one per (pull request, line).
pub fn merge_reports(content: &str) -> Vec<MergeReport> {
    let mut out = Vec::new();
    for (component, rows) in component_rows(content) {
        if !QUEUE_COMPONENTS.contains(&component.as_str()) {
            continue;
        }
        for row in rows {
            if !row.live || row.kind != RowKind::Item {
                continue;
            }
            let upstream = match merged_phrase(&row.core) {
                Some(MergedPhrase::Bare) => row.heading_pull.clone(),
                Some(MergedPhrase::Ref(upstream)) => Some(upstream),
                None => None,
            };
            if let Some(upstream) = upstream {
                out.push(MergeReport {
                    upstream,
                    line: row.line,
                    text: clip(&row.raw),
                });
            }
        }
    }
    out
}

/// The live tracked rows of `content` that concern `upstream`, in line order.
/// Merge-report lines themselves are not listed.
pub fn related_rows(content: &str, upstream: &GithubUpstream) -> Vec<RelatedRow> {
    let report_lines: BTreeSet<usize> = merge_reports(content)
        .into_iter()
        .filter(|report| &report.upstream == upstream)
        .map(|report| report.line)
        .collect();
    let components = component_rows(content);
    let mut direct: Vec<RelatedRow> = Vec::new();
    for (component, rows) in &components {
        if !TRACKED_COMPONENTS.contains(&component.as_str()) {
            continue;
        }
        for row in rows {
            if !row.live || row.kind == RowKind::Skip || report_lines.contains(&row.line) {
                continue;
            }
            let role = citation_role(&row.raw, upstream)
                .map(RelatedRole::from_citation)
                .or_else(|| {
                    (row.kind == RowKind::Item && row.heading_pull.as_ref() == Some(upstream))
                        .then_some(RelatedRole::UnderHeading)
                });
            let Some(role) = role else {
                continue;
            };
            // A label line counts for the row that owns it.
            let owner = match row.kind {
                RowKind::Label => match row.owner_line.and_then(|line| find(rows, line)) {
                    Some(owner) => owner,
                    None => continue,
                },
                _ => row,
            };
            if report_lines.contains(&owner.line) {
                continue;
            }
            push_related(&mut direct, component, owner, role);
        }
    }
    let carried: BTreeSet<String> = direct
        .iter()
        .flat_map(|row| {
            let source = components
                .iter()
                .flat_map(|(_, rows)| rows.iter())
                .find(|candidate| candidate.line == row.line);
            source
                .map(|source| bracket_ids(&source.raw))
                .unwrap_or_default()
        })
        .collect();
    let mut out = direct.clone();
    for (component, rows) in &components {
        if !TRACKED_COMPONENTS.contains(&component.as_str()) {
            continue;
        }
        for row in rows {
            if !row.live
                || row.kind != RowKind::Item
                || report_lines.contains(&row.line)
                || out.iter().any(|seen| seen.line == row.line)
            {
                continue;
            }
            if row.ids.iter().any(|id| carried.contains(id)) {
                push_related(&mut out, component, row, RelatedRole::SharesId);
            }
        }
    }
    out.sort_by_key(|row| row.line);
    out
}

fn push_related(out: &mut Vec<RelatedRow>, component: &str, row: &Row, role: RelatedRole) {
    if let Some(seen) = out.iter_mut().find(|seen| seen.line == row.line) {
        seen.role = seen.role.min(role);
        return;
    }
    out.push(RelatedRow {
        line: row.line,
        component: component.to_string(),
        role,
        ids: row.ids.clone(),
        text: clip(&row.raw),
    });
}

fn find(rows: &[Row], line: usize) -> Option<&Row> {
    rows.iter().find(|row| row.line == line)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowKind {
    /// A work row.
    Item,
    /// A `**Label:** value` line that belongs to the row above it.
    Label,
    /// Metadata, a response tree, or a comment: never a row.
    Skip,
}

#[derive(Debug, Clone)]
struct Row {
    line: usize,
    raw: String,
    /// The row text with bullet, checkbox, heading marker, icons, `⟦…⟧`
    /// projections and `[#id]` tokens removed.
    core: String,
    ids: Vec<String>,
    kind: RowKind,
    /// Not struck, not checked, and no ancestor is struck.
    live: bool,
    /// The pull request of the nearest enclosing `### <url>` heading.
    heading_pull: Option<GithubUpstream>,
    /// For a label line, the line of the row that owns it.
    owner_line: Option<usize>,
}

struct Frame {
    indent: usize,
    line: usize,
    kind: RowKind,
    live: bool,
    pull: Option<GithubUpstream>,
    response: bool,
}

/// Each top-level component's list rows, with ancestry resolved.
fn component_rows(content: &str) -> Vec<(String, Vec<Row>)> {
    let Some(bodies) = agent_doc_element::component_scope::top_level_component_bodies(content)
    else {
        return Vec::new();
    };
    let mut starts = Vec::new();
    let mut offset = 0usize;
    for (index, line) in content.split_inclusive('\n').enumerate() {
        starts.push((offset, index + 1, line.trim_end_matches(['\n', '\r'])));
        offset += line.len();
    }
    let mut out = Vec::new();
    for body in bodies {
        let lines = starts
            .iter()
            .filter(|(start, _, _)| *start >= body.body.start && *start < body.body.end)
            .map(|(_, line, text)| (*line, *text));
        out.push((body.component.name.clone(), rows_of(lines)));
    }
    out
}

fn rows_of<'a>(lines: impl Iterator<Item = (usize, &'a str)>) -> Vec<Row> {
    let mut rows = Vec::new();
    let mut stack: Vec<Frame> = Vec::new();
    // A markdown heading's pull request and liveness, until the next heading.
    let mut section: Option<(Option<GithubUpstream>, bool)> = None;
    let mut fenced = false;
    for (line, raw) in lines {
        let trimmed = raw.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            fenced = !fenced;
            continue;
        }
        if fenced || trimmed.is_empty() || trimmed.starts_with("<!--") {
            continue;
        }
        let indent = raw.len() - trimmed.len();
        let Some((rest, list)) = strip_list_marker(trimmed) else {
            continue;
        };
        if !list {
            // A markdown heading resets list ancestry.
            stack.clear();
            let core = core_text(rest);
            section = Some((pull_of(&core), !is_struck(&core)));
            continue;
        }
        while stack.last().is_some_and(|frame| frame.indent >= indent) {
            stack.pop();
        }
        let (rest, checked) = strip_checkbox(rest);
        let heading = rest.trim_start().starts_with('#') && strip_heading(rest).is_some();
        let rest = strip_heading(rest).unwrap_or(rest);
        let core = core_text(rest);
        let ancestors_live =
            stack.iter().all(|frame| frame.live) && section.as_ref().is_none_or(|(_, live)| *live);
        let in_response = stack.iter().any(|frame| frame.response);
        let response = in_response || core.starts_with("**Response");
        let kind =
            if response || core.starts_with("%%") || raw.contains("agent-doc:response-detail") {
                RowKind::Skip
            } else if core.starts_with("**") {
                RowKind::Label
            } else {
                RowKind::Item
            };
        let live = ancestors_live && !checked && !is_struck(&core);
        let heading_pull = stack
            .iter()
            .rev()
            .find_map(|frame| frame.pull.clone())
            .or_else(|| section.as_ref().and_then(|(pull, _)| pull.clone()));
        let owner_line = stack
            .iter()
            .rev()
            .find(|frame| frame.kind == RowKind::Item)
            .map(|frame| frame.line);
        let pull = heading.then(|| pull_of(&core)).flatten();
        rows.push(Row {
            line,
            raw: raw.to_string(),
            ids: leading_ids(rest),
            core,
            kind,
            live,
            heading_pull,
            owner_line,
        });
        stack.push(Frame {
            indent,
            line,
            kind,
            live,
            pull,
            response,
        });
    }
    rows
}

/// `(rest, is_list_item)` for a list item or a markdown heading; `None` for
/// any other line (paragraph text, a blockquote).
fn strip_list_marker(trimmed: &str) -> Option<(&str, bool)> {
    for marker in ["- ", "* ", "+ "] {
        if let Some(rest) = trimmed.strip_prefix(marker) {
            return Some((rest, true));
        }
    }
    let digits = trimmed.chars().take_while(char::is_ascii_digit).count();
    if digits > 0
        && let Some(rest) = trimmed[digits..]
            .strip_prefix(". ")
            .or_else(|| trimmed[digits..].strip_prefix(") "))
    {
        return Some((rest, true));
    }
    strip_heading(trimmed).map(|rest| (rest, false))
}

fn strip_heading(text: &str) -> Option<&str> {
    let text = text.trim_start();
    let hashes = text.chars().take_while(|ch| *ch == '#').count();
    if (1..=6).contains(&hashes) {
        text[hashes..].strip_prefix(' ')
    } else {
        None
    }
}

fn strip_checkbox(text: &str) -> (&str, bool) {
    for (box_, checked) in [
        ("[ ] ", false),
        ("[x] ", true),
        ("[X] ", true),
        ("[/] ", false),
        ("[-] ", false),
    ] {
        if let Some(rest) = text.strip_prefix(box_) {
            return (rest, checked);
        }
    }
    (text, false)
}

/// The text with leading icons, `⟦…⟧` projections, and every `[#id]` token
/// removed, whitespace collapsed.
fn core_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix('⟦') {
            rest = after
                .find('⟧')
                .map_or("", |end| &after[end + '⟧'.len_utf8()..]);
            out.push(' ');
            continue;
        }
        if let Some(after) = rest.strip_prefix("[#")
            && let Some(end) = after.find(']')
            && !after[..end].contains(char::is_whitespace)
        {
            rest = &after[end + 1..];
            out.push(' ');
            continue;
        }
        let ch = rest.chars().next().unwrap_or(' ');
        out.push(ch);
        rest = &rest[ch.len_utf8()..];
    }
    let collapsed = out.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed
        .trim_start_matches(|ch: char| !ch.is_ascii() && !ch.is_alphanumeric() || ch == ' ')
        .trim()
        .to_string()
}

fn leading_ids(text: &str) -> Vec<String> {
    let mut ids = Vec::new();
    let mut rest = text.trim_start();
    loop {
        let skipped = rest.trim_start_matches(|ch: char| {
            ch.is_whitespace() || (!ch.is_ascii() && !ch.is_alphanumeric() && ch != '⟦')
        });
        if let Some(after) = skipped.strip_prefix('⟦') {
            rest = after
                .find('⟧')
                .map_or("", |end| &after[end + '⟧'.len_utf8()..]);
            continue;
        }
        if let Some(after) = skipped.strip_prefix("[#")
            && let Some(end) = after.find(']')
        {
            ids.extend(bracket_ids(&skipped[..end + 3]));
            rest = &after[end + 1..];
            continue;
        }
        break;
    }
    ids
}

fn is_struck(core: &str) -> bool {
    core.len() >= 4 && core.starts_with("~~") && core.ends_with("~~")
}

/// The pull request a heading names, when it names exactly one.
fn pull_of(core: &str) -> Option<GithubUpstream> {
    let found = explicit_upstreams(core);
    match found.as_slice() {
        [only] if only.kind == GithubUpstreamKind::PullRequest => Some(only.clone()),
        _ => None,
    }
}

enum MergedPhrase {
    /// The whole row is `merged`.
    Bare,
    /// `<ref> merged`.
    Ref(GithubUpstream),
}

fn merged_phrase(core: &str) -> Option<MergedPhrase> {
    let text = core.trim().trim_end_matches(['.', '!']).trim();
    let lower = text.to_ascii_lowercase();
    let words: Vec<&str> = lower.split_whitespace().collect();
    let (last, head) = words.split_last()?;
    if *last != "merged" {
        return None;
    }
    let head = match head {
        [rest @ .., "is" | "was" | "got"] => rest,
        [rest @ .., "has", "been"] => rest,
        other => other,
    };
    if head.is_empty() {
        return Some(MergedPhrase::Bare);
    }
    let reference = head.join(" ");
    let reference = reference
        .trim_end_matches(':')
        .trim_matches(['`', '<', '>'])
        .trim();
    // A single token, or one markdown link `[label](url)`.
    let single = !reference.contains(char::is_whitespace);
    let link = reference.starts_with('[') && reference.ends_with(')') && reference.contains("](");
    if !single && !link {
        return None;
    }
    if let [only] = explicit_upstreams(reference).as_slice() {
        return (only.kind == GithubUpstreamKind::PullRequest)
            .then(|| MergedPhrase::Ref(only.clone()));
    }
    if !single {
        return None;
    }
    match shorthand_refs(reference).as_slice() {
        [(owner, repo, number)] if reference == format!("{owner}/{repo}#{number}") => Some(
            MergedPhrase::Ref(GithubUpstream::pull_request(owner, repo, *number)),
        ),
        _ => None,
    }
}

fn clip(line: &str) -> String {
    let trimmed = line.trim();
    let mut chars = trimmed.chars();
    let clipped: String = chars.by_ref().take(239).collect();
    if chars.next().is_some() {
        format!("{clipped}…")
    } else {
        clipped
    }
}

#[cfg(test)]
#[path = "merge_report_tests.rs"]
mod tests;
