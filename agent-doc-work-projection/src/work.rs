//! `agent:work`: the frontier of the synced work graph (`#agentwork`).
//!
//! The edges stay where they were written (`after=`, `(stays open: blocked
//! behind …)`, `until=`). This module reads them and replaces the projection.
//! It does not schedule work and it does not start a turn.

use std::collections::{BTreeMap, HashSet};

use agent_doc_element::element::{self, WORK_COMPONENT, WORK_SECTION};
use agent_doc_element_backlog::backlog;
use agent_doc_queue::document_queue::{self, QueueEntry};
use agent_doc_queue::until_condition::{self, met_keys};
use agent_doc_work_graph::frontier::{self, WorkFrontier, WorkNode};
use anyhow::{Context, Result};

/// Entries one group shows before `+N more`. The full graph is `agent-doc queue tree`.
pub const FRONTIER_GROUP_LIMIT: usize = 7;

const NOTHING_ON_THE_FRONTIER: &str = "Nothing on the frontier.";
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
    let body = render(&frontier::frontier(&work_nodes(&doc)?));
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
    for component in &components {
        if component.name != element::QUEUE_COMPONENT {
            continue;
        }
        let Ok(entries) = document_queue::parse(component.content(content)) else {
            continue;
        };
        for entry in entries {
            let QueueEntry::Prompt(prompt) = entry else {
                continue;
            };
            if prompt.indent > 0 {
                continue;
            }
            let id = queue_node_id(&prompt.text);
            let until = unmet_until(&id, &prompt.text, &met);
            let after = backlog::item_after_deps(&prompt.text);
            let blocked_by = agent_doc_queue::queue_blocked::stays_open_blocker_ids(&prompt.text);
            if let Some(existing) = nodes.iter_mut().find(|node| node.id == id) {
                // Tracked `until` is assigned below from `pending_conditions`.
                // A queue row must not resurrect a condition the tracked item
                // already released.
                merge_edges(existing, &after, &blocked_by);
                continue;
            }
            if after.is_empty() && blocked_by.is_empty() && until.is_empty() {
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
    for node in nodes.iter_mut().take(tracked) {
        node.until = until_by_id.remove(&node.id).unwrap_or_default();
    }
    Ok(nodes)
}

fn push_node(
    nodes: &mut Vec<WorkNode>,
    seen: &mut HashSet<String>,
    id: String,
    text: &str,
    until: Vec<String>,
) {
    if id.is_empty() || !seen.insert(id.clone()) {
        return;
    }
    nodes.push(WorkNode {
        id,
        summary: summary_line(text),
        after: backlog::item_after_deps(text),
        blocked_by: agent_doc_queue::queue_blocked::stays_open_blocker_ids(text),
        until,
    });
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
