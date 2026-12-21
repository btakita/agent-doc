//! Scoped order tree of the synced work graph (`#agentworkscope`).
//!
//! `<!-- agent:work scope=pr,issue -->` draws the waits-on graph of the node
//! kinds it names as a nested list instead of the frontier. Callers hand in
//! every node they read (any kind) and the edges those nodes declare; this
//! module chooses which nodes are drawn, keeps chains connected through the
//! hidden ones, and lays the tree out. It does not parse a document.
//!
//! `subject` (`#subjectgroup` heads) is the one kind drawn by containment
//! rather than by edges: every subject node is drawn, and so is each pull
//! request that sits under it, nested under it.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};

use serde::Serialize;

/// One node kind a `scope=` value names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ScopeKind {
    /// A pull request: a row that stands for one, or one a condition names.
    Pr,
    /// A GitHub issue, the same way.
    Issue,
    /// Every other open item or edge-bearing queue row.
    Task,
    /// An id a blocked-behind clause names, and the work it holds.
    Gate,
    /// A subject head (`#subjectgroup`) and the pull requests under it.
    Subject,
}

impl ScopeKind {
    /// Every kind, in the order a scope lists them.
    pub const ALL: [ScopeKind; 5] = [Self::Pr, Self::Issue, Self::Task, Self::Gate, Self::Subject];

    /// The value as written on the marker.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pr => "pr",
            Self::Issue => "issue",
            Self::Task => "task",
            Self::Gate => "gate",
            Self::Subject => "subject",
        }
    }

    /// The kind one `scope=` value names, case-insensitive.
    pub fn parse(value: &str) -> Option<Self> {
        let value = value.trim().to_ascii_lowercase();
        Self::ALL.into_iter().find(|kind| kind.as_str() == value)
    }
}

/// The values `scope=` accepts, in order (the choice list an editor offers).
pub fn scope_choices() -> Vec<&'static str> {
    ScopeKind::ALL.iter().map(|kind| kind.as_str()).collect()
}

/// A parsed `scope=` value: the known kinds, and every value it could not
/// read, so the projection reports them instead of dropping them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkScope {
    pub kinds: BTreeSet<ScopeKind>,
    /// Unknown values as written (trimmed), in order, without repeats.
    pub unknown: Vec<String>,
    /// The attribute was present but named no value at all (bare `scope`).
    pub empty: bool,
}

impl WorkScope {
    /// Parse `pr,issue`: comma-separated, case-insensitive, combined as a
    /// union. Empty pieces (`pr,,task`) are skipped.
    pub fn parse(value: &str) -> Self {
        let mut scope = Self::default();
        for piece in value.split(',') {
            let piece = piece.trim().trim_matches(|c| c == '"' || c == '\'').trim();
            if piece.is_empty() {
                continue;
            }
            match ScopeKind::parse(piece) {
                Some(kind) => {
                    scope.kinds.insert(kind);
                }
                None => {
                    if !scope.unknown.iter().any(|known| known == piece) {
                        scope.unknown.push(piece.to_string());
                    }
                }
            }
        }
        scope.empty = scope.kinds.is_empty() && scope.unknown.is_empty();
        scope
    }

    pub fn contains(&self, kind: ScopeKind) -> bool {
        self.kinds.contains(&kind)
    }

    /// The report line for unknown or missing values, or `None` when every
    /// value was read.
    pub fn report(&self) -> Option<String> {
        let expected = "expected `pr`, `issue`, `task`, `gate` or `subject`";
        if self.empty {
            return Some(format!("`scope` names no value: {expected}."));
        }
        if self.unknown.is_empty() {
            return None;
        }
        let values = self
            .unknown
            .iter()
            .map(|value| format!("`{value}`"))
            .collect::<Vec<_>>()
            .join(", ");
        let noun = if self.unknown.len() == 1 {
            "value"
        } else {
            "values"
        };
        Some(format!("Unknown `scope=` {noun} {values}: {expected}."))
    }
}

/// How a node waits on another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EdgeKind {
    /// `after=#id`, the predecessor still open, or `after=<pull URL>` /
    /// `after=<issue URL>` not yet merged or closed.
    After,
    /// `(stays open: blocked behind #id)`.
    Blocked,
    /// An unmet `until=` condition.
    Until,
}

/// One waits-on edge a node declares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopedEdge {
    pub kind: EdgeKind,
    /// The key of the node waited on, or `None` when the edge has no node
    /// (`until=time:…`, `ci:green`, …).
    pub target: Option<String>,
    /// The detail text when the target is not drawn: `after #t`,
    /// `blocked by #g`, `until time:…`.
    pub text: String,
}

/// One node of the graph, of any kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopedNode {
    /// Unique key: the normalized tracked id, or `pr:<owner>/<repo>#<n>` /
    /// `issue:<owner>/<repo>#<n>` for a pull request or issue no row stands for.
    pub key: String,
    /// The line's leading label: `[#id]` or `[owner/repo#N](url)`.
    pub label: String,
    /// How a detail names this node: `#id` or `owner/repo#N`.
    pub reference: String,
    pub summary: String,
    pub kinds: BTreeSet<ScopeKind>,
    /// Edges in declaration order. A satisfied `after=` is not an edge here.
    pub edges: Vec<ScopedEdge>,
    /// The node declared an edge that is already satisfied (a finished
    /// `after=` predecessor), which keeps it in the graph like the frontier.
    pub declared_satisfied_edge: bool,
    /// The key of the subject node this node sits under (`#subjectgroup`),
    /// or `None`. Containment, not a waits-on edge: it is never a detail.
    pub subject: Option<String>,
    /// Details the node carries itself, printed before its edge details
    /// (a subject's [`live_asks_note`]).
    pub notes: Vec<String>,
}

/// A subject's live-ask count as a detail: `1 live ask`, `3 live asks`.
pub fn live_asks_note(count: usize) -> String {
    let noun = if count == 1 { "ask" } else { "asks" };
    format!("{count} live {noun}")
}

/// One line of the tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorkTreeRow {
    pub depth: usize,
    pub label: String,
    pub summary: String,
    /// Details joined by `; `, empty when there are none.
    pub detail: String,
}

/// Lay out the order tree of the nodes `scope` draws.
///
/// The connected-chain rule: a drawn node's parents are the drawn nodes it
/// reaches through its edges while every node in between is hidden. Roots
/// wait on no drawn node; a node nests under its first parent and names the
/// rest with `↑ also after`. Every drawn node is printed once.
pub fn order_tree(nodes: &[ScopedNode], scope: &WorkScope) -> Vec<WorkTreeRow> {
    let index: HashMap<&str, usize> = nodes
        .iter()
        .enumerate()
        .map(|(at, node)| (node.key.as_str(), at))
        .collect();
    let targets = |node: &ScopedNode| -> Vec<usize> {
        node.edges
            .iter()
            .filter_map(|edge| edge.target.as_deref())
            .filter_map(|key| index.get(key).copied())
            .collect()
    };
    let mut waited_on = vec![false; nodes.len()];
    for node in nodes {
        for target in targets(node) {
            waited_on[target] = true;
        }
    }
    // `gate` also draws everything a gate holds: every node that reaches a
    // gate through its edges.
    let holds_gate = if scope.contains(ScopeKind::Gate) {
        reaches_gate(nodes, &targets)
    } else {
        vec![false; nodes.len()]
    };
    let mut drawn: Vec<bool> = nodes
        .iter()
        .enumerate()
        .map(|(at, node)| {
            let in_scope = node.kinds.iter().any(|kind| scope.contains(*kind)) || holds_gate[at];
            let in_graph = !node.edges.is_empty() || node.declared_satisfied_edge || waited_on[at];
            in_scope && in_graph
        })
        .collect();
    // `subject` draws every subject node, edges or not, and every pull
    // request under one.
    let subject_of: Vec<Option<usize>> = nodes
        .iter()
        .map(|node| {
            node.subject
                .as_deref()
                .and_then(|key| index.get(key).copied())
                .filter(|subject| nodes[*subject].kinds.contains(&ScopeKind::Subject))
        })
        .collect();
    if scope.contains(ScopeKind::Subject) {
        for (at, node) in nodes.iter().enumerate() {
            if node.kinds.contains(&ScopeKind::Subject)
                || (subject_of[at].is_some() && node.kinds.contains(&ScopeKind::Pr))
            {
                drawn[at] = true;
            }
        }
    }

    let mut parents: Vec<Vec<usize>> = vec![Vec::new(); nodes.len()];
    for (at, node) in nodes.iter().enumerate() {
        if !drawn[at] {
            continue;
        }
        // A node under a drawn subject nests under it first; the drawn
        // nodes it waits on follow as `↑ also after`.
        if let Some(subject) = subject_of[at].filter(|subject| drawn[*subject]) {
            parents[at].push(subject);
        }
        let mut seen: HashSet<usize> = HashSet::from([at]);
        let mut queue: VecDeque<usize> = targets(node).into_iter().collect();
        while let Some(next) = queue.pop_front() {
            if !seen.insert(next) {
                continue;
            }
            if drawn[next] {
                if !parents[at].contains(&next) {
                    parents[at].push(next);
                }
                continue;
            }
            queue.extend(targets(&nodes[next]));
        }
    }

    let mut children: Vec<Vec<usize>> = vec![Vec::new(); nodes.len()];
    for (at, node_parents) in parents.iter().enumerate() {
        if let Some(parent) = node_parents.first() {
            children[*parent].push(at);
        }
    }

    let mut layout = Layout {
        nodes,
        index: &index,
        drawn: &drawn,
        parents: &parents,
        children: &children,
        printed: vec![false; nodes.len()],
        rows: Vec::new(),
    };
    for (at, is_drawn) in drawn.iter().enumerate() {
        if *is_drawn && parents[at].is_empty() {
            layout.emit(at, false);
        }
    }
    for (at, is_drawn) in drawn.iter().enumerate() {
        if *is_drawn && !layout.printed[at] {
            layout.emit(at, true);
        }
    }
    layout.rows
}

fn reaches_gate(nodes: &[ScopedNode], targets: &dyn Fn(&ScopedNode) -> Vec<usize>) -> Vec<bool> {
    let mut holds: Vec<bool> = nodes
        .iter()
        .map(|node| node.kinds.contains(&ScopeKind::Gate))
        .collect();
    // Fixed point over the waits-on edges; bounded by the node count.
    loop {
        let mut changed = false;
        for (at, node) in nodes.iter().enumerate() {
            if !holds[at] && targets(node).into_iter().any(|target| holds[target]) {
                holds[at] = true;
                changed = true;
            }
        }
        if !changed {
            return holds;
        }
    }
}

struct Layout<'a> {
    nodes: &'a [ScopedNode],
    index: &'a HashMap<&'a str, usize>,
    drawn: &'a [bool],
    parents: &'a [Vec<usize>],
    children: &'a [Vec<usize>],
    printed: Vec<bool>,
    rows: Vec<WorkTreeRow>,
}

impl Layout<'_> {
    /// Print `root` and the subtree of nodes whose first parent it is,
    /// depth-first in document order. `cycle` marks a root no real root
    /// reaches.
    fn emit(&mut self, root: usize, cycle: bool) {
        let mut stack: Vec<(usize, usize, bool)> = vec![(root, 0, cycle)];
        while let Some((at, depth, cycle)) = stack.pop() {
            if self.printed[at] {
                continue;
            }
            self.printed[at] = true;
            let node = &self.nodes[at];
            let mut parts: Vec<String> = Vec::new();
            for note in &node.notes {
                if !parts.contains(note) {
                    parts.push(note.clone());
                }
            }
            for edge in &node.edges {
                let target_drawn = edge
                    .target
                    .as_deref()
                    .and_then(|key| self.index.get(key))
                    .is_some_and(|target| self.drawn[*target]);
                if !target_drawn && !parts.contains(&edge.text) {
                    parts.push(edge.text.clone());
                }
            }
            if self.parents[at].len() > 1 {
                let others = self.parents[at][1..]
                    .iter()
                    .map(|other| self.nodes[*other].reference.clone())
                    .collect::<Vec<_>>()
                    .join(", ");
                parts.push(format!("↑ also after {others}"));
            }
            if cycle {
                parts.push("↻ cycle".to_string());
            }
            self.rows.push(WorkTreeRow {
                depth,
                label: node.label.clone(),
                summary: node.summary.clone(),
                detail: parts.join("; "),
            });
            for child in self.children[at].iter().rev() {
                if !self.printed[*child] {
                    stack.push((*child, depth + 1, false));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(kinds: &[ScopeKind]) -> BTreeSet<ScopeKind> {
        kinds.iter().copied().collect()
    }

    fn node(key: &str, kind: &[ScopeKind], edges: &[(EdgeKind, &str)]) -> ScopedNode {
        ScopedNode {
            key: key.to_string(),
            label: format!("[#{key}]"),
            reference: format!("#{key}"),
            summary: String::new(),
            kinds: kinds(kind),
            edges: edges
                .iter()
                .map(|(kind, target)| ScopedEdge {
                    kind: *kind,
                    target: Some((*target).to_string()),
                    text: match kind {
                        EdgeKind::After => format!("after #{target}"),
                        EdgeKind::Blocked => format!("blocked by #{target}"),
                        EdgeKind::Until => format!("until {target}"),
                    },
                })
                .collect(),
            declared_satisfied_edge: false,
            subject: None,
            notes: Vec::new(),
        }
    }

    fn lines(rows: &[WorkTreeRow]) -> Vec<String> {
        rows.iter()
            .map(|row| {
                let mut line = format!("{}{}", "  ".repeat(row.depth), row.label);
                if !row.detail.is_empty() {
                    line.push_str(" — ");
                    line.push_str(&row.detail);
                }
                line
            })
            .collect()
    }

    use EdgeKind::{After, Blocked, Until};
    use ScopeKind::{Gate, Issue, Pr, Subject, Task};

    #[test]
    fn parse_reads_comma_values_case_insensitively_and_reports_unknowns() {
        let scope = WorkScope::parse(" PR, issue,,pr ,bogus,Bogus,bogus");
        assert_eq!(scope.kinds, kinds(&[Pr, Issue]));
        assert_eq!(scope.unknown, ["bogus", "Bogus"]);
        assert!(!scope.empty);
        assert_eq!(
            scope.report().unwrap(),
            "Unknown `scope=` values `bogus`, `Bogus`: expected `pr`, `issue`, `task`, `gate` or `subject`."
        );
        let scope = WorkScope::parse("task,gate");
        assert_eq!(scope.kinds, kinds(&[Task, Gate]));
        assert!(scope.report().is_none());
        let bare = WorkScope::parse("");
        assert!(bare.empty);
        assert_eq!(
            bare.report().unwrap(),
            "`scope` names no value: expected `pr`, `issue`, `task`, `gate` or `subject`."
        );
        assert_eq!(scope_choices(), ["pr", "issue", "task", "gate", "subject"]);
        assert_eq!(WorkScope::parse("Subject,pr").kinds, kinds(&[Pr, Subject]));
    }

    #[test]
    fn a_hidden_task_between_two_pull_requests_keeps_the_chain_connected() {
        let nodes = vec![
            node("api", &[Pr], &[]),
            node("bridge", &[Task], &[(Until, "api")]),
            node("sdk", &[Pr], &[(After, "bridge")]),
        ];
        let rows = order_tree(&nodes, &WorkScope::parse("pr"));
        assert_eq!(lines(&rows), ["[#api]", "  [#sdk] — after #bridge"]);
    }

    #[test]
    fn a_node_with_two_parents_is_printed_once_with_a_back_reference() {
        let nodes = vec![
            node("api", &[Pr], &[]),
            node("contracts", &[Pr], &[]),
            node("sdk", &[Pr], &[(Until, "api"), (Until, "contracts")]),
        ];
        let rows = order_tree(&nodes, &WorkScope::parse("pr"));
        assert_eq!(
            lines(&rows),
            [
                "[#api]",
                "  [#sdk] — ↑ also after #contracts",
                "[#contracts]"
            ]
        );
    }

    #[test]
    fn gate_scope_roots_the_gate_and_draws_everything_it_holds() {
        let nodes = vec![
            node("gate", &[Task, Gate], &[]),
            node("held", &[Task], &[(Blocked, "gate")]),
            node("after-held", &[Task], &[(After, "held")]),
            node("free", &[Task], &[(After, "other")]),
            node("other", &[Task], &[]),
        ];
        let rows = order_tree(&nodes, &WorkScope::parse("gate"));
        assert_eq!(lines(&rows), ["[#gate]", "  [#held]", "    [#after-held]"]);
        let rows = order_tree(&nodes, &WorkScope::parse("task"));
        assert_eq!(
            lines(&rows),
            [
                "[#gate]",
                "  [#held]",
                "    [#after-held]",
                "[#other]",
                "  [#free]"
            ]
        );
    }

    #[test]
    fn comma_scopes_union_their_kinds() {
        let nodes = vec![
            node("pr1", &[Pr], &[]),
            node("is1", &[Issue], &[(Until, "pr1")]),
            node("t1", &[Task], &[(Until, "is1")]),
        ];
        assert_eq!(
            lines(&order_tree(&nodes, &WorkScope::parse("pr"))),
            ["[#pr1]"],
            "a pull request something waits on is in the graph"
        );
        assert_eq!(
            lines(&order_tree(&nodes, &WorkScope::parse("pr,issue"))),
            ["[#pr1]", "  [#is1]"]
        );
        assert_eq!(
            lines(&order_tree(&nodes, &WorkScope::parse("issue,task"))),
            ["[#is1] — until pr1", "  [#t1]"]
        );
    }

    #[test]
    fn isolated_nodes_are_omitted_and_cycles_still_print_once() {
        let nodes = vec![
            node("lonely", &[Task], &[]),
            node("a", &[Task], &[(After, "b")]),
            node("b", &[Task], &[(After, "a")]),
        ];
        assert_eq!(
            lines(&order_tree(&nodes, &WorkScope::parse("task"))),
            ["[#a] — ↻ cycle", "  [#b]"]
        );
    }

    fn subject_node(key: &str, asks: usize) -> ScopedNode {
        let mut subject = node(key, &[ScopeKind::Subject], &[]);
        if asks > 0 {
            subject.notes.push(live_asks_note(asks));
        }
        subject
    }

    fn under(mut node: ScopedNode, subject: &str) -> ScopedNode {
        node.subject = Some(subject.to_string());
        node
    }

    #[test]
    fn subject_scope_draws_every_subject_with_its_pull_request_children() {
        let nodes = vec![
            subject_node("auth", 2),
            under(node("api", &[Pr], &[]), "auth"),
            under(node("sdk", &[Pr], &[(Until, "api")]), "auth"),
            under(node("note", &[Task], &[]), "auth"),
            subject_node("quiet", 0),
            node("loose", &[Pr], &[(Until, "api")]),
        ];
        assert_eq!(
            lines(&order_tree(&nodes, &WorkScope::parse("subject"))),
            [
                "[#auth] — 2 live asks",
                "  [#api]",
                "  [#sdk] — ↑ also after #api",
                "[#quiet]",
            ],
            "a subject is drawn with no edge; its pull requests nest under it, a task under it does not"
        );
        assert_eq!(
            lines(&order_tree(&nodes, &WorkScope::parse("pr,subject"))),
            [
                "[#auth] — 2 live asks",
                "  [#api]",
                "    [#loose]",
                "  [#sdk] — ↑ also after #api",
                "[#quiet]",
            ],
            "scopes union: a pull request outside every subject still nests by its edges"
        );
        assert_eq!(
            lines(&order_tree(&nodes, &WorkScope::parse("pr"))),
            ["[#api]", "  [#sdk]", "  [#loose]"],
            "without `subject` the subjects are hidden and the tree is the merge order"
        );
    }

    #[test]
    fn live_asks_note_counts_in_words() {
        assert_eq!(live_asks_note(1), "1 live ask");
        assert_eq!(live_asks_note(3), "3 live asks");
    }

    #[test]
    fn an_edge_with_no_node_is_a_detail() {
        let mut later = node("later", &[Task], &[]);
        later.edges.push(ScopedEdge {
            kind: Until,
            target: None,
            text: "until time:2099-01-01T00:00:00Z".to_string(),
        });
        let rows = order_tree(&[later], &WorkScope::parse("task"));
        assert_eq!(lines(&rows), ["[#later] — until time:2099-01-01T00:00:00Z"]);
    }
}
