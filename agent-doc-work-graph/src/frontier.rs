//! Frontier of the synced work graph (`#agentwork`).
//!
//! Callers hand in open nodes and the edges those nodes already carry
//! (`after=`, blocked-behind, `until=`). This module does not parse a
//! document and does not invent edges. It only classifies which open nodes
//! are the frontier.

use serde::Serialize;

/// One open node and the edges it already declares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkNode {
    pub id: String,
    pub summary: String,
    pub after: Vec<String>,
    pub blocked_by: Vec<String>,
    pub until: Vec<String>,
}

/// One frontier row. `detail` is the edge text (`after #a`, `blocked by #b`,
/// `until time:…`); it is empty when the row is a ready root with no `after=`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorkFrontierEntry {
    pub id: String,
    pub summary: String,
    pub detail: String,
}

/// The frontier, in group order: ready, blocked-behind, until.
///
/// A node still waiting on an open `after=` predecessor is omitted. So is a
/// node that declares none of these edges and that no other node names. The
/// full graph stays with `agent-doc queue tree`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorkFrontier {
    pub ready: Vec<WorkFrontierEntry>,
    pub blocked_behind: Vec<WorkFrontierEntry>,
    pub until: Vec<WorkFrontierEntry>,
}

impl WorkFrontier {
    pub fn is_empty(&self) -> bool {
        self.ready.is_empty() && self.blocked_behind.is_empty() && self.until.is_empty()
    }
}

/// Classify `nodes` into the frontier. `until` outranks blocked-behind, which
/// outranks ready, so a node is in one group. Document order is preserved.
pub fn frontier(nodes: &[WorkNode]) -> WorkFrontier {
    let open: std::collections::HashSet<&str> = nodes.iter().map(|node| node.id.as_str()).collect();
    let mut targeted: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for node in nodes {
        for dep in &node.after {
            targeted.insert(dep.as_str());
        }
    }
    let mut ready = Vec::new();
    let mut blocked_behind = Vec::new();
    let mut until = Vec::new();
    for node in nodes {
        if !node.until.is_empty() {
            until.push(entry(node, format!("until {}", node.until.join(", "))));
            continue;
        }
        if !node.blocked_by.is_empty() {
            let ids = node
                .blocked_by
                .iter()
                .map(|id| format!("#{id}"))
                .collect::<Vec<_>>()
                .join(", ");
            blocked_behind.push(entry(node, format!("blocked by {ids}")));
            continue;
        }
        let waiting = node.after.iter().any(|dep| open.contains(dep.as_str()));
        if waiting {
            continue;
        }
        let in_graph = !node.after.is_empty() || targeted.contains(node.id.as_str());
        if !in_graph {
            continue;
        }
        let detail = if node.after.is_empty() {
            String::new()
        } else {
            let ids = node
                .after
                .iter()
                .map(|id| format!("#{id}"))
                .collect::<Vec<_>>()
                .join(", ");
            format!("after {ids}")
        };
        ready.push(entry(node, detail));
    }
    WorkFrontier {
        ready,
        blocked_behind,
        until,
    }
}

fn entry(node: &WorkNode, detail: String) -> WorkFrontierEntry {
    WorkFrontierEntry {
        id: node.id.clone(),
        summary: node.summary.clone(),
        detail,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: &str, after: &[&str], blocked_by: &[&str], until: &[&str]) -> WorkNode {
        WorkNode {
            id: id.to_string(),
            summary: id.to_string(),
            after: after.iter().map(|dep| (*dep).to_string()).collect(),
            blocked_by: blocked_by.iter().map(|dep| (*dep).to_string()).collect(),
            until: until.iter().map(|dep| (*dep).to_string()).collect(),
        }
    }

    #[test]
    fn ready_is_the_unblocked_graph_edge_not_every_open_row() {
        let nodes = vec![
            node("root", &[], &[], &[]),
            node("next", &["root"], &[], &[]),
            node("plain", &[], &[], &[]),
        ];
        let frontier = frontier(&nodes);
        assert_eq!(frontier.ready.len(), 1);
        assert_eq!(frontier.ready[0].id, "root");
        assert!(frontier.ready[0].detail.is_empty());
        assert!(frontier.blocked_behind.is_empty());
        assert!(frontier.until.is_empty());
    }

    #[test]
    fn a_finished_predecessor_makes_its_successor_ready() {
        let nodes = vec![node("next", &["root"], &[], &[])];
        let frontier = frontier(&nodes);
        assert_eq!(frontier.ready.len(), 1);
        assert_eq!(frontier.ready[0].detail, "after #root");
    }

    #[test]
    fn until_outranks_blocked_behind() {
        let nodes = vec![
            node("hold", &[], &["gate"], &[]),
            node("later", &[], &["gate"], &["time:2099-01-01T00:00:00Z"]),
        ];
        let frontier = frontier(&nodes);
        assert_eq!(
            frontier
                .blocked_behind
                .iter()
                .map(|entry| entry.id.as_str())
                .collect::<Vec<_>>(),
            ["hold"]
        );
        assert_eq!(frontier.blocked_behind[0].detail, "blocked by #gate");
        assert_eq!(frontier.until.len(), 1);
        assert_eq!(frontier.until[0].detail, "until time:2099-01-01T00:00:00Z");
    }
}
