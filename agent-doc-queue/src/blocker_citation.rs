//! Bare-number citations in stays-open blocker clauses.
//!
//! A blocker clause that cites only pull request or issue numbers
//! (`(stays open: blocked behind the #385 decision; waits on haiven-contracts #223)`)
//! does not hold its row back: all-digit ids are references, never blockers
//! (see [`crate::queue_blocked`]). The operator usually meant the opposite.
//!
//! This module plans the repair. For each bare `#N` in such a clause it
//! resolves the repository from, in order: a repository named right before the
//! number (`haiven-contracts #223`, `owner/repo PR #223`); the GitHub pull
//! request and issue links in the item's own text and in the queue rows that
//! name it; the `### <GitHub URL>` heading those rows (or the item) sit under;
//! the repository named at the front of the containing queue's `preset=`
//! (`preset="haiven-sdk: #pr-preset"`); and the document's `#repo` preset. The
//! first source that names any repository decides: one repository resolves the
//! number, several make it ambiguous.
//!
//! The caller verifies a resolved number against GitHub (the lookup is IO and
//! lives outside this crate) and [`reconcile`] rewrites the citation to the
//! link form the blocker derivation reads: `#<repo>-pr<N> (<URL>)` (or
//! `-issue<N>` for an issue). That id is an external blocker, so the row is
//! held until the decision graph settles it when the pull request or issue
//! closes (`<!-- agent-doc:blocker-settled ... -->`). An ambiguous or
//! unverifiable number is left as written and reported as one question that
//! names the candidates.
//!
//! Only clauses that would otherwise not gate are touched: a clause that cites
//! a known tracked id already gates on tracked work, and a clause that names an
//! external id which is not itself a pull request or issue link is left to its
//! author.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use agent_doc_element::{element, todo};
use agent_doc_element_backlog::backlog;

use crate::queue_blocked::{cited_hash_ids, is_reference_number, stays_open_clause_bodies};

/// One GitHub repository, lowercased.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GithubRepo {
    pub owner: String,
    pub repo: String,
}

impl GithubRepo {
    pub fn new(owner: &str, repo: &str) -> Self {
        Self {
            owner: owner.to_ascii_lowercase(),
            repo: repo.to_ascii_lowercase(),
        }
    }

    /// `owner/repo`.
    pub fn slug(&self) -> String {
        format!("{}/{}", self.owner, self.repo)
    }
}

/// Pull request or issue. GitHub shares one number space per repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CitationKind {
    PullRequest,
    Issue,
}

/// What a GitHub lookup of `owner/repo` number `N` found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CitationLookup {
    /// The number exists; `open` is its state when the lookup reported one.
    Found {
        kind: CitationKind,
        open: Option<bool>,
    },
    /// The repository has no pull request or issue with that number.
    Missing,
    /// The lookup could not answer (offline, timeout, no `gh`). Retried later.
    Unavailable,
}

/// Where a resolved repository came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepoSource {
    /// Named right before the number (`haiven-contracts #223`).
    Qualifier,
    /// Pull request or issue links in the item or a queue row naming it.
    OwnLinks,
    /// A `### <GitHub URL>` heading above the item or a queue row naming it.
    ParentHeading,
    /// The leading repository of the containing queue's `preset=`.
    QueuePreset,
    /// The document's `#repo` preset.
    DocumentRepo,
}

impl RepoSource {
    pub fn describe(self) -> &'static str {
        match self {
            Self::Qualifier => "the repository named before the number",
            Self::OwnLinks => "the item's own pull request and issue links",
            Self::ParentHeading => "the pull request heading the row sits under",
            Self::QueuePreset => "the queue's preset repository",
            Self::DocumentRepo => "the document's `#repo` preset",
        }
    }
}

/// How a bare number's repository resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepoResolution {
    Resolved {
        repo: GithubRepo,
        source: RepoSource,
    },
    /// One source named several repositories.
    Ambiguous {
        candidates: Vec<GithubRepo>,
        source: RepoSource,
    },
    /// No source named a repository. `candidates` are the repositories the
    /// document links anywhere.
    Unresolved { candidates: Vec<GithubRepo> },
}

/// One bare `#N` in a blocker clause that does not gate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BareBlockerCitation {
    /// Tracked item whose clause cites the number (lowercase, no `#`).
    pub item_id: String,
    pub number: u64,
    /// Byte range in the document replaced by the link form: the `#N` token,
    /// plus a repository qualifier written right before it.
    pub start: usize,
    pub end: usize,
    /// `content[start..end]` at planning time.
    pub original: String,
    pub resolution: RepoResolution,
}

/// Outcome of [`reconcile`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BlockerCitationReconcile {
    /// The rewritten document, when any citation was linked.
    pub content: Option<String>,
    /// `(citation, repo, kind, open)` for each linked citation.
    pub linked: Vec<(BareBlockerCitation, GithubRepo, CitationKind, Option<bool>)>,
    /// One operator question per citation left as written.
    pub questions: Vec<String>,
}

/// The blocker id the link form cites: `<repo>-pr<N>` or `<repo>-issue<N>`.
pub fn link_form_id(repo: &GithubRepo, kind: CitationKind, number: u64) -> String {
    let mut slug = String::new();
    for ch in repo.repo.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let slug = slug.trim_matches('-');
    let suffix = match kind {
        CitationKind::PullRequest => "pr",
        CitationKind::Issue => "issue",
    };
    if slug.is_empty() {
        format!("{suffix}{number}")
    } else {
        format!("{slug}-{suffix}{number}")
    }
}

/// The GitHub URL of `repo` number `number`.
pub fn citation_url(repo: &GithubRepo, kind: CitationKind, number: u64) -> String {
    let path = match kind {
        CitationKind::PullRequest => "pull",
        CitationKind::Issue => "issues",
    };
    format!(
        "https://github.com/{}/{}/{path}/{number}",
        repo.owner, repo.repo
    )
}

/// The text that replaces a bare citation: `#<id> (<URL>)`.
pub fn link_form(repo: &GithubRepo, kind: CitationKind, number: u64) -> String {
    format!(
        "#{} ({})",
        link_form_id(repo, kind, number),
        citation_url(repo, kind, number)
    )
}

/// The number a pull request or issue link-form id ends in (`unrealpr7`,
/// `haiven-sdk-pr385`, `agent-doc-issue12`).
pub fn link_form_number(id: &str) -> Option<u64> {
    let lower = id.to_ascii_lowercase();
    let digits_at = lower
        .char_indices()
        .rev()
        .take_while(|(_, c)| c.is_ascii_digit())
        .last()
        .map(|(at, _)| at)?;
    let head = &lower[..digits_at];
    if !(head.ends_with("pr") || head.ends_with("issue")) {
        return None;
    }
    lower[digits_at..].parse().ok()
}

/// Every bare number in a stays-open blocker clause that does not gate, with
/// its repository resolution.
pub fn plan(content: &str) -> Vec<BareBlockerCitation> {
    // Cheap text gate: no document parse unless some blocker clause anywhere
    // cites a bare number.
    let any_bare = stays_open_clause_bodies(content)
        .into_iter()
        .any(|body| body.to_ascii_lowercase().contains("block") && !bare_numbers(body).is_empty());
    if !any_bare {
        return Vec::new();
    }
    let Ok(components) = element::parse(content) else {
        return Vec::new();
    };
    let context = DocumentContext::build(content, &components);
    let mut out = Vec::new();
    for comp in &components {
        if !(element::is_backlog_component(&comp.name)
            || element::is_review_component(&comp.name)
            || todo::is_todo_component(&comp.name))
        {
            continue;
        }
        let base = comp.open_end;
        for item in scan_items(comp.content(content), base) {
            if !item.open {
                continue;
            }
            for (line_start, line) in &item.lines {
                for body in stays_open_clause_bodies(line) {
                    if !body.to_ascii_lowercase().contains("block") {
                        continue;
                    }
                    let body_offset = line_start + subslice_offset(line, body);
                    out.extend(plan_clause(&item, body, body_offset, &context, content));
                }
            }
        }
    }
    out
}

/// Plan, verify each resolved number with `lookup`, and rewrite the verified
/// ones to the link form. A number `lookup` cannot answer stays as written
/// with no question, so the next pass retries it.
pub fn reconcile(
    content: &str,
    mut lookup: impl FnMut(&GithubRepo, u64) -> CitationLookup,
) -> BlockerCitationReconcile {
    let mut result = BlockerCitationReconcile::default();
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    for citation in plan(content) {
        match citation.resolution.clone() {
            RepoResolution::Resolved { repo, source } => match lookup(&repo, citation.number) {
                CitationLookup::Found { kind, open } => {
                    edits.push((
                        citation.start,
                        citation.end,
                        link_form(&repo, kind, citation.number),
                    ));
                    result.linked.push((citation, repo, kind, open));
                }
                CitationLookup::Missing => {
                    result.questions.push(format!(
                        "The blocker clause of [#{item}] cites `#{number}` as a bare number, so it does not hold the row back. \
                         agent-doc resolved it to {slug} from {source_text}, but {slug} has no pull request or issue #{number}. \
                         Which repository is it in? Rewrite `{original}` as `#<repo>-pr{number} (<pull request URL>)` \
                         and agent-doc holds the row until that pull request closes.",
                        item = citation.item_id,
                        number = citation.number,
                        source_text = source.describe(),
                        slug = repo.slug(),
                        original = citation.original,
                    ));
                }
                CitationLookup::Unavailable => {}
            },
            RepoResolution::Ambiguous { candidates, source } => {
                result.questions.push(format!(
                    "The blocker clause of [#{item}] cites `#{number}` as a bare number, so it does not hold the row back. \
                     Which repository is it in: {names}? Each comes from {source_text}. \
                     Rewrite `{original}` as `#<repo>-pr{number} (<pull request URL>)` and agent-doc \
                     holds the row until that pull request closes.",
                    item = citation.item_id,
                    number = citation.number,
                    names = or_list(&candidates),
                    source_text = source.describe(),
                    original = citation.original,
                ));
            }
            RepoResolution::Unresolved { candidates } => {
                let names = if candidates.is_empty() {
                    "no repository is linked from this document".to_string()
                } else {
                    const SHOWN: usize = 8;
                    let more = candidates.len().saturating_sub(SHOWN);
                    let shown = or_list(&candidates[..candidates.len().min(SHOWN)]);
                    if more == 0 {
                        format!("the document links {shown}")
                    } else {
                        format!("the document links {shown}, and {more} more")
                    }
                };
                result.questions.push(format!(
                    "The blocker clause of [#{item}] cites `#{number}` as a bare number, so it does not hold the row back. \
                     Which repository is it in? Nothing names one for this item ({names}). \
                     Rewrite `{original}` as `#<repo>-pr{number} (<pull request URL>)` and agent-doc \
                     holds the row until that pull request closes.",
                    item = citation.item_id,
                    number = citation.number,
                    original = citation.original,
                ));
            }
        }
    }
    if edits.is_empty() {
        return result;
    }
    edits.sort_by_key(|edit| std::cmp::Reverse(edit.0));
    let mut next = content.to_string();
    for (start, end, text) in edits {
        next.replace_range(start..end, &text);
    }
    result.content = Some(next);
    result
}

fn or_list(repos: &[GithubRepo]) -> String {
    let names: Vec<String> = repos.iter().map(GithubRepo::slug).collect();
    match names.len() {
        0 => String::new(),
        1 => names[0].clone(),
        2 => format!("{} or {}", names[0], names[1]),
        _ => format!(
            "{}, or {}",
            names[..names.len() - 1].join(", "),
            names[names.len() - 1]
        ),
    }
}

fn subslice_offset(outer: &str, inner: &str) -> usize {
    inner.as_ptr() as usize - outer.as_ptr() as usize
}

/// One tracked item: its own lines (header plus continuation) with their
/// document byte offsets.
struct ScannedItem<'a> {
    id: String,
    open: bool,
    lines: Vec<(usize, &'a str)>,
    /// GitHub repositories of a `### <URL>` heading above the item.
    heading_repos: Vec<GithubRepo>,
}

impl ScannedItem<'_> {
    fn text(&self) -> String {
        self.lines
            .iter()
            .map(|(_, line)| *line)
            .collect::<Vec<_>>()
            .join("\n")
    }
}

fn lines_with_offsets(body: &str, base: usize) -> Vec<(usize, &str)> {
    let mut out = Vec::new();
    let mut offset = base;
    for raw in body.split_inclusive('\n') {
        let line = raw.strip_suffix('\n').unwrap_or(raw);
        let line = line.strip_suffix('\r').unwrap_or(line);
        out.push((offset, line));
        offset += raw.len();
    }
    out
}

fn indent_of(line: &str) -> usize {
    line.len() - line.trim_start().len()
}

/// The text after a list marker (`- `, `* `, `1. `), or `None`.
fn list_item_body(line: &str) -> Option<&str> {
    let rest = line.trim_start();
    if let Some(after) = rest.strip_prefix("- ").or_else(|| rest.strip_prefix("* ")) {
        return Some(after);
    }
    let digits = rest.chars().take_while(char::is_ascii_digit).count();
    if digits > 0 {
        let after = &rest[digits..];
        return after
            .strip_prefix(". ")
            .or_else(|| after.strip_prefix(") "));
    }
    None
}

/// `(open, id)` for a tracked item header `- [ ] [#id] text`.
fn item_header(line: &str) -> Option<(bool, String)> {
    let rest = list_item_body(line)?.trim_start();
    let rest = rest.strip_prefix('[')?;
    let close = rest.find(']')?;
    let mark = rest[..close].trim();
    let rest = rest[close + 1..].trim_start();
    let rest = rest.strip_prefix("[#")?;
    let close = rest.find(']')?;
    let id = backlog::normalize_pending_id(&rest[..close]);
    if id.is_empty() {
        return None;
    }
    Some((!mark.eq_ignore_ascii_case("x"), id))
}

fn scan_items(body: &str, base: usize) -> Vec<ScannedItem<'_>> {
    let lines = lines_with_offsets(body, base);
    let mut items: Vec<ScannedItem<'_>> = Vec::new();
    let mut current: Option<(usize, usize)> = None; // (item index, header indent)
    for (index, (offset, line)) in lines.iter().enumerate() {
        if let Some((open, id)) = item_header(line) {
            let heading_repos = heading_repos_above(&lines, index);
            items.push(ScannedItem {
                id,
                open,
                lines: vec![(*offset, *line)],
                heading_repos,
            });
            current = Some((items.len() - 1, indent_of(line)));
            continue;
        }
        match current {
            Some((item, indent)) if !line.trim().is_empty() && indent_of(line) > indent => {
                items[item].lines.push((*offset, *line));
            }
            Some(_) if line.trim().is_empty() => {}
            _ => current = None,
        }
    }
    items
}

/// Repositories of the nearest `### <GitHub URL>` heading that encloses line
/// `index`: a list heading (`- ### URL`) with less indentation, or for a
/// top-level line the nearest markdown `### URL` heading above it.
fn heading_repos_above(lines: &[(usize, &str)], index: usize) -> Vec<GithubRepo> {
    let mut indent = indent_of(lines[index].1);
    for (_, line) in lines[..index].iter().rev() {
        if line.trim().is_empty() {
            continue;
        }
        let trimmed = line.trim_start();
        if trimmed.starts_with('#') && indent_of(line) == 0 {
            // A markdown heading closes the search either way.
            return trimmed
                .strip_prefix("### ")
                .map(github_upstream_repos)
                .unwrap_or_default();
        }
        let line_indent = indent_of(line);
        if line_indent >= indent {
            continue;
        }
        indent = line_indent;
        if let Some(body) = list_item_body(line)
            && let Some(heading) = body.trim_start().strip_prefix("### ")
        {
            let repos = github_upstream_repos(heading);
            if !repos.is_empty() {
                return repos;
            }
        }
        if indent == 0 {
            break;
        }
    }
    Vec::new()
}

/// Repositories of `github.com/<owner>/<repo>/pull|pulls|issues/<n>` links.
fn github_upstream_repos(text: &str) -> Vec<GithubRepo> {
    let mut out: Vec<GithubRepo> = github_links(text)
        .into_iter()
        .filter(|(_, tail)| {
            ["pull/", "pulls/", "issues/"].iter().any(|kind| {
                tail.strip_prefix(kind)
                    .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
            })
        })
        .map(|(repo, _)| repo)
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Every `github.com/<owner>/<repo>` link in `text`, with the path after the
/// repository (`pull/12...`, possibly empty).
fn github_links(text: &str) -> Vec<(GithubRepo, &str)> {
    const RESERVED: &[&str] = &[
        "orgs",
        "settings",
        "apps",
        "marketplace",
        "features",
        "topics",
        "users",
        "sponsors",
        "notifications",
        "login",
    ];
    let mut out = Vec::new();
    let lower = text.to_ascii_lowercase();
    let mut from = 0;
    while let Some(rel) = lower[from..].find("github.com/") {
        let start = from + rel + "github.com/".len();
        from = start;
        let rest = &text[start..];
        let Some((owner, rest)) = take_name(rest) else {
            continue;
        };
        let Some(rest) = rest.strip_prefix('/') else {
            continue;
        };
        let Some((repo, rest)) = take_name(rest) else {
            continue;
        };
        if RESERVED.contains(&owner.to_ascii_lowercase().as_str()) {
            continue;
        }
        let repo = repo.trim_end_matches(".git");
        let tail = rest.strip_prefix('/').unwrap_or("");
        out.push((GithubRepo::new(owner, repo), tail));
    }
    out
}

fn take_name(text: &str) -> Option<(&str, &str)> {
    let end = text
        .char_indices()
        .find(|(_, c)| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')))
        .map_or(text.len(), |(at, _)| at);
    let name = text[..end].trim_end_matches('.');
    if name.is_empty() {
        return None;
    }
    Some((name, &text[name.len()..]))
}

/// `owner/repo` or a GitHub repository URL.
fn parse_repo_value(value: &str) -> Option<GithubRepo> {
    let value = value.trim().trim_matches(|c| c == '\'' || c == '"');
    if value.to_ascii_lowercase().contains("github.com/") {
        return github_links(value).into_iter().next().map(|(repo, _)| repo);
    }
    let (owner, repo) = value.split_once('/')?;
    let valid = |name: &str| {
        !name.is_empty()
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    (valid(owner) && valid(repo)).then(|| GithubRepo::new(owner, repo))
}

/// Document-wide facts the per-clause resolution reads.
struct DocumentContext {
    /// Own ids of every item this document tracks or tracked.
    known: HashSet<String>,
    /// Every repository linked or configured anywhere in the document.
    linked: BTreeSet<GithubRepo>,
    /// Repository names written as a queue preset prefix, which are repository
    /// names even when no link names their owner.
    declared_names: BTreeSet<String>,
    /// The document's `#repo` preset.
    document_repo: Option<GithubRepo>,
    /// Per tracked item: texts of queue rows naming it, the repositories of
    /// the headings above those rows, and their queues' preset repositories.
    rows: BTreeMap<String, RowContext>,
}

#[derive(Default)]
struct RowContext {
    texts: Vec<String>,
    heading_repos: BTreeSet<GithubRepo>,
    preset_names: BTreeSet<String>,
}

impl DocumentContext {
    fn build(content: &str, components: &[element::Component]) -> Self {
        let mut known = HashSet::new();
        for comp in components {
            if element::is_tracked_work_component(&comp.name)
                || element::is_backlog_done_component(&comp.name)
                || todo::is_todo_component(&comp.name)
            {
                known.extend(backlog::extract_done_item_own_ids(comp.content(content)));
            }
        }
        let mut linked: BTreeSet<GithubRepo> = github_links(content)
            .into_iter()
            .map(|(repo, _)| repo)
            .collect();
        let document_repo = agent_doc_frontmatter::frontmatter::parse(content)
            .ok()
            .and_then(|(frontmatter, _)| {
                frontmatter
                    .prompt_presets
                    .get("#repo")
                    .and_then(|value| parse_repo_value(value))
            });
        if let Some(repo) = &document_repo {
            linked.insert(repo.clone());
        }
        let mut declared_names = BTreeSet::new();
        let mut rows: BTreeMap<String, RowContext> = BTreeMap::new();
        for comp in components.iter().filter(|comp| comp.name == "queue") {
            let preset_name = comp
                .attrs
                .get("preset")
                .and_then(|preset| preset_repo_name(preset));
            if let Some(name) = &preset_name {
                declared_names.insert(name.clone());
            }
            let lines = lines_with_offsets(comp.content(content), comp.open_end);
            for (index, (_, line)) in lines.iter().enumerate() {
                let Some(body) = list_item_body(line) else {
                    continue;
                };
                let agent_doc_element_queue::QueueItemIdentity::Id(item) =
                    crate::queue_claim::claim_identity(body)
                else {
                    continue;
                };
                let slot = rows
                    .entry(backlog::normalize_pending_id(&item))
                    .or_default();
                slot.texts.push(body.to_string());
                slot.heading_repos
                    .extend(heading_repos_above(&lines, index));
                if let Some(name) = &preset_name {
                    slot.preset_names.insert(name.clone());
                }
            }
        }
        for repo in &linked {
            declared_names.insert(repo.repo.clone());
        }
        Self {
            known,
            linked,
            declared_names,
            document_repo,
            rows,
        }
    }

    /// Repositories with this name: the linked ones, else the name under the
    /// document's only owner.
    fn repos_named(&self, name: &str) -> Vec<GithubRepo> {
        let name = name.to_ascii_lowercase();
        let named: Vec<GithubRepo> = self
            .linked
            .iter()
            .filter(|repo| repo.repo == name)
            .cloned()
            .collect();
        if !named.is_empty() || !self.declared_names.contains(&name) {
            return named;
        }
        self.only_owner()
            .map(|owner| GithubRepo::new(owner, &name))
            .into_iter()
            .collect()
    }

    /// The owner of every linked repository, when there is exactly one.
    fn only_owner(&self) -> Option<&str> {
        let owners: BTreeSet<&str> = self.linked.iter().map(|repo| repo.owner.as_str()).collect();
        (owners.len() == 1)
            .then(|| owners.into_iter().next())
            .flatten()
    }
}

/// The repository name at the front of a queue preset (`haiven-sdk: #ip`).
fn preset_repo_name(preset: &str) -> Option<String> {
    let (head, _) = preset.split_once(':')?;
    let head = head.trim();
    let valid = !head.is_empty()
        && !head.starts_with('#')
        && head
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    valid.then(|| head.to_ascii_lowercase())
}

/// One bare `#N` token inside a clause body: byte range within the body.
struct BareNumber {
    number: u64,
    start: usize,
    end: usize,
}

fn bare_numbers(body: &str) -> Vec<BareNumber> {
    let mut out = Vec::new();
    let mut previous: Option<char> = None;
    let mut ticks = 0usize;
    for (index, ch) in body.char_indices() {
        if ch == '`' {
            ticks += 1;
        }
        if ch == '#'
            && ticks.is_multiple_of(2)
            && !previous.is_some_and(|prev| prev.is_alphanumeric())
        {
            let token: String = body[index + 1..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
                .collect();
            let token = token.trim_end_matches(['-', '_']);
            let end = index + 1 + token.len();
            let in_link_text = previous == Some('[') && body[end..].starts_with("](");
            if !token.is_empty()
                && is_reference_number(token)
                && !in_link_text
                && let Ok(number) = token.parse()
            {
                out.push(BareNumber {
                    number,
                    start: index,
                    end,
                });
            }
        }
        previous = Some(ch);
    }
    out
}

/// A repository written right before a bare number, possibly followed by a
/// kind word: `haiven-contracts #223`, `owner/repo PR #223`,
/// `haiven-contracts pull request #223`. Returns the qualifier's start offset
/// within `before`'s end-anchored text and the repositories it names.
fn qualifier_before(before: &str, context: &DocumentContext) -> Option<(usize, Vec<GithubRepo>)> {
    const KIND_WORDS: &[&str] = &["pr", "pull", "request", "issue", "pr:", "issue:"];
    let mut end = before.trim_end().len();
    loop {
        let head = &before[..end];
        let word_start = head
            .rfind(|c: char| c.is_whitespace())
            .map_or(0, |at| at + 1);
        let word = &head[word_start..];
        if word.is_empty() {
            return None;
        }
        if KIND_WORDS.contains(&word.to_ascii_lowercase().as_str()) {
            end = head[..word_start].trim_end().len();
            continue;
        }
        let token = word.trim_start_matches(|c: char| !(c.is_ascii_alphanumeric()));
        let offset = word_start + (word.len() - token.len());
        if let Some((owner, repo)) = token.split_once('/') {
            let valid = |name: &str| {
                !name.is_empty()
                    && name
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            };
            return (valid(owner) && valid(repo))
                .then(|| (offset, vec![GithubRepo::new(owner, repo)]));
        }
        let repos = context.repos_named(token);
        if !repos.is_empty() {
            return Some((offset, repos));
        }
        // An unknown hyphenated name (`haiven-contracts #223`) still reads as a
        // repository, so it never falls back to another repository's number.
        // Under the document's only owner it resolves and the lookup verifies
        // it; otherwise it is a question.
        let repo_like = token.contains(['-', '_', '.'])
            && token
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            && token.chars().any(|c| c.is_ascii_alphabetic());
        if !repo_like {
            return None;
        }
        return Some((
            offset,
            context
                .only_owner()
                .map(|owner| GithubRepo::new(owner, token))
                .into_iter()
                .collect(),
        ));
    }
}

/// The separator between two numbers of one series (`#221/#222`,
/// `#221, #222`). `and` is not one: `a/api #221 and #5` may name two
/// repositories.
fn is_series_gap(gap: &str) -> bool {
    matches!(gap.trim(), "/" | "," | "&")
}

fn plan_clause(
    item: &ScannedItem<'_>,
    body: &str,
    body_offset: usize,
    context: &DocumentContext,
    content: &str,
) -> Vec<BareBlockerCitation> {
    let cited = cited_hash_ids(body);
    if cited
        .iter()
        .any(|id| context.known.contains(&backlog::normalize_pending_id(id)))
    {
        return Vec::new();
    }
    let mut linked_numbers = BTreeSet::new();
    for id in cited.iter().filter(|id| !is_reference_number(id)) {
        match link_form_number(id) {
            Some(number) => {
                linked_numbers.insert(number);
            }
            None => return Vec::new(),
        }
    }
    let numbers = bare_numbers(body);
    if numbers.is_empty() {
        return Vec::new();
    }
    let fallback = fallback_resolution(item, context);
    let mut out = Vec::new();
    let mut previous: Option<(usize, Option<RepoResolution>)> = None;
    for bare in numbers {
        let series = previous
            .as_ref()
            .filter(|(end, _)| is_series_gap(&body[*end..bare.start]))
            .and_then(|(_, qualified)| qualified.clone());
        let qualified = qualifier_before(&body[..bare.start], context);
        let (start, resolution, qualifier_resolution) = match (qualified, series) {
            (Some((offset, repos)), _) => {
                let resolution = match repos.as_slice() {
                    [] => RepoResolution::Unresolved {
                        candidates: context.linked.iter().cloned().collect(),
                    },
                    [repo] => RepoResolution::Resolved {
                        repo: repo.clone(),
                        source: RepoSource::Qualifier,
                    },
                    _ => RepoResolution::Ambiguous {
                        candidates: repos,
                        source: RepoSource::Qualifier,
                    },
                };
                (offset, resolution.clone(), Some(resolution))
            }
            (None, Some(series)) => (bare.start, series.clone(), Some(series)),
            (None, None) => (bare.start, fallback.clone(), None),
        };
        previous = Some((bare.end, qualifier_resolution));
        if linked_numbers.contains(&bare.number) {
            continue;
        }
        let start = body_offset + start;
        let end = body_offset + bare.end;
        out.push(BareBlockerCitation {
            item_id: item.id.clone(),
            number: bare.number,
            start,
            end,
            original: content[start..end].to_string(),
            resolution,
        });
    }
    out
}

/// The resolution for a number with no repository written before it.
fn fallback_resolution(item: &ScannedItem<'_>, context: &DocumentContext) -> RepoResolution {
    let row = context.rows.get(&item.id);
    let mut own: BTreeSet<GithubRepo> = github_upstream_repos(&item.text()).into_iter().collect();
    let mut headings: BTreeSet<GithubRepo> = item.heading_repos.iter().cloned().collect();
    let mut presets: BTreeSet<GithubRepo> = BTreeSet::new();
    if let Some(row) = row {
        for text in &row.texts {
            own.extend(github_upstream_repos(text));
        }
        headings.extend(row.heading_repos.iter().cloned());
        for name in &row.preset_names {
            presets.extend(context.repos_named(name));
        }
    }
    let document: BTreeSet<GithubRepo> = context.document_repo.iter().cloned().collect();
    for (repos, source) in [
        (own, RepoSource::OwnLinks),
        (headings, RepoSource::ParentHeading),
        (presets, RepoSource::QueuePreset),
        (document, RepoSource::DocumentRepo),
    ] {
        let mut repos: Vec<GithubRepo> = repos.into_iter().collect();
        match repos.len() {
            0 => continue,
            1 => {
                return RepoResolution::Resolved {
                    repo: repos.remove(0),
                    source,
                };
            }
            _ => {
                return RepoResolution::Ambiguous {
                    candidates: repos,
                    source,
                };
            }
        }
    }
    RepoResolution::Unresolved {
        candidates: context.linked.iter().cloned().collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue_blocked::QueueBlockers;

    /// The shape observed in haiven-dev `tasks/sdk/sdk-dev.md` on 2026-12-11:
    /// the clause cites `#385` and `haiven-contracts #223` as bare numbers, so
    /// the row was never held back.
    fn sdk_dev_like() -> String {
        concat!(
            "---\nagent_doc_format: template\npresets:\n  '#repo': 'haiven-dev/haiven-sdk'\n---\n\n",
            "## haiven-contracts-prs <!-- agent:run id=\"haiven-contracts-prs\" subagents preset=\"haiven-contracts: #pr-preset\" keep -->\n",
            "- ### https://github.com/haiven-dev/haiven-contracts/pull/221\n",
            "<!-- /agent:run -->\n\n",
            "## haiven-sdk-prs <!-- agent:run id=\"haiven-sdk-prs\" subagents preset=\"haiven-sdk: #pr-preset\" keep -->\n",
            "- 📥 do [#guidederrors1903]\n",
            "<!-- /agent:run -->\n\n",
            "## Backlog <!-- agent:backlog queue -->\n",
            "- [/] [#guidederrors1903] [P1] HAVN-1903: SDK codegen (haiven-sdk #392/#393); legacy-version fixes ",
            "https://github.com/haiven-dev/haiven-sdk/pull/404 and https://github.com/haiven-dev/haiven-sdk/pull/405. ",
            "(stays open: blocked behind review/merge, the #385 release-version decision and the preview.2 release; ",
            "SDK sign-in metadata switch waits on haiven-contracts #223)\n",
            "<!-- /agent:backlog -->\n",
        )
        .to_string()
    }

    fn found_pull(open: bool) -> CitationLookup {
        CitationLookup::Found {
            kind: CitationKind::PullRequest,
            open: Some(open),
        }
    }

    #[test]
    fn bare_numbers_resolve_from_the_qualifier_and_the_items_own_links() {
        let citations = plan(&sdk_dev_like());
        let got: Vec<(u64, &str, RepoResolution)> = citations
            .iter()
            .map(|c| (c.number, c.original.as_str(), c.resolution.clone()))
            .collect();
        assert_eq!(
            got,
            vec![
                (
                    385,
                    "#385",
                    RepoResolution::Resolved {
                        repo: GithubRepo::new("haiven-dev", "haiven-sdk"),
                        source: RepoSource::OwnLinks,
                    }
                ),
                (
                    223,
                    "haiven-contracts #223",
                    RepoResolution::Resolved {
                        repo: GithubRepo::new("haiven-dev", "haiven-contracts"),
                        source: RepoSource::Qualifier,
                    }
                ),
            ]
        );
    }

    #[test]
    fn reconcile_rewrites_verified_numbers_so_the_row_is_held() {
        let content = sdk_dev_like();
        assert_eq!(
            QueueBlockers::from_content(&content).blockers_for_id("guidederrors1903"),
            None,
            "bare numbers never gate"
        );
        let mut asked = Vec::new();
        let result = reconcile(&content, |repo, number| {
            asked.push((repo.slug(), number));
            found_pull(true)
        });
        assert_eq!(
            asked,
            vec![
                ("haiven-dev/haiven-sdk".to_string(), 385),
                ("haiven-dev/haiven-contracts".to_string(), 223),
            ]
        );
        assert!(result.questions.is_empty(), "{:?}", result.questions);
        let next = result.content.expect("rewritten");
        assert!(
            next.contains(
                "the #haiven-sdk-pr385 (https://github.com/haiven-dev/haiven-sdk/pull/385) release-version decision"
            ),
            "{next}"
        );
        assert!(
            next.contains(
                "waits on #haiven-contracts-pr223 (https://github.com/haiven-dev/haiven-contracts/pull/223))"
            ),
            "{next}"
        );
        let blockers = QueueBlockers::from_content(&next);
        assert_eq!(
            blockers.blockers_for_id("guidederrors1903"),
            Some(
                &[
                    "haiven-sdk-pr385".to_string(),
                    "haiven-contracts-pr223".to_string()
                ][..]
            )
        );
        assert!(blockers.deferred_ids().contains("guidederrors1903"));

        // Idempotent: the rewritten clause has nothing left to link.
        assert!(plan(&next).is_empty());

        // Settling both pull requests releases the row.
        let settled = next.replacen(
            "---\n\n",
            "---\n\n<!-- agent-doc:blocker-settled haiven-contracts-pr223 haiven-sdk-pr385 -->\n",
            1,
        );
        assert_eq!(
            QueueBlockers::from_content(&settled).blockers_for_id("guidederrors1903"),
            None
        );
    }

    #[test]
    fn an_issue_number_links_as_an_issue() {
        let content = sdk_dev_like();
        let result = reconcile(&content, |_, number| {
            if number == 223 {
                CitationLookup::Found {
                    kind: CitationKind::Issue,
                    open: Some(true),
                }
            } else {
                CitationLookup::Unavailable
            }
        });
        let next = result.content.expect("rewritten");
        assert!(
            next.contains(
                "#haiven-contracts-issue223 (https://github.com/haiven-dev/haiven-contracts/issues/223)"
            ),
            "{next}"
        );
        // Offline for #385: left as written, no question, retried next pass.
        assert!(next.contains("the #385 release-version"));
        assert!(result.questions.is_empty());
        assert_eq!(plan(&next).len(), 1);
    }

    #[test]
    fn a_missing_number_stays_and_asks_one_question() {
        let content = sdk_dev_like();
        let result = reconcile(&content, |_, number| {
            if number == 385 {
                CitationLookup::Missing
            } else {
                found_pull(false)
            }
        });
        let next = result.content.expect("223 still links");
        assert!(next.contains("the #385 release-version"));
        assert_eq!(result.questions.len(), 1, "{:?}", result.questions);
        let question = &result.questions[0];
        assert!(question.contains("[#guidederrors1903]"), "{question}");
        assert!(question.contains("`#385`"), "{question}");
        assert!(question.contains("haiven-dev/haiven-sdk has no pull request or issue #385"));
    }

    #[test]
    fn ambiguous_own_links_ask_with_the_candidates() {
        let content = concat!(
            "## Backlog <!-- agent:backlog -->\n",
            "- [ ] [#port] Port it, see https://github.com/acme/api/pull/4 and ",
            "https://github.com/acme/web/pull/9. (stays open: blocked behind #12)\n",
            "<!-- /agent:backlog -->\n",
        );
        let mut called = false;
        let result = reconcile(content, |_, _| {
            called = true;
            found_pull(true)
        });
        assert!(!called, "an ambiguous number is never looked up");
        assert!(result.content.is_none());
        assert_eq!(result.questions.len(), 1);
        let question = &result.questions[0];
        assert!(question.contains("acme/api or acme/web"), "{question}");
        assert!(question.contains("`#12`"), "{question}");
    }

    #[test]
    fn heading_then_queue_preset_then_document_repo_resolve_in_order() {
        let heading = concat!(
            "## q <!-- agent:run preset=\"web: #pr-preset\" -->\n",
            "- ### https://github.com/acme/api/pull/40\n",
            "  - 📥 do [#fix]\n",
            "<!-- /agent:run -->\n",
            "## Backlog <!-- agent:backlog -->\n",
            "- [ ] [#fix] Fix it. (stays open: blocked behind #41)\n",
            "<!-- /agent:backlog -->\n",
        );
        assert_eq!(
            plan(heading)[0].resolution,
            RepoResolution::Resolved {
                repo: GithubRepo::new("acme", "api"),
                source: RepoSource::ParentHeading,
            }
        );
        let preset = heading.replace("- ### https://github.com/acme/api/pull/40\n  ", "");
        assert_eq!(
            plan(&preset)[0].resolution,
            RepoResolution::Unresolved {
                candidates: Vec::new()
            },
            "a preset name with no known owner names nothing"
        );
        let preset =
            format!("---\npresets:\n  '#repo': 'https://github.com/acme/api'\n---\n\n{preset}");
        assert_eq!(
            plan(&preset)[0].resolution,
            RepoResolution::Resolved {
                repo: GithubRepo::new("acme", "web"),
                source: RepoSource::QueuePreset,
            }
        );
        let document = preset.replace(" preset=\"web: #pr-preset\"", "");
        assert_eq!(
            plan(&document)[0].resolution,
            RepoResolution::Resolved {
                repo: GithubRepo::new("acme", "api"),
                source: RepoSource::DocumentRepo,
            }
        );
    }

    #[test]
    fn gating_and_foreign_clauses_are_left_alone() {
        let content = concat!(
            "## Backlog <!-- agent:backlog -->\n",
            "- [ ] [#pre] Prerequisite.\n",
            "- [ ] [#tracked] Work. (stays open: blocked behind #pre and https://github.com/a/b/pull/7 #8)\n",
            "- [ ] [#vendor] Work. (stays open: blocked behind #vendorfix; vendor PR #8 in https://github.com/a/b/pull/7)\n",
            "- [ ] [#note] Work. (stays open: waiting on #8 in https://github.com/a/b/pull/7)\n",
            "- [x] [#done] Work. (stays open: blocked behind #8 in https://github.com/a/b/pull/7)\n",
            "- [ ] [#linked] Work. (stays open: blocked behind [#8](https://github.com/a/b/pull/8) and `#9` https://github.com/a/b/pull/7)\n",
            "- [ ] [#already] Work. (stays open: blocked behind #b-pr8 (https://github.com/a/b/pull/8), see #8)\n",
            "<!-- /agent:backlog -->\n",
        );
        assert!(plan(content).is_empty(), "{:?}", plan(content));
    }

    #[test]
    fn a_series_inherits_its_qualifier() {
        let content = concat!(
            "## Backlog <!-- agent:backlog -->\n",
            "- [ ] [#gate] Work https://github.com/a/web/pull/1. ",
            "(stays open: blocked behind a/api #221/#222 and #5)\n",
            "<!-- /agent:backlog -->\n",
        );
        let got: Vec<(u64, String, RepoResolution)> = plan(content)
            .into_iter()
            .map(|c| (c.number, c.original, c.resolution))
            .collect();
        let api = RepoResolution::Resolved {
            repo: GithubRepo::new("a", "api"),
            source: RepoSource::Qualifier,
        };
        assert_eq!(
            got,
            vec![
                (221, "a/api #221".to_string(), api.clone()),
                (222, "#222".to_string(), api),
                (
                    5,
                    "#5".to_string(),
                    RepoResolution::Resolved {
                        repo: GithubRepo::new("a", "web"),
                        source: RepoSource::OwnLinks,
                    }
                ),
            ]
        );
    }

    /// An unknown hyphenated name before the number is a repository, never
    /// a reason to borrow the item's other links: `haiven-contracts #223` on
    /// an item that only links haiven-sdk must not become haiven-sdk #223.
    #[test]
    fn an_unknown_repository_name_is_never_replaced_by_the_items_links() {
        let content = concat!(
            "## Backlog <!-- agent:backlog -->\n",
            "- [ ] [#gate] Fix https://github.com/acme/sdk/pull/1. ",
            "(stays open: blocked behind acme-contracts #223 and #5)\n",
            "<!-- /agent:backlog -->\n",
        );
        let got: Vec<RepoResolution> = plan(content).into_iter().map(|c| c.resolution).collect();
        assert_eq!(
            got,
            vec![
                RepoResolution::Resolved {
                    repo: GithubRepo::new("acme", "acme-contracts"),
                    source: RepoSource::Qualifier,
                },
                RepoResolution::Resolved {
                    repo: GithubRepo::new("acme", "sdk"),
                    source: RepoSource::OwnLinks,
                },
            ]
        );
        // With two owners linked, the unknown name has no owner: a question.
        let two_owners = content.replace(
            "https://github.com/acme/sdk/pull/1.",
            "https://github.com/acme/sdk/pull/1 https://github.com/other/sdk/pull/2.",
        );
        let result = reconcile(&two_owners, |_, _| found_pull(true));
        assert!(result.content.is_none(), "{:?}", result.content);
        assert_eq!(result.questions.len(), 2, "{:?}", result.questions);
        assert!(result.questions[0].contains("`acme-contracts #223`"));
        assert!(result.questions[1].contains("acme/sdk or other/sdk"));
    }

    #[test]
    fn link_form_numbers_parse_pull_and_issue_suffixes() {
        assert_eq!(link_form_number("unrealpr7"), Some(7));
        assert_eq!(link_form_number("haiven-sdk-pr385"), Some(385));
        assert_eq!(link_form_number("agent-doc-issue12"), Some(12));
        assert_eq!(link_form_number("preview1"), None);
        assert_eq!(link_form_number("vendorfix"), None);
        assert_eq!(
            link_form_id(
                &GithubRepo::new("o", "Foo.JS"),
                CitationKind::PullRequest,
                3
            ),
            "foo-js-pr3"
        );
    }
}
