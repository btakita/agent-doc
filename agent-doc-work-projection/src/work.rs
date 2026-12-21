//! `agent:work`: the frontier of the synced work graph (`#agentwork`).
//!
//! The edges stay where they were written (`after=`, `(stays open: blocked
//! behind …)`, `until=`). This module reads them and replaces the projection.
//! It does not schedule work and it does not start a turn.

use std::collections::{BTreeMap, HashSet};

use agent_doc_element::element::{self, WORK_COMPONENT, WORK_SECTION};
use agent_doc_element_backlog::backlog;
use agent_doc_queue::document_queue::{self, QueueEntry};
use agent_doc_queue::followup_group::{self, SubjectTree};
use agent_doc_queue::until_condition::{self, met_keys};
use agent_doc_queue::until_condition::{ClauseForm, UntilCondition, UntilGithubRef};
use agent_doc_work_graph::frontier::{self, WorkFrontier, WorkNode};
use agent_doc_work_graph::scope::{
    EdgeKind, ScopeKind, ScopedEdge, ScopedNode, WorkScope, WorkTreeRow, live_asks_note, order_tree,
};
use anyhow::{Context, Result};

/// Entries one group shows before `+N more`. The full graph is `agent-doc queue tree`.
pub const FRONTIER_GROUP_LIMIT: usize = 7;

/// `#agentworkscope`: the marker attribute that turns the frontier into the
/// order tree of the node kinds it names.
pub const SCOPE_ATTR: &str = "scope";

const NOTHING_ON_THE_FRONTIER: &str = "Nothing on the frontier.";
const NOTHING_IN_THIS_SCOPE: &str = "Nothing in this scope.";
const FULL_GRAPH: &str = "See `agent-doc queue tree` for the full graph.";

/// Re-render `agent:work` from the live edges.
///
/// When the section is missing it is inserted at its canonical slot, immediately
/// after `agent:status` (before `agent:worktrees`, and before `agent:loose-ends`,
/// which stays above `agent:active`). A document with neither `agent:status` nor
/// `agent:work` is left unchanged. `None` means the document already holds this
/// render. A duplicated section is left unchanged.
pub fn reconcile(content: &str) -> Result<Option<String>> {
    let components = element::parse(content).context("agent:work: parse components")?;
    let present = components
        .iter()
        .filter(|component| component.name == WORK_COMPONENT)
        .count();
    if present > 1 {
        return Ok(None);
    }
    let has_status = components
        .iter()
        .any(|component| component.name == "status");
    if present == 0 && !has_status {
        return Ok(None);
    }
    let doc = if present == 1 {
        content.to_string()
    } else {
        ensure_section(content, &components)?
    };
    let components = element::parse(&doc).context("agent:work: parse components")?;
    let Some(component) = components
        .iter()
        .find(|component| component.name == WORK_COMPONENT)
    else {
        anyhow::bail!("agent:work section disappeared after insertion");
    };
    let body = match component.attrs.get(SCOPE_ATTR) {
        None => render(&frontier::frontier(&work_nodes(&doc)?)),
        Some(value) => {
            let scope = WorkScope::parse(value);
            render_scoped(&scope, &order_tree(&scoped_nodes(&doc)?, &scope))
        }
    };
    let existing = component.content(&doc);
    if existing == body {
        return Ok(None);
    }
    Ok(Some(component.replace_content(&doc, &body)))
}

fn ensure_section(doc: &str, components: &[element::Component]) -> Result<String> {
    let offset =
        element::canonical_managed_component_insertion_offset(doc, components, WORK_COMPONENT);
    let (before, after) = doc.split_at(offset);
    let mut out = String::with_capacity(doc.len() + WORK_SECTION.len() + 2);
    out.push_str(before);
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(WORK_SECTION);
    if !after.is_empty() && !after.starts_with('\n') {
        out.push('\n');
    }
    out.push_str(after);
    Ok(out)
}

fn work_nodes(content: &str) -> Result<Vec<WorkNode>> {
    Ok(collect_nodes(content, false)?
        .into_iter()
        .map(|collected| collected.node)
        .collect())
}

/// One open node and the first line of the text it was read from.
struct Collected {
    node: WorkNode,
    line: String,
    /// Keys of the conditions the node's text writes as an `after=`
    /// reference (`after=<pull URL>`), met or not (`#untilcondition`). The
    /// scoped tree draws those as `after` edges rather than `until` ones.
    after_refs: Vec<String>,
    /// Set on a subject head (`#subjectgroup`): the node is that subject,
    /// keyed `subject:<queue>:<slug>`, not work.
    subject_head: Option<SubjectHead>,
    /// The key of the subject head this pull-request row sits directly under.
    under_subject: Option<String>,
}

/// What the scoped tree shows of a subject head (`#agentworkscope`).
struct SubjectHead {
    slug: String,
    title: String,
    live_asks: usize,
}

/// The open nodes and their edges. `with_subject_rows` also keeps a top-level
/// queue row that declares no edge but stands for one pull request or issue,
/// so a condition naming that pull request can point at the row, and reads
/// subject heads (`#subjectgroup`) with the pull-request rows directly under
/// them (`#agentworkscope`); the unscoped frontier never sees those rows.
fn collect_nodes(content: &str, with_subject_rows: bool) -> Result<Vec<Collected>> {
    let components = element::parse(content).context("agent:work: parse components")?;
    let mut nodes = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for component in &components {
        if !(element::is_backlog_component(&component.name)
            || element::is_review_component(&component.name))
        {
            continue;
        }
        let (_, items, _) = backlog::parse_items(component.content(content));
        for item in items {
            if item.is_done() || item.id.is_empty() {
                continue;
            }
            let id = backlog::normalize_pending_id(&item.id);
            let text = if item.continuation.is_empty() {
                item.text
            } else {
                format!("{}\n{}", item.text, item.continuation)
            };
            push_node(&mut nodes, &mut seen, id, &text, Vec::new());
        }
    }
    let todos = agent_doc_element::todo::OwnedTodoIndex::from_components(content, &components);
    for id in todos.open_ids() {
        let Some(item) = todos.owning(id) else {
            continue;
        };
        push_node(
            &mut nodes,
            &mut seen,
            item.id.clone(),
            &item.text,
            Vec::new(),
        );
    }
    let tracked = nodes.len();
    let met = met_keys(content);
    for (queue_at, component) in components.iter().enumerate() {
        if component.name != element::QUEUE_COMPONENT {
            continue;
        }
        let body = component.content(content);
        let Ok(entries) = document_queue::parse(body) else {
            continue;
        };
        let mut trees: Vec<SubjectTree> = if with_subject_rows {
            followup_group::subject_trees(body)
        } else {
            Vec::new()
        };
        for entry in entries {
            let QueueEntry::Prompt(prompt) = entry else {
                continue;
            };
            if prompt.indent > 0 {
                continue;
            }
            if let Some(tree) = followup_group::subject_slug(&prompt.text).and_then(|slug| {
                let at = trees.iter().position(|tree| tree.slug == slug)?;
                Some(trees.remove(at))
            }) {
                push_subject_tree(&mut nodes, &mut seen, &met, queue_at, tree);
                continue;
            }
            let id = queue_node_id(&prompt.text);
            let until = unmet_until(&id, &prompt.text, &met);
            let after = backlog::item_after_deps(&prompt.text);
            let blocked_by = agent_doc_queue::queue_blocked::stays_open_blocker_ids(&prompt.text);
            if let Some(existing) = nodes.iter_mut().find(|collected| collected.node.id == id) {
                // Tracked `until` is assigned below from `pending_conditions`.
                // A queue row must not resurrect a condition the tracked item
                // already released.
                merge_edges(&mut existing.node, &after, &blocked_by);
                for key in after_refs(&prompt.text) {
                    if !existing.after_refs.contains(&key) {
                        existing.after_refs.push(key);
                    }
                }
                continue;
            }
            if after.is_empty()
                && blocked_by.is_empty()
                && until.is_empty()
                && !(with_subject_rows && subject(&prompt.text, &[]).is_some())
            {
                continue;
            }
            push_node(&mut nodes, &mut seen, id, &prompt.text, until);
        }
    }
    let mut until_by_id: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for pending in until_condition::pending_conditions(content) {
        until_by_id
            .entry(pending.item)
            .or_default()
            .push(pending.clause.raw);
    }
    for collected in nodes.iter_mut().take(tracked) {
        collected.node.until = until_by_id.remove(&collected.node.id).unwrap_or_default();
    }
    Ok(nodes)
}

/// A subject head and the pull-request rows directly under it
/// (`#agentworkscope`). Its other rows are not nodes here; their asks are
/// the head's count.
fn push_subject_tree(
    nodes: &mut Vec<Collected>,
    seen: &mut HashSet<String>,
    met: &std::collections::BTreeSet<(String, String)>,
    queue_at: usize,
    tree: SubjectTree,
) {
    let key = format!("subject:{queue_at}:{}", tree.slug);
    if !seen.insert(key.clone()) {
        return;
    }
    nodes.push(Collected {
        node: WorkNode {
            id: key.clone(),
            summary: tree.title.clone(),
            after: Vec::new(),
            blocked_by: Vec::new(),
            until: Vec::new(),
        },
        line: String::new(),
        after_refs: Vec::new(),
        subject_head: Some(SubjectHead {
            slug: tree.slug,
            title: tree.title,
            live_asks: tree.live_asks,
        }),
        under_subject: None,
    });
    for child in tree.children {
        if !matches!(subject(&child, &[]), Some(Subject::Pr(_))) {
            continue;
        }
        let id = queue_node_id(&child);
        if let Some(existing) = nodes.iter_mut().find(|collected| collected.node.id == id) {
            let after = backlog::item_after_deps(&child);
            let blocked_by = agent_doc_queue::queue_blocked::stays_open_blocker_ids(&child);
            merge_edges(&mut existing.node, &after, &blocked_by);
            existing.under_subject.get_or_insert_with(|| key.clone());
            continue;
        }
        let until = unmet_until(&id, &child, met);
        push_node(nodes, seen, id, &child, until);
        if let Some(last) = nodes.last_mut() {
            last.under_subject = Some(key.clone());
        }
    }
}

fn push_node(
    nodes: &mut Vec<Collected>,
    seen: &mut HashSet<String>,
    id: String,
    text: &str,
    until: Vec<String>,
) {
    if id.is_empty() || !seen.insert(id.clone()) {
        return;
    }
    nodes.push(Collected {
        node: WorkNode {
            id,
            summary: summary_line(text),
            after: backlog::item_after_deps(text),
            blocked_by: agent_doc_queue::queue_blocked::stays_open_blocker_ids(text),
            until,
        },
        line: text.lines().next().unwrap_or("").to_string(),
        after_refs: after_refs(text),
        subject_head: None,
        under_subject: None,
    });
}

/// Keys of the conditions `text` writes as `after=` references.
fn after_refs(text: &str) -> Vec<String> {
    until_condition::item_until_clauses(text)
        .into_iter()
        .filter(|clause| clause.form == ClauseForm::After)
        .map(|clause| clause.key())
        .collect()
}

fn merge_edges(node: &mut WorkNode, after: &[String], blocked_by: &[String]) {
    for id in after {
        if !node.after.contains(id) {
            node.after.push(id.clone());
        }
    }
    for id in blocked_by {
        if !node.blocked_by.contains(id) {
            node.blocked_by.push(id.clone());
        }
    }
}

fn queue_node_id(text: &str) -> String {
    match agent_doc_element_queue::QueueItemIdentity::from_prompt(text) {
        agent_doc_element_queue::QueueItemIdentity::Id(id) => backlog::normalize_pending_id(&id),
        agent_doc_element_queue::QueueItemIdentity::FreeText(text) => {
            format!("queue-free:{}", agent_doc_hash::short_content_hash(&text))
        }
    }
}

fn unmet_until(
    id: &str,
    text: &str,
    met: &std::collections::BTreeSet<(String, String)>,
) -> Vec<String> {
    until_condition::item_until_clauses(text)
        .into_iter()
        .filter(|clause| !met.contains(&(id.to_string(), clause.key())))
        .map(|clause| clause.raw)
        .collect()
}

/// What a row or item stands for (`#agentworkscope`).
#[derive(Debug, Clone, PartialEq, Eq)]
enum Subject {
    Pr(UntilGithubRef),
    Issue(UntilGithubRef),
}

impl Subject {
    fn key(&self) -> String {
        match self {
            Self::Pr(pr) => format!("pr:{}", github_reference(pr)),
            Self::Issue(issue) => format!("issue:{}", github_reference(issue)),
        }
    }
}

fn github_reference(github: &UntilGithubRef) -> String {
    format!("{}/{}#{}", github.owner, github.repo, github.number)
}

fn github_link(subject: &Subject) -> String {
    match subject {
        Subject::Pr(pr) => format!(
            "[{}](https://github.com/{}/{}/pull/{})",
            github_reference(pr),
            pr.owner,
            pr.repo,
            pr.number
        ),
        Subject::Issue(issue) => format!(
            "[{}](https://github.com/{}/{}/issues/{})",
            github_reference(issue),
            issue.owner,
            issue.repo,
            issue.number
        ),
    }
}

fn condition_subject(raw: &str) -> Option<Subject> {
    match until_condition::parse_condition(raw).ok()? {
        UntilCondition::PrMerged(pr) => Some(Subject::Pr(pr)),
        UntilCondition::IssueClosed(issue) => Some(Subject::Issue(issue)),
        _ => None,
    }
}

/// The one pull request or issue `line` stands for: exactly one GitHub pull
/// request URL and no issue URL (or the reverse), not counting a URL inside
/// the line's own `until=` tokens or stays-open clauses, nor one of the
/// `conditions` the node waits on.
fn subject(line: &str, conditions: &[Subject]) -> Option<Subject> {
    let line = line.lines().next().unwrap_or("");
    if !line.contains("github.com/") {
        return None;
    }
    let mut skip = until_condition::item_until_spans(line);
    skip.extend(agent_doc_queue::queue_blocked::stays_open_clause_body_ranges(line));
    let mut pulls: Vec<UntilGithubRef> = Vec::new();
    let mut issues: Vec<UntilGithubRef> = Vec::new();
    let mut from = 0;
    while let Some(rel) = line[from..].find("github.com/") {
        let at = from + rel;
        from = at + "github.com/".len();
        if skip.iter().any(|range| range.contains(&at)) {
            continue;
        }
        let token: String = line[at..]
            .chars()
            .take_while(|c| !c.is_whitespace() && !matches!(c, ')' | ']' | '>' | '`' | ':' | ','))
            .collect();
        let found = if let Some(pr) = until_condition::parse_github_url(&token, "pull") {
            Subject::Pr(pr)
        } else if let Some(issue) = until_condition::parse_github_url(&token, "issues") {
            Subject::Issue(issue)
        } else {
            continue;
        };
        if conditions.contains(&found) {
            continue;
        }
        match found {
            Subject::Pr(pr) if !pulls.contains(&pr) => pulls.push(pr),
            Subject::Issue(issue) if !issues.contains(&issue) => issues.push(issue),
            _ => {}
        }
    }
    match (pulls.len(), issues.len()) {
        (1, 0) => pulls.pop().map(Subject::Pr),
        (0, 1) => issues.pop().map(Subject::Issue),
        _ => None,
    }
}

/// Every node the scoped tree may draw (`#agentworkscope`): the open nodes
/// the frontier reads, the queue rows that stand for a pull request or issue,
/// and one node per pull request, issue or gate an edge names that no open
/// node stands for. The tree, not this list, decides what is drawn.
fn scoped_nodes(content: &str) -> Result<Vec<ScopedNode>> {
    let collected = collect_nodes(content, true)?;
    let open: HashSet<&str> = collected
        .iter()
        .map(|collected| collected.node.id.as_str())
        .collect();
    let subjects: Vec<Option<Subject>> = collected
        .iter()
        .map(|collected| {
            let conditions: Vec<Subject> = collected
                .node
                .until
                .iter()
                .filter_map(|raw| condition_subject(raw))
                .collect();
            subject(&collected.line, &conditions)
        })
        .collect();
    let mut by_subject: BTreeMap<String, String> = BTreeMap::new();
    for (collected, subject) in collected.iter().zip(&subjects) {
        if let Some(subject) = subject {
            by_subject
                .entry(subject.key())
                .or_insert_with(|| collected.node.id.clone());
        }
    }
    let gates: HashSet<&str> = collected
        .iter()
        .flat_map(|collected| collected.node.blocked_by.iter().map(String::as_str))
        .collect();
    let mut nodes: Vec<ScopedNode> = Vec::new();
    let mut external: Vec<ScopedNode> = Vec::new();
    let mut external_keys: HashSet<String> = HashSet::new();
    for (collected, subject) in collected.iter().zip(&subjects) {
        let node = &collected.node;
        if let Some(head) = &collected.subject_head {
            nodes.push(ScopedNode {
                key: node.id.clone(),
                label: format!("[#{}]", head.slug),
                reference: format!("#{}", head.slug),
                summary: head.title.clone(),
                kinds: [ScopeKind::Subject].into_iter().collect(),
                edges: Vec::new(),
                declared_satisfied_edge: false,
                subject: None,
                notes: (head.live_asks > 0)
                    .then(|| live_asks_note(head.live_asks))
                    .into_iter()
                    .collect(),
            });
            continue;
        }
        let mut kinds = std::collections::BTreeSet::new();
        kinds.insert(match subject {
            Some(Subject::Pr(_)) => ScopeKind::Pr,
            Some(Subject::Issue(_)) => ScopeKind::Issue,
            None => ScopeKind::Task,
        });
        if gates.contains(node.id.as_str()) {
            kinds.insert(ScopeKind::Gate);
        }
        let mut edges = Vec::new();
        // A met `after=<pull URL>` is a satisfied `after` edge, like a
        // finished `after=#id` predecessor.
        let mut declared_satisfied_edge = collected
            .after_refs
            .iter()
            .any(|key| !node.until.contains(key));
        for dep in &node.after {
            if open.contains(dep.as_str()) {
                edges.push(ScopedEdge {
                    kind: EdgeKind::After,
                    target: Some(dep.clone()),
                    text: format!("after #{dep}"),
                });
            } else {
                declared_satisfied_edge = true;
            }
        }
        for gate in &node.blocked_by {
            if !open.contains(gate.as_str()) && external_keys.insert(gate.clone()) {
                external.push(ScopedNode {
                    key: gate.clone(),
                    label: format!("[#{gate}]"),
                    reference: format!("#{gate}"),
                    summary: String::new(),
                    kinds: [ScopeKind::Gate].into_iter().collect(),
                    edges: Vec::new(),
                    declared_satisfied_edge: false,
                    subject: None,
                    notes: Vec::new(),
                });
            }
            edges.push(ScopedEdge {
                kind: EdgeKind::Blocked,
                target: Some(gate.clone()),
                text: format!("blocked by #{gate}"),
            });
        }
        for raw in &node.until {
            let target = condition_subject(raw).map(|subject| {
                let key = subject.key();
                if let Some(row) = by_subject.get(&key) {
                    return row.clone();
                }
                if external_keys.insert(key.clone()) {
                    let kind = match subject {
                        Subject::Pr(_) => ScopeKind::Pr,
                        Subject::Issue(_) => ScopeKind::Issue,
                    };
                    external.push(ScopedNode {
                        key: key.clone(),
                        label: github_link(&subject),
                        reference: match &subject {
                            Subject::Pr(github) | Subject::Issue(github) => {
                                github_reference(github)
                            }
                        },
                        summary: String::new(),
                        kinds: [kind].into_iter().collect(),
                        edges: Vec::new(),
                        declared_satisfied_edge: false,
                        subject: None,
                        notes: Vec::new(),
                    });
                }
                key
            });
            // `after=<pull URL>` is an order edge on that pull request, not
            // a wait on an event, so it reads `after owner/repo#N`.
            let edge = if collected.after_refs.contains(raw) {
                let reference = condition_subject(raw).map_or_else(
                    || {
                        raw.trim_start_matches(until_condition::AFTER_ATTR)
                            .to_string()
                    },
                    |subject| match subject {
                        Subject::Pr(github) | Subject::Issue(github) => github_reference(&github),
                    },
                );
                ScopedEdge {
                    kind: EdgeKind::After,
                    target,
                    text: format!("after {reference}"),
                }
            } else {
                ScopedEdge {
                    kind: EdgeKind::Until,
                    target,
                    text: format!("until {raw}"),
                }
            };
            edges.push(edge);
        }
        // A free-text row has no id to show; the pull request or issue it
        // stands for names it instead.
        let (label, reference) = match subject {
            Some(subject) if node.id.starts_with("queue-free:") => (
                github_link(subject),
                match subject {
                    Subject::Pr(github) | Subject::Issue(github) => github_reference(github),
                },
            ),
            _ => (format!("[#{}]", node.id), format!("#{}", node.id)),
        };
        nodes.push(ScopedNode {
            key: node.id.clone(),
            label,
            reference,
            summary: node.summary.clone(),
            kinds,
            edges,
            declared_satisfied_edge,
            subject: collected.under_subject.clone(),
            notes: Vec::new(),
        });
    }
    nodes.extend(external);
    Ok(nodes)
}

/// The scoped body (`#agentworkscope`), including its trailing newline.
pub fn render_scoped(scope: &WorkScope, rows: &[WorkTreeRow]) -> String {
    let mut out = String::new();
    if let Some(report) = scope.report() {
        out.push_str(&report);
        out.push_str("\n\n");
    }
    if !scope.kinds.is_empty() {
        let kinds = scope
            .kinds
            .iter()
            .map(|kind| format!("`{}`", kind.as_str()))
            .collect::<Vec<_>>()
            .join(", ");
        out.push_str(&format!("Scope: {kinds}.\n\n"));
        if rows.is_empty() {
            out.push_str(NOTHING_IN_THIS_SCOPE);
            out.push('\n');
        }
        for row in rows {
            out.push_str(&"  ".repeat(row.depth));
            out.push_str("- ");
            out.push_str(&row.label);
            if !row.summary.is_empty() {
                out.push(' ');
                out.push_str(&row.summary);
            }
            if !row.detail.is_empty() {
                out.push_str(" — ");
                out.push_str(&row.detail);
            }
            out.push('\n');
        }
        out.push('\n');
    }
    out.push_str(FULL_GRAPH);
    out.push('\n');
    out
}

fn summary_line(text: &str) -> String {
    let mut line = text.lines().next().unwrap_or("").trim().to_string();
    while let Some(start) = line.find("[#") {
        let Some(end) = line[start..].find(']') else {
            break;
        };
        line.replace_range(start..start + end + 1, "");
    }
    let line = line.trim();
    let line = line
        .strip_prefix("- ")
        .or_else(|| line.strip_prefix("* "))
        .unwrap_or(line)
        .trim();
    let line = ["[ ]", "[x]", "[/]", "[X]"]
        .iter()
        .find_map(|prefix| line.strip_prefix(prefix))
        .unwrap_or(line)
        .trim();
    let mut short = String::new();
    for (index, ch) in line.chars().enumerate() {
        if index == 100 {
            short.push('…');
            break;
        }
        short.push(ch);
    }
    short
}

/// The projection body, including its trailing newline.
pub fn render(frontier: &WorkFrontier) -> String {
    let mut out = String::new();
    if frontier.is_empty() {
        out.push_str(NOTHING_ON_THE_FRONTIER);
        out.push_str("\n\n");
    } else {
        render_group(&mut out, "Ready", &frontier.ready);
        render_group(&mut out, "Blocked behind", &frontier.blocked_behind);
        render_group(&mut out, "Until", &frontier.until);
        out.push('\n');
    }
    out.push_str(FULL_GRAPH);
    out.push('\n');
    out
}

fn render_group(
    out: &mut String,
    title: &str,
    entries: &[agent_doc_work_graph::frontier::WorkFrontierEntry],
) {
    if entries.is_empty() {
        return;
    }
    out.push_str(&format!("- **{title}** ({})\n", entries.len()));
    let hidden = entries.len().saturating_sub(FRONTIER_GROUP_LIMIT);
    for entry in entries.iter().take(FRONTIER_GROUP_LIMIT) {
        out.push_str("  - [#");
        out.push_str(&entry.id);
        out.push(']');
        if !entry.summary.is_empty() {
            out.push(' ');
            out.push_str(&entry.summary);
        }
        if !entry.detail.is_empty() {
            out.push_str(" — ");
            out.push_str(&entry.detail);
        }
        out.push('\n');
    }
    if hidden > 0 {
        out.push_str(&format!("  - +{hidden} more\n"));
    }
}
