//! The condensed queue view as data (`#queueviewpane`).
//!
//! `agent-doc queue view FILE` (a terminal pane) and the editor panels
//! (`agent_doc_queue_view_json`) show the condensed view of
//! [`crate::queue_tree_compact`]: the same rows, grouping and summary that
//! `agent-doc queue tree --compact` prints. This module adds what a view
//! needs on top of that text: each rendered line with its kind and, for a
//! row, the document line it jumps to; the lens options as they arrive from a
//! command line or an editor; and the choice lists an editor's lens controls
//! show, so no editor words a lens itself.
//!
//! The view is flat by design: a row nested under another row (a `🙋`
//! follow-up under its pull-request head) is its own line in the group its
//! state puts it in, and jumps to its own document line.
//!
//! This module is pure: it reads a document string and never writes one.

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};

use crate::queue_tree::{QueueTreeOptions, queue_tree};
use crate::queue_tree_compact::{
    CompactLine, CompactLineKind, CompactOptions, DEFAULT_WIDTH, GroupBy, Lens, compact_lines,
};

/// The lens as a command line or an editor panel states it. Every field is
/// optional; an absent one keeps the condensed view's default.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LensRequest {
    /// Only rows waiting on the operator.
    pub mine: bool,
    /// `--state` values: bucket names and the `waiting`, `mine`, `live` and
    /// `all` sets. Empty: every live bucket.
    pub states: Vec<String>,
    /// `--group-by` value.
    pub group_by: Option<String>,
    /// Rows per group. `0` or absent: every row.
    pub limit: Option<usize>,
    /// Columns each row is fitted to.
    pub width: Option<usize>,
}

impl LensRequest {
    /// Parse the JSON options an editor sends. An empty string is the default
    /// lens.
    pub fn from_json(options: &str) -> Result<Self> {
        if options.trim().is_empty() {
            return Ok(Self::default());
        }
        serde_json::from_str(options)
            .map_err(|error| anyhow!("invalid queue view options: {error}"))
    }

    /// The condensed-view options this request names, at `default_width`
    /// columns when it names no width.
    pub fn compact_options(&self, default_width: usize) -> Result<CompactOptions> {
        let mut options = CompactOptions {
            mine: self.mine,
            limit: self.limit.filter(|limit| *limit > 0),
            width: self.width.unwrap_or(default_width),
            ..CompactOptions::default()
        };
        if let Some(key) = self.group_by.as_deref() {
            options.group_by = GroupBy::parse(key).ok_or_else(|| {
                anyhow!("unknown --group-by {key}: expected state, queue, blocker or person")
            })?;
        }
        for value in &self.states {
            let lenses = Lens::parse(value).ok_or_else(|| {
                anyhow!(
                    "unknown --state {value}: expected decide, do, others, blocked, running, open, done, waiting, mine, live or all"
                )
            })?;
            for lens in lenses {
                if !options.states.contains(&lens) {
                    options.states.push(lens);
                }
            }
        }
        Ok(options)
    }
}

/// One rendered line of the view.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QueueViewLine {
    /// The line as the terminal prints it, fitted to the width.
    pub text: String,
    /// `summary`, `legend`, `group`, `row` or `more`.
    pub kind: CompactLineKind,
    /// 1-based document line of a `row`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    /// The row's own id, as the line ends with it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
}

impl From<CompactLine> for QueueViewLine {
    fn from(line: CompactLine) -> Self {
        Self {
            text: line.text,
            kind: line.kind,
            line: line.line,
            id: line.id,
        }
    }
}

/// One entry of an editor's lens control.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LensChoice {
    /// The option value ([`LensRequest`] field value).
    pub value: String,
    /// What the control shows.
    pub label: String,
}

fn choice(value: &str, label: &str) -> LensChoice {
    LensChoice {
        value: value.to_string(),
        label: label.to_string(),
    }
}

/// The state control: the default (every live row) first, then the sets, then
/// each bucket.
pub fn state_choices() -> Vec<LensChoice> {
    let mut choices = vec![
        choice("live", "Live rows"),
        choice("waiting", "Waiting on a person"),
    ];
    choices.extend(
        Lens::ALL
            .iter()
            .map(|lens| choice(lens.name(), lens.title())),
    );
    choices.push(choice("all", "All rows"));
    choices
}

/// The group-by control, the default first.
pub fn group_by_choices() -> Vec<LensChoice> {
    vec![
        choice("state", "By state"),
        choice("queue", "By queue"),
        choice("blocker", "By blocker"),
        choice("person", "By person"),
    ]
}

/// The rows-per-group control, the default (every row) first.
pub fn limit_choices() -> Vec<LensChoice> {
    let mut choices = vec![choice("0", "All rows")];
    choices.extend(
        [3, 5, 10, 20]
            .iter()
            .map(|limit| choice(&limit.to_string(), &format!("{limit} per group"))),
    );
    choices
}

/// The condensed view of one document for one lens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QueueView {
    /// The lines joined: exactly what `agent-doc queue view FILE --once` and
    /// `agent-doc queue tree FILE --compact` print for the same lens.
    pub text: String,
    pub lines: Vec<QueueViewLine>,
    pub states: Vec<LensChoice>,
    pub group_bys: Vec<LensChoice>,
    pub limits: Vec<LensChoice>,
}

/// Build the view of `document`. Fails when its components do not parse.
pub fn queue_view(document: &str, options: &CompactOptions) -> Result<QueueView> {
    let tree = queue_tree(document, &QueueTreeOptions::default())?;
    let lines = compact_lines(document, &tree, options)
        .into_iter()
        .map(QueueViewLine::from)
        .collect::<Vec<_>>();
    let mut text = String::new();
    for line in &lines {
        text.push_str(&line.text);
        text.push('\n');
    }
    Ok(QueueView {
        text,
        lines,
        states: state_choices(),
        group_bys: group_by_choices(),
        limits: limit_choices(),
    })
}

/// The view's text for `document` at `width` columns: what a terminal pane
/// shows.
pub fn render(document: &str, request: &LensRequest, width: usize) -> Result<String> {
    Ok(queue_view(document, &request.compact_options(width)?)?.text)
}

/// [`queue_view`] for the JSON options an editor sends, as JSON.
pub fn queue_view_json(document: &str, options: &str) -> Result<String> {
    let request = LensRequest::from_json(options)?;
    let view = queue_view(document, &request.compact_options(DEFAULT_WIDTH)?)?;
    Ok(serde_json::to_string(&view)?)
}

#[cfg(test)]
fn view_lines_for_test(document: &str, request: &LensRequest) -> Vec<QueueViewLine> {
    queue_view(document, &request.compact_options(DEFAULT_WIDTH).unwrap())
        .unwrap()
        .lines
}

#[cfg(test)]
#[path = "queue_view_tests.rs"]
mod tests;
