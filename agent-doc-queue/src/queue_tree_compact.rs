//! Condensed queue view (`#queuetreelens`).
//!
//! `agent-doc queue tree FILE` prints one line per row with its full state
//! label and the row's leading text. In a large cross-project document most
//! of that line is boilerplate: follow-up rows open with their origin's id and
//! `follow-up: operator:`, so the content is cut off by `…`, the id shown is
//! the origin's rather than the row's own, and a bare pull-request URL row
//! carries its title only in a `%%` note below it.
//!
//! The condensed form (`queue tree --compact`, or any lens flag) prints one
//! short row per live queue row, grouped, in plain text that reads the same
//! in every harness and in a narrow editor or tmux pane:
//!
//! ```text
//! 6 rows: 2 decide · 1 do · 1 blocked · 1 running · 1 open
//! owner: Y you · H another person · A agent · W worker
//! ▾ Decide (2)
//! 🙋 Y decide whether to keep the old flag       q-0e29d5fdf1c4
//! 🙋 Y choose the release channel                q-5d1c0f2e9a77
//! ```
//!
//! Each row is `<glyph> <owner letter> <short text> <own id>`: the glyph is
//! the queue tree's, the letter names who owes the next step, the text drops
//! the follow-up origin quote, the `operator:` label, `[operator-verify]`,
//! provenance and bold markers, shortens GitHub pull-request and issue URLs
//! to `repo#N`, and gives a bare URL row its `%%` title; the row's own id
//! comes last (`queue edit --row` takes it; an id-less row shows `L<line>`),
//! right-aligned to `--width`.
//!
//! The lens buckets come from the one classifier behind the Loose ends digest
//! ([`crate::loose_ends::node_loose_end`]), so `--state decide` lists exactly
//! the Loose ends **Decide** group.
//!
//! This module is pure: it reads a document string and never writes one.

use std::collections::HashSet;

use unicode_width::UnicodeWidthStr;

use crate::loose_ends::{
    LooseEndGroup, node_loose_end, raw_row, row_handle, split_label, without_handle,
    without_provenance,
};
use crate::queue_tree::{QueueNodeState, QueueTree, QueueTreeNode};

/// Default `--width` of the condensed view.
pub const DEFAULT_WIDTH: usize = 80;

/// The narrowest text column a row keeps, whatever `--width` says.
const MIN_TEXT_WIDTH: usize = 12;

/// Columns the glyph cell takes (every glyph is padded to it).
const GLYPH_COLUMNS: usize = 2;

/// A lens bucket: who owes a live row's next step, or that it is closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Lens {
    /// The operator decides (Loose ends **Decide**).
    Decide,
    /// The operator acts (Loose ends **Do**).
    Do,
    /// Someone other than the operator acts (Loose ends **Waiting on others**).
    Others,
    /// Held behind a blocker (Loose ends **Blocked**).
    Blocked,
    /// A worker attempt is claimed or running (Loose ends **Running**).
    Running,
    /// Every other live row: queued agent work, answered rows, replies.
    Open,
    /// Struck, or resolved without holding work (`#treefinish`).
    Done,
}

impl Lens {
    pub const ALL: [Lens; 7] = [
        Lens::Decide,
        Lens::Do,
        Lens::Others,
        Lens::Blocked,
        Lens::Running,
        Lens::Open,
        Lens::Done,
    ];

    /// The `--state` value.
    pub fn name(self) -> &'static str {
        match self {
            Lens::Decide => "decide",
            Lens::Do => "do",
            Lens::Others => "others",
            Lens::Blocked => "blocked",
            Lens::Running => "running",
            Lens::Open => "open",
            Lens::Done => "done",
        }
    }

    /// The group heading.
    pub fn title(self) -> &'static str {
        match self {
            Lens::Decide => "Decide",
            Lens::Do => "Do",
            Lens::Others => "Waiting on others",
            Lens::Blocked => "Blocked",
            Lens::Running => "Running",
            Lens::Open => "Open",
            Lens::Done => "Done",
        }
    }

    /// The bucket a Loose ends group is.
    pub fn of_group(group: LooseEndGroup) -> Self {
        match group {
            LooseEndGroup::Decide => Lens::Decide,
            LooseEndGroup::Do => Lens::Do,
            LooseEndGroup::WaitingOnOthers => Lens::Others,
            LooseEndGroup::Blocked => Lens::Blocked,
            LooseEndGroup::Running => Lens::Running,
        }
    }

    /// The buckets one `--state` value names. `waiting` is every row waiting
    /// on a person (`decide`, `do`, `others`), `mine` the operator's own
    /// (`decide`, `do`), `live` every bucket but `done`, `all` every bucket.
    pub fn parse(value: &str) -> Option<Vec<Lens>> {
        let value = value.trim().to_ascii_lowercase();
        let lenses = match value.as_str() {
            "waiting" | "waiting-on-you" | "needs-you" => {
                vec![Lens::Decide, Lens::Do, Lens::Others]
            }
            "mine" | "you" => vec![Lens::Decide, Lens::Do],
            "live" => Lens::ALL[..6].to_vec(),
            "all" => Lens::ALL.to_vec(),
            "decision" | "decisions" => vec![Lens::Decide],
            "action" | "actions" => vec![Lens::Do],
            "waiting-on-others" => vec![Lens::Others],
            "closed" => vec![Lens::Done],
            other => vec![Lens::ALL.into_iter().find(|lens| lens.name() == other)?],
        };
        Some(lenses)
    }
}

/// Who owes a row's next step, as the one letter the condensed row shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Owner {
    /// `Y`: the operator.
    You,
    /// `H`: a person other than the operator (`human (<who>):`).
    Human,
    /// `A`: an agent.
    Agent,
    /// `W`: a claimed or running worker.
    Worker,
    /// `-`: nobody; the row is closed.
    Nobody,
}

impl Owner {
    pub fn letter(self) -> char {
        match self {
            Owner::You => 'Y',
            Owner::Human => 'H',
            Owner::Agent => 'A',
            Owner::Worker => 'W',
            Owner::Nobody => '-',
        }
    }
}

/// The legend line naming each owner letter.
pub const OWNER_LEGEND: &str = "owner: Y you · H another person · A agent · W worker";

/// How the condensed view groups its rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GroupBy {
    /// By lens bucket (Decide, Do, Waiting on others, Blocked, Running, Open,
    /// Done), the Loose ends order.
    #[default]
    State,
    /// By queue component, in document order.
    Queue,
    /// By the blocker a `⛔` row names.
    Blocker,
    /// By who owes the next step: you, each named person, agent, worker.
    Person,
}

impl GroupBy {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "state" | "status" | "lens" => Some(GroupBy::State),
            "queue" => Some(GroupBy::Queue),
            "blocker" | "blocked-by" => Some(GroupBy::Blocker),
            "person" | "owner" | "who" => Some(GroupBy::Person),
            _ => None,
        }
    }
}

/// What the condensed view shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactOptions {
    /// Only the operator's own rows (`decide`, `do`), intersected with
    /// `states` when both are given.
    pub mine: bool,
    /// The buckets to show. Empty: every live bucket (all but `done`).
    pub states: Vec<Lens>,
    pub group_by: GroupBy,
    /// At most this many rows per group, then `+N more`.
    pub limit: Option<usize>,
    /// The line width rows are fitted to.
    pub width: usize,
}

impl Default for CompactOptions {
    fn default() -> Self {
        Self {
            mine: false,
            states: Vec::new(),
            group_by: GroupBy::State,
            limit: None,
            width: DEFAULT_WIDTH,
        }
    }
}

impl CompactOptions {
    fn shows(&self, lens: Lens) -> bool {
        let in_states = if self.states.is_empty() {
            lens != Lens::Done
        } else {
            self.states.contains(&lens)
        };
        let mine = !self.mine || matches!(lens, Lens::Decide | Lens::Do);
        in_states && mine
    }
}

/// One condensed row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactRow {
    pub lens: Lens,
    pub owner: Owner,
    /// The queue tree glyph.
    pub glyph: String,
    /// The short text, without the id.
    pub text: String,
    /// The row's own handle: its id (`q-…`, a slug, `prompt-blocker-…`), its
    /// attempt owner label, else `L<line>`.
    pub id: String,
    pub queue: String,
    pub line: usize,
    /// Group key for [`GroupBy::Blocker`].
    pub blocker: String,
    /// Group key for [`GroupBy::Person`].
    pub person: String,
}

/// `https://github.com/<owner>/<repo>/(pull|issues)/<n>` as `repo#n`; any
/// other token unchanged.
fn short_github_ref(token: &str) -> Option<String> {
    let rest = token
        .strip_prefix("https://github.com/")
        .or_else(|| token.strip_prefix("http://github.com/"))?;
    let mut parts = rest.splitn(4, '/');
    let _owner = parts.next().filter(|part| !part.is_empty())?;
    let repo = parts.next().filter(|part| !part.is_empty())?;
    let kind = parts.next()?;
    if !matches!(kind, "pull" | "issues") {
        return None;
    }
    let tail = parts.next()?;
    let digits = tail.chars().take_while(char::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    let (number, after) = tail.split_at(digits);
    // A URL continuation (`/files`, `#issuecomment-…`, `?…`) is dropped up to
    // closing punctuation; anything else (`)`, `,`) stays.
    let after = if after.starts_with(['/', '#', '?']) {
        let end = after.find([')', ']', '>', ',', ';']).unwrap_or(after.len());
        &after[end..]
    } else {
        after
    };
    Some(format!("{repo}#{number}{after}"))
}

/// `text` with every GitHub pull-request or issue URL shortened to `repo#N`
/// (`#queuetreelens`), outside inline code.
pub fn shorten_github_urls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for (index, segment) in text.split('`').enumerate() {
        if index > 0 {
            out.push('`');
        }
        if index % 2 == 1 {
            out.push_str(segment);
            continue;
        }
        let mut first = true;
        for piece in segment.split(' ') {
            if !first {
                out.push(' ');
            }
            first = false;
            // A URL wrapped in `<…>` or `(…)` keeps its wrapper.
            let lead = piece.len() - piece.trim_start_matches(['<', '(']).len();
            match short_github_ref(&piece[lead..]) {
                Some(short) => {
                    out.push_str(&piece[..lead]);
                    out.push_str(short.trim_end_matches('>'));
                }
                None => out.push_str(piece),
            }
        }
    }
    out
}

/// Whether `text` is one bare URL (optionally wrapped in `<…>`).
pub fn is_bare_url(text: &str) -> bool {
    let text = text.trim().trim_start_matches('<').trim_end_matches('>');
    (text.starts_with("https://") || text.starts_with("http://"))
        && !text.contains(char::is_whitespace)
}

/// The title a row's `%%` note gives it: the first single-line `- %% … %%`
/// list comment in the row's subtree, or the first body line of a multiline
/// `- %%` comment (`#prurlcommentnote`).
pub fn note_title(document: &str, node: &QueueTreeNode) -> Option<String> {
    let mut lines = document
        .lines()
        .skip(node.line)
        .take(node.end_line.saturating_sub(node.line));
    while let Some(line) = lines.next() {
        let trimmed = line.trim();
        let Some(item) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
            .or_else(|| trimmed.strip_prefix("+ "))
        else {
            continue;
        };
        let Some(inner) = item.trim().strip_prefix("%%") else {
            continue;
        };
        let inner = inner.trim();
        let title = if inner.is_empty() {
            // Multiline: the first non-empty body line.
            lines
                .by_ref()
                .map(str::trim)
                .take_while(|body| *body != "%%")
                .find(|body| !body.is_empty())
                .map(str::to_string)
        } else {
            Some(inner.trim_end_matches("%%").trim().to_string())
        };
        if let Some(title) = title.filter(|title| !title.is_empty()) {
            return Some(title);
        }
    }
    None
}

/// `text` without the `[#id]` token naming `id` (matched case-insensitively,
/// outside inline code): the condensed row and the Loose ends entry already
/// end with the id.
pub fn without_id_token(text: &str, id: &str) -> String {
    let token = format!("[#{}]", id.to_ascii_lowercase());
    let mut out = String::with_capacity(text.len());
    for (index, segment) in text.split('`').enumerate() {
        if index > 0 {
            out.push('`');
        }
        if index % 2 == 1 {
            out.push_str(segment);
            continue;
        }
        let lower = segment.to_ascii_lowercase();
        let mut from = 0;
        while let Some(at) = lower[from..].find(&token) {
            let at = from + at;
            out.push_str(&segment[from..at]);
            from = at + token.len();
        }
        out.push_str(&segment[from..]);
    }
    let collapsed = out.split_whitespace().collect::<Vec<_>>().join(" ");
    // A removed token may leave a space before trailing punctuation.
    collapsed
        .replace(" )", ")")
        .replace(" ,", ",")
        .replace(" .", ".")
}

/// The glyph already says a row is blocked: `blocked by `[#x]`: reason`
/// reads `by [#x]: reason` and `blocked: reason` reads `reason`. An id in a
/// code span (`` `[#x]` ``) drops its backticks.
fn compact_blocked_text(text: &str) -> String {
    let text = text.replace("`[#", "[#").replace("]`", "]");
    if let Some(rest) = text.strip_prefix("blocked by ") {
        format!("by {rest}")
    } else if let Some(rest) = text.strip_prefix("blocked: ") {
        rest.to_string()
    } else {
        text
    }
}

/// The row text with the owner label settled: `operator:` and `agent:` drop
/// (the owner letter says it), `human (<who>):` reads `<who>:`.
fn without_owner_label(text: &str) -> String {
    let (label, rest) = split_label(text);
    match label {
        Some(label) => {
            let lower = label.to_ascii_lowercase();
            if lower == "operator" || lower == "agent" {
                rest.to_string()
            } else if let Some(open) = label.find('(')
                && let Some(close) = label.rfind(')')
                && open < close
            {
                format!("{}: {rest}", label[open + 1..close].trim())
            } else {
                format!("{label}: {rest}")
            }
        }
        None => rest.to_string(),
    }
}

/// The condensed text of a row: [`crate::response_remaining::short_row_text`]
/// of the work (the follow-up origin quote, `[operator-verify]` and the
/// generated id dropped) for a row that is not a loose end, else the Loose
/// ends text; then bold markers dropped and whitespace collapsed.
fn base_text(node: &QueueTreeNode, handle: &str, loose_end: Option<&str>) -> String {
    let text = match loose_end {
        Some(text) => without_owner_label(text),
        None => {
            let work = without_handle(without_provenance(&node.full_text), handle);
            let short = crate::response_remaining::short_row_text(work, 400);
            without_owner_label(&short)
        }
    };
    without_id_token(&text, handle)
        .replace("**", "")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Every row of `tree` as a condensed row, in document order. A row whose
/// `(bucket, id)` already appeared (a row mirrored in two queues) is listed
/// once, as Loose ends lists it. Group labels (`▾`) are skipped.
pub fn compact_rows(document: &str, tree: &QueueTree) -> Vec<CompactRow> {
    let nodes = &tree.nodes;
    let mut seen: HashSet<(Lens, String)> = HashSet::new();
    let mut rows = Vec::new();
    for (index, node) in nodes.iter().enumerate() {
        if node.state == QueueNodeState::Group {
            continue;
        }
        let raw = raw_row(document, node.line);
        let handle = row_handle(&node.full_text, raw);
        let loose_end = node_loose_end(document, nodes, index);
        let lens = match &loose_end {
            Some(end) => Lens::of_group(end.group),
            None if node.closed || node.resolution.is_some() => Lens::Done,
            None => Lens::Open,
        };
        let waiter = crate::third_party_wait::row_third_party_waiter(&node.full_text);
        let owner = match lens {
            Lens::Decide | Lens::Do => Owner::You,
            Lens::Others => Owner::Human,
            Lens::Running => Owner::Worker,
            Lens::Done => Owner::Nobody,
            Lens::Blocked | Lens::Open if waiter.is_some() => Owner::Human,
            Lens::Blocked | Lens::Open => Owner::Agent,
        };
        let mut text = base_text(
            node,
            &handle,
            loose_end.as_ref().map(|end| end.text.as_str()),
        );
        if (text.is_empty() || is_bare_url(&text))
            && let Some(title) = note_title(document, node)
        {
            text = if text.is_empty() {
                title
            } else {
                format!("{text} {title}")
            };
        }
        let text = compact_blocked_text(&shorten_github_urls(&text));
        // A struck row has no claimable handle; its own id still names it.
        let id = if handle.starts_with("queue-free:") {
            node.id.clone().unwrap_or_else(|| format!("L{}", node.line))
        } else {
            handle
        };
        if lens != Lens::Done && !seen.insert((lens, id.clone())) {
            continue;
        }
        let blocker = if lens == Lens::Blocked {
            match agent_doc_document::queue_projection::agent_unavailable_marker(raw) {
                Some(agent) => format!("agent={agent} unavailable"),
                None => {
                    let ids = agent_doc_document::queue_projection::blocked_marker_ids(raw);
                    if ids.is_empty() {
                        "no blocker id".to_string()
                    } else {
                        ids.iter()
                            .map(|id| format!("[#{id}]"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    }
                }
            }
        } else {
            "not blocked".to_string()
        };
        let person = match owner {
            Owner::You => "you".to_string(),
            Owner::Human => waiter.unwrap_or_else(|| "another person".to_string()),
            Owner::Agent => "agent".to_string(),
            Owner::Worker => "worker".to_string(),
            Owner::Nobody => "nobody (closed)".to_string(),
        };
        rows.push(CompactRow {
            lens,
            owner,
            glyph: node.glyph.clone(),
            text,
            id,
            queue: node.queue.clone(),
            line: node.line,
            blocker,
            person,
        });
    }
    rows
}

/// `text` cut to `columns` display columns, ending in `…` when cut.
pub fn fit(text: &str, columns: usize) -> String {
    if text.width() <= columns {
        return text.to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + w + 1 > columns {
            break;
        }
        out.push(ch);
        used += w;
    }
    let trimmed = out.trim_end().len();
    out.truncate(trimmed);
    out.push('…');
    out
}

/// One condensed line: `<glyph> <letter> <text> <id>`, the id right-aligned
/// to `width` (a row whose id alone overflows `width` keeps
/// [`MIN_TEXT_WIDTH`] text columns and runs past it).
pub fn render_row(row: &CompactRow, width: usize) -> String {
    let glyph_width = row.glyph.width();
    let glyph = format!(
        "{}{}",
        row.glyph,
        " ".repeat(GLYPH_COLUMNS.saturating_sub(glyph_width))
    );
    let fixed = GLYPH_COLUMNS.max(glyph_width) + 3;
    let id_width = row.id.width();
    let text_columns = width
        .saturating_sub(fixed + 1 + id_width)
        .max(MIN_TEXT_WIDTH);
    let text = fit(&row.text, text_columns);
    let pad = text_columns.saturating_sub(text.width());
    format!(
        "{glyph} {} {text}{} {}",
        row.owner.letter(),
        " ".repeat(pad),
        row.id
    )
}

fn group_key(row: &CompactRow, group_by: GroupBy) -> String {
    match group_by {
        GroupBy::State => row.lens.title().to_string(),
        GroupBy::Queue => format!("queue {}", row.queue),
        GroupBy::Blocker => match row.lens {
            Lens::Blocked => format!("blocked by {}", row.blocker),
            _ => "not blocked".to_string(),
        },
        GroupBy::Person => row.person.clone(),
    }
}

/// The rank a group sorts by: bucket order for state; first appearance for
/// queue; blocked groups first for blocker; you, named people, agent, worker
/// for person.
fn group_rank(row: &CompactRow, group_by: GroupBy) -> (usize, String) {
    match group_by {
        GroupBy::State => (row.lens as usize, String::new()),
        GroupBy::Queue => (0, String::new()),
        GroupBy::Blocker => (usize::from(row.lens != Lens::Blocked), row.blocker.clone()),
        GroupBy::Person => (row.owner as usize, row.person.clone()),
    }
}

/// The summary line: shown rows and their buckets
/// (`6 rows: 2 decide · 1 do · 1 blocked`).
fn summary_line(rows: &[&CompactRow]) -> String {
    let noun = if rows.len() == 1 { "row" } else { "rows" };
    let parts = Lens::ALL
        .iter()
        .filter_map(|lens| {
            let count = rows.iter().filter(|row| row.lens == *lens).count();
            (count > 0).then(|| format!("{count} {}", lens.name()))
        })
        .collect::<Vec<_>>();
    if parts.is_empty() {
        format!("{} {noun}", rows.len())
    } else {
        format!("{} {noun}: {}", rows.len(), parts.join(" · "))
    }
}

/// What one line of the condensed view is (`#queueviewpane`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum CompactLineKind {
    /// The first line: shown rows and their buckets.
    Summary,
    /// The owner-letter legend.
    Legend,
    /// A group heading (`▾ Decide (2)`).
    Group,
    /// One queue row.
    Row,
    /// `+N more` under a group cut by `--limit`.
    More,
}

/// One line of the condensed view, with the document line a row jumps to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactLine {
    /// The line as printed, without its line break.
    pub text: String,
    pub kind: CompactLineKind,
    /// 1-based document line of a [`CompactLineKind::Row`].
    pub line: Option<usize>,
    /// The row's own id, for a [`CompactLineKind::Row`].
    pub id: Option<String>,
}

impl CompactLine {
    fn plain(kind: CompactLineKind, text: String) -> Self {
        Self {
            text,
            kind,
            line: None,
            id: None,
        }
    }
}

/// The condensed view of `tree`, line by line (`#queueviewpane`): what
/// [`render_compact`] prints, each line with its kind and, for a row, where it
/// is in the document. A terminal pane and an editor panel show these lines.
pub fn compact_lines(
    document: &str,
    tree: &QueueTree,
    options: &CompactOptions,
) -> Vec<CompactLine> {
    let rows = compact_rows(document, tree);
    let shown = rows
        .iter()
        .filter(|row| options.shows(row.lens))
        .collect::<Vec<_>>();
    let mut out = vec![CompactLine::plain(
        CompactLineKind::Summary,
        summary_line(&shown),
    )];
    if shown.is_empty() {
        return out;
    }
    out.push(CompactLine::plain(
        CompactLineKind::Legend,
        OWNER_LEGEND.to_string(),
    ));
    // Groups in rank order, rows in document order within a group.
    let mut groups: Vec<((usize, String), String, Vec<&CompactRow>)> = Vec::new();
    for row in shown {
        let key = group_key(row, options.group_by);
        match groups.iter_mut().find(|(_, k, _)| *k == key) {
            Some((_, _, members)) => members.push(row),
            None => groups.push((group_rank(row, options.group_by), key, vec![row])),
        }
    }
    groups.sort_by(|a, b| a.0.cmp(&b.0));
    for (_, key, members) in groups {
        out.push(CompactLine::plain(
            CompactLineKind::Group,
            format!("▾ {key} ({})", members.len()),
        ));
        let cap = options.limit.unwrap_or(usize::MAX);
        for row in members.iter().take(cap) {
            out.push(CompactLine {
                text: render_row(row, options.width),
                kind: CompactLineKind::Row,
                line: Some(row.line),
                id: Some(row.id.clone()),
            });
        }
        if members.len() > cap {
            out.push(CompactLine::plain(
                CompactLineKind::More,
                format!("  +{} more", members.len() - cap),
            ));
        }
    }
    out
}

/// Render the condensed view of `tree` (`#queuetreelens`).
pub fn render_compact(document: &str, tree: &QueueTree, options: &CompactOptions) -> String {
    let mut out = String::new();
    for line in compact_lines(document, tree, options) {
        out.push_str(&line.text);
        out.push('\n');
    }
    out
}

#[cfg(test)]
#[path = "queue_tree_compact_tests.rs"]
mod tests;
