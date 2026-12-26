//! Queue marker legend: the one definition of what every visible queue prefix
//! means (`#queuemarkerlegend`).
//!
//! `agent-doc queue --help`, the per-document legend line in `agent:status`,
//! and the book's marker table are all rendered from [`ALL_QUEUE_MARKERS`] and
//! [`QUEUE_MARKER_ANNOTATIONS`]. `QueueMarker::label` and
//! `QueueMarker::meaning` match exhaustively on [`QueueLifecycleMarker`], so a
//! new lifecycle state does not compile until it is documented. The tests pin
//! that every `[queue_icons]` palette field has an entry here.

use crate::{QueueIconSet, QueueLifecycleMarker};

/// Stable book anchor for the legend. Other pages and the onboarding guide
/// link to `docs/guide/queue-markers.md#queue-markers`.
pub const QUEUE_MARKER_LEGEND_ANCHOR: &str = "queue-markers";

/// Public URL of the legend page, linked from the per-document legend line.
pub const QUEUE_MARKER_LEGEND_URL: &str =
    "https://github.com/btakita/agent-doc/blob/main/docs/guide/queue-markers.md#queue-markers";

/// Leading text of the per-document legend line. A status line is the
/// binary-owned legend only when it starts with this prefix and links
/// [`QUEUE_MARKER_LEGEND_URL`], so operator prose that merely mentions queue
/// markers is never mistaken for it.
pub const QUEUE_MARKER_LEGEND_LINE_PREFIX: &str = "Queue markers:";

/// Terminal presentation shown after every live row in a prompt tree has
/// closed. Unlike lifecycle markers, strikethrough is operator-deletable
/// history rather than live queue work.
pub const QUEUE_TERMINAL_LEGEND_ENTRY: &str = "~~done~~ safe to delete";
pub const QUEUE_TERMINAL_TOKEN: &str = "~~row~~";
pub const QUEUE_TERMINAL_MEANING: &str = "Integrated, terminal queue history. A prompt tree is safe to delete only when every row in it is struck; any live row, especially `☑️`, must remain.";

/// Trailing glyph that identifies a row agent-doc generated inside a
/// Waiting-on-you packet (`**Next:**`, `**Response:**`, `**Question:**`,
/// offered choices, ...) (`#barereplymarker`). It is the row's only ownership
/// mark: older documents also carried a hidden `<!-- agent-doc:reply -->`
/// comment, which the next refresh drops. The glyph counts only as the last
/// token of a row in the rendered packet position, so an operator line that
/// merely contains it stays operator text. Nothing is written after it
/// (`#responserowclaim`).
pub const AGENT_DOC_REPLY_GLYPH: &str = "▫️";
/// Legend entry for [`AGENT_DOC_REPLY_GLYPH`].
pub const QUEUE_REPLY_LEGEND_ENTRY: &str = "▫️ generated row";
pub const QUEUE_REPLY_MEANING: &str = "Ends a row agent-doc generated under a Waiting-on-you item (`**Next:**`, `**Response:**`, `**Question:**`, an offered choice, ...). It is rewritten every closeout and is never your answer or queue work: reply on your own line under the item, without the glyph.";

/// `#treetopglyph`: the glyph agent-doc paints on the top-most row of a
/// queue subtree that may be deleted whole: every row in it is struck and none
/// still holds work (an open response, an open Todo, a waiting packet).
/// Deleting that row and everything indented under it loses nothing.
pub const TREE_DELETE_GLYPH: &str = "🗑\u{fe0f}";
/// [`TREE_DELETE_GLYPH`] without its emoji variation selector, as an editor
/// may save it. Accepted on parse; never rendered.
pub const TREE_DELETE_GLYPH_BARE: &str = "🗑";
/// `#treetopglyph`: the glyph agent-doc paints on the top-level row of a tree
/// that must be kept (it still holds work) while some subtree under it is
/// already marked [`TREE_DELETE_GLYPH`]: keep this row, cut at the 🗑️ rows.
/// It is not `📌`, which is the operator's priority pin.
pub const TREE_KEEP_GLYPH: &str = "🔒";
/// Legend entries for the two tree glyphs.
pub const TREE_DELETE_LEGEND_ENTRY: &str = "🗑\u{fe0f} delete this subtree";
pub const TREE_KEEP_LEGEND_ENTRY: &str = "🔒 keep (cut at 🗑\u{fe0f})";
pub const TREE_DELETE_MEANING: &str = "On the top-most row of a subtree that is safe to delete whole: every row in it is struck and none holds work (no open response, Todo, or waiting packet). Delete that row and everything indented under it. In a struck row it sits just inside the strike (`~~🗑️ …~~`). A live row whose own response says the tree is safe to delete carries it after the lifecycle marker (`🙋 🗑️ …`). A finished subtree under that row does not by itself keep `🔒`: the delete guidance is the trigger, and a lock stays only while open work remains. A pull-request heading with a direct `%% merged %%` status carries it when no work remains on or beneath that heading, including in a keep queue. Re-derived every sync; never part of the row's work text.";
pub const TREE_KEEP_MEANING: &str = "On a top-level row whose tree still holds work but already has a 🗑️ subtree under it: keep this row and cut only at the 🗑️ rows. It follows the row's lifecycle marker (`🙋 🔒 …`), or sits just inside the strike of a struck row. Not the `📌` priority pin. Open work is what justifies the lock; a heading whose guidance says the tree is safe to delete, with nothing open, shows 🗑️ instead. A kept operator gate or verification follow-up whose rows are all finished shows a `**Next:**` row under it: who acts and how the row closes. A third-party wait whose rows are all finished is struck and marked 🗑️, and one agent follow-up asks whether the queue tree is complete. A merged pull-request heading with no work remaining on or beneath it carries 🗑️. Re-derived every sync; never part of the row's work text.";

/// `#queuefail`: the last-resort terminal state. `agent-doc queue fail`
/// strikes a row it could not resolve and writes this glyph just inside the
/// strike (`~~❌ …~~`), with a Response naming the reason and the resolutions
/// it tried. A struck row is never drained, dispatched, requeued, or owed at
/// closeout; the glyph keeps it distinct from `✅` completion.
pub const FAILED_ROW_GLYPH: &str = "❌";
/// Legend entry for [`FAILED_ROW_GLYPH`].
pub const FAILED_ROW_LEGEND_ENTRY: &str = "❌ failed (terminal)";
pub const FAILED_ROW_MEANING: &str = "Last resort after the agent tried to resolve the row and could not (`agent-doc queue fail`). It sits just inside the strike (`~~❌ …~~`) and the row's Response names the reason and each resolution it tried. Terminal: never re-dispatched or requeued, and nothing is owed on it at closeout or Stop. Not `✅` completion. It needs no operator action; to run it again, remove the strike and the ❌.";

/// Every visible prefix the binary paints on (or accepts from) a queue row.
///
/// Lifecycle markers are mutually exclusive: a row shows exactly one. The
/// `lost_reported` lifecycle composes both facts into one typed prefix.
/// `OperatorAction` composes with a lifecycle marker (`🙋🚧`). The two pins
/// are operator- or agent-authored priority, not lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum QueueMarker {
    Lifecycle(QueueLifecycleMarker),
    OperatorAction,
    Prioritized,
    AgentPrioritized,
}

/// Legend order. Matches [`QueueIconSet::entries`] one-to-one.
pub const ALL_QUEUE_MARKERS: [QueueMarker; 17] = [
    QueueMarker::Lifecycle(QueueLifecycleMarker::Seen),
    QueueMarker::Lifecycle(QueueLifecycleMarker::Pending),
    QueueMarker::Lifecycle(QueueLifecycleMarker::Blocked),
    QueueMarker::Lifecycle(QueueLifecycleMarker::Claimed),
    QueueMarker::Lifecycle(QueueLifecycleMarker::Running),
    QueueMarker::Lifecycle(QueueLifecycleMarker::Reported),
    QueueMarker::Lifecycle(QueueLifecycleMarker::Lost),
    QueueMarker::Lifecycle(QueueLifecycleMarker::LostClaimed),
    QueueMarker::Lifecycle(QueueLifecycleMarker::LostRunning),
    QueueMarker::Lifecycle(QueueLifecycleMarker::LostReported),
    QueueMarker::Lifecycle(QueueLifecycleMarker::Reconciling),
    QueueMarker::Lifecycle(QueueLifecycleMarker::Unknown),
    QueueMarker::Lifecycle(QueueLifecycleMarker::Skipped),
    QueueMarker::Lifecycle(QueueLifecycleMarker::AwaitingOperator),
    QueueMarker::OperatorAction,
    QueueMarker::Prioritized,
    QueueMarker::AgentPrioritized,
];

impl QueueMarker {
    /// The `[queue_icons]` key that overrides this prefix.
    pub const fn config_key(self) -> &'static str {
        match self {
            Self::Lifecycle(state) => match state {
                QueueLifecycleMarker::Seen => "seen",
                QueueLifecycleMarker::Pending => "pending",
                QueueLifecycleMarker::Blocked => "blocked",
                QueueLifecycleMarker::Claimed => "claimed",
                QueueLifecycleMarker::Running => "running",
                QueueLifecycleMarker::Reported => "reported",
                QueueLifecycleMarker::Lost => "lost",
                QueueLifecycleMarker::LostClaimed => "lost_claimed",
                QueueLifecycleMarker::LostRunning => "lost_running",
                QueueLifecycleMarker::LostReported => "lost_reported",
                QueueLifecycleMarker::Reconciling => "reconciling",
                QueueLifecycleMarker::Unknown => "unknown",
                QueueLifecycleMarker::Skipped => "skipped",
                QueueLifecycleMarker::AwaitingOperator => "awaiting_operator",
            },
            Self::OperatorAction => "operator_action",
            Self::Prioritized => "prioritized",
            Self::AgentPrioritized => "agent_prioritized",
        }
    }

    /// This marker's prefix in `icons`.
    pub fn prefix_in(self, icons: &QueueIconSet) -> &str {
        icons
            .entries()
            .into_iter()
            .find(|(key, _)| *key == self.config_key())
            .map(|(_, value)| value)
            .expect("every queue marker has a palette entry")
    }

    /// Short label used in the one-line document legend.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Lifecycle(state) => match state {
                QueueLifecycleMarker::Seen => "seen",
                QueueLifecycleMarker::Pending => "pending",
                QueueLifecycleMarker::Blocked => "blocked",
                QueueLifecycleMarker::Claimed => "claimed",
                QueueLifecycleMarker::Running => "running",
                QueueLifecycleMarker::Reported => "keep: worker done",
                QueueLifecycleMarker::Lost => "lost",
                QueueLifecycleMarker::LostClaimed => "lost + claimed",
                QueueLifecycleMarker::LostRunning => "lost + running",
                QueueLifecycleMarker::LostReported => "lost + worker done",
                QueueLifecycleMarker::Reconciling => "needs reconcile",
                QueueLifecycleMarker::Unknown => "unknown",
                QueueLifecycleMarker::Skipped => "skipped",
                QueueLifecycleMarker::AwaitingOperator => "awaiting operator",
            },
            Self::OperatorAction => "operator action",
            Self::Prioritized => "pinned",
            Self::AgentPrioritized => "agent pin",
        }
    }

    /// One-sentence meaning used by `--help` and the book table.
    pub const fn meaning(self) -> &'static str {
        match self {
            Self::Lifecycle(state) => match state {
                QueueLifecycleMarker::Seen => {
                    "Agent-doc has seen this prompt and has not yet emitted it in the prepare step. The prefix is the seen glyph `👀`. Prepare replaces it with pending when it emits the prompt."
                }
                QueueLifecycleMarker::Pending => {
                    "Live row with no claim, worker report, or completion evidence; ready to run."
                }
                QueueLifecycleMarker::Blocked => {
                    "Its tracked item still waits on open work: a `(stays open: blocked behind #a, #b)` clause or an `after=#id` edge names an item still open in backlog, todo or review, or a stays-open blocker clause names only ids this document never tracked (an external blocker). `⟦blocked by a, b⟧` lists those ids. The row is held out of drain and subagent dispatch and returns to pending once every tracked blocker closes, the external clause changes, or the decision graph settles that external id (its linked pull request or issue is closed, or a decision names the id). A typed `until=<kind>:<args>` condition (`time:`, `pr:merged`, `issue:closed`, `issue:comment-after`, `ci:green`, `release:asset`) lists `until-<kind>` and returns to pending once the controller observes it true and records the observation as an `agent-doc:until-met` marker. `⟦agent=<name> unavailable⟧` instead says the row's stage harness (`agent=`) is unknown, not supported for a stage yet, or not installed: every claim would be refused, so the row is parked out of dispatch and returns to pending once the harness is available or `agent=` changes."
                }
                QueueLifecycleMarker::Claimed => {
                    "Reserved for a worker by `queue claim`; no spawned worker is bound yet."
                }
                QueueLifecycleMarker::Running => {
                    "A spawned worker is bound to this exact claim by `queue start` and is still running. A worker that already ended is not this marker."
                }
                QueueLifecycleMarker::Reported => {
                    "Keep this live row: the worker is done, not a live subagent. The harness recorded its hand-back, or `queue report-complete` already accepted it. When the hand-back is recorded but unreported, the coordinator owes `queue report-complete` for this generation, then integration, verification, and closeout. Do not delete it yet."
                }
                QueueLifecycleMarker::Lost => {
                    "The claim expired or was abandoned; retry only when durable evidence proves this exact attempt never started, otherwise reconcile it."
                }
                QueueLifecycleMarker::LostClaimed => {
                    "The attempt was lost while reserved for dispatch; the claimed state remains visible until durable evidence proves whether it started."
                }
                QueueLifecycleMarker::LostRunning => {
                    "The attempt was lost after a worker was bound. Continue that same task automatically, including while a turn is in progress; if continue fails, retry it."
                }
                QueueLifecycleMarker::LostReported => {
                    "Urgent nonterminal debt: the attempt was lost and the worker is done. Either exact completion evidence was recovered, or the ended worker left a hand-back that is not reported yet. Run `queue report-complete` for that hand-back when it is still unreported, then integrate and close the row in this turn; never silently delete or retry finished work. Keep it open with explicit missing-response or integration debt when blocked."
                }
                QueueLifecycleMarker::Reconciling => {
                    "A binary completion cell whose recorded item is this row's own work is in the document, but no current claim or report receipt owns it. A longer line that only shares the tracked id is not this row. The row is held out of dispatch until the coordinator closes it (striking retires the cell) or reconciles it."
                }
                QueueLifecycleMarker::Unknown => {
                    "Durable queue state is unreadable or contradicts the row (for example a struck row with a live claim); diagnose it, do not redispatch."
                }
                QueueLifecycleMarker::Skipped => {
                    "It was dispatched and came back unconsumed; the queue advanced past it to the next runnable head."
                }
                QueueLifecycleMarker::AwaitingOperator => {
                    "Agent work is finished and no worker holds it; it waits on an operator verdict (`[operator-verify]`, a gated review, or an item that is itself an open operator request)."
                }
            },
            Self::OperatorAction => {
                "A blocking operator request is open for this row. It combines with a lifecycle marker (`🙋🚧`) and links the request packet by its `[#request-id]`."
            }
            Self::Prioritized => {
                "Operator priority pin (`**pin**` and `:pushpin:` are also accepted); the row keeps its position at the top tier."
            }
            Self::AgentPrioritized => {
                "Agent priority pin (`*pin*` and `:round_pushpin:` are also accepted); it sorts above unpinned rows, never above operator pins."
            }
        }
    }
}

/// A non-prefix token the binary writes into queue rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueueMarkerAnnotation {
    pub token: &'static str,
    pub meaning: &'static str,
}

/// Annotations and legacy spellings that appear on queue rows. Like the
/// prefixes, every one is stripped before queue work identity is computed.
pub const QUEUE_MARKER_ANNOTATIONS: [QueueMarkerAnnotation; 16] = [
    QueueMarkerAnnotation {
        token: QUEUE_TERMINAL_TOKEN,
        meaning: QUEUE_TERMINAL_MEANING,
    },
    QueueMarkerAnnotation {
        token: FAILED_ROW_GLYPH,
        meaning: FAILED_ROW_MEANING,
    },
    QueueMarkerAnnotation {
        token: TREE_DELETE_GLYPH,
        meaning: TREE_DELETE_MEANING,
    },
    QueueMarkerAnnotation {
        token: TREE_KEEP_GLYPH,
        meaning: TREE_KEEP_MEANING,
    },
    QueueMarkerAnnotation {
        token: AGENT_DOC_REPLY_GLYPH,
        meaning: QUEUE_REPLY_MEANING,
    },
    QueueMarkerAnnotation {
        token: "[#<owner>#<N>]",
        meaning: "Owner and claim generation of the current attempt or report receipt, for example `[#subagent:fix#2]`. Metadata, not work identity.",
    },
    QueueMarkerAnnotation {
        token: "⟦blocked by <id>, <id>⟧",
        meaning: "Follows the blocked marker and names the open items the row waits on (ids without `#`). Metadata, not work identity.",
    },
    QueueMarkerAnnotation {
        token: "⟦agent=<name> unavailable⟧",
        meaning: "Follows the blocked marker when the row's stage harness is refused (unknown, not supported for a stage yet, or not installed). The row is parked out of dispatch until the harness is available. Metadata, not work identity.",
    },
    QueueMarkerAnnotation {
        token: "⟦effect:N⟧",
        meaning: "Numbers live rows that have identical text, so each one is its own claimable effect.",
    },
    QueueMarkerAnnotation {
        token: "⟦addressed-at:YYYY-MM-DDTHH:MM:SS.mmmZ⟧",
        meaning: "Durable UTC time when a closeout struck the row. Editors derive `①`/`②`/`③` and graded highlights for the newest three addressed rows; visiting a row clears only its transient highlight.",
    },
    QueueMarkerAnnotation {
        token: "⟦<state> you: N · agent: N · done: N⟧",
        meaning: "On a Waiting-on-you item: its state and roll-up, recomputed every closeout from its packet and attempts. `<state>` is a live attempt's own marker (`🚧`, `🟡`, `⚠️`, `🔄`, `☑️`, ...), `🙋` while the operator owes an answer (shown once, by the head's `🙋` operator-action gate, so the token keeps only the counts: `⟦you: N · agent: N · done: N⟧`), `📥` once the answer waits for an attempt, or `✅` when every row under the item is closed and only its Todo is open. `you` counts open operator asks, `agent` live attempts plus an answer waiting to be picked up, and `done` struck rows. Metadata, not work identity.",
    },
    QueueMarkerAnnotation {
        token: "**Next:** <owner> — <action> (evidence: …)",
        meaning: "First child of a Waiting-on-you item: the single remaining action, whose it is (`you` or `agent`), and the packet row or attempt it was derived from. An open ask to you is named first, with the options offered for it, even while attempts are live; agent-owned work with no recorded activity for over a day ends with `⏰ stale`. When no action can be derived it says so instead of inventing one. Rewritten every closeout; never queue work.",
    },
    QueueMarkerAnnotation {
        token: "**Roll-up:** / **Subtree:** “<part>” — Next: <owner> — <action>, or 🗑️ deletable",
        meaning: "Beneath the Next row of a Waiting-on-you item with two or more decisions: the Roll-up row spells out the item's counts (`you` = open asks to you, `agent` = worker results not yet integrated plus answers not yet picked up, `done` = struck rows), and one Subtree row per decision says what that part needs: `Next: you — <exact ask>`, `Next: agent — <action>`, or `🗑️ deletable` when every row in it is struck or integrated. Rewritten every closeout; never queue work.",
    },
    QueueMarkerAnnotation {
        token: "⟦local⟧ / ⟦published⟧ / ⟦published+local⟧",
        meaning: "Worker-reported publication state: local changes (✎), published (⇧), or published and then changed locally again (⇧✎). Metadata, not work identity.",
    },
    QueueMarkerAnnotation {
        token: "📫 / 📤",
        meaning: "Older spellings of the reported marker; normalized on the next projection write.",
    },
    QueueMarkerAnnotation {
        token: "⟦<owner>#<N>⟧",
        meaning: "Older spelling of the owner annotation; normalized to `[#<owner>#<N>]`.",
    },
];

/// The compact single-line legend for `icons`, as the binary writes it into a
/// document's `agent:status` component.
pub fn queue_marker_legend_line_for(icons: &QueueIconSet) -> String {
    let mut entries = ALL_QUEUE_MARKERS
        .iter()
        .map(|marker| format!("{} {}", marker.prefix_in(icons), marker.label()))
        .collect::<Vec<_>>();
    entries.push(QUEUE_REPLY_LEGEND_ENTRY.to_string());
    entries.push(TREE_DELETE_LEGEND_ENTRY.to_string());
    entries.push(TREE_KEEP_LEGEND_ENTRY.to_string());
    entries.push(FAILED_ROW_LEGEND_ENTRY.to_string());
    entries.push(QUEUE_TERMINAL_LEGEND_ENTRY.to_string());
    let entries = entries.join(" · ");
    format!("{QUEUE_MARKER_LEGEND_LINE_PREFIX} {entries} ([legend]({QUEUE_MARKER_LEGEND_URL}))")
}

/// The legend line for the process-wide installed palette.
pub fn queue_marker_legend_line() -> String {
    queue_marker_legend_line_for(crate::queue_icons())
}

/// Whether `line` is a binary-owned legend line (any palette, any version of
/// the label text): it starts with [`QUEUE_MARKER_LEGEND_LINE_PREFIX`] and
/// links the legend anchor.
pub fn is_queue_marker_legend_line(line: &str) -> bool {
    let line = line.trim();
    line.starts_with(QUEUE_MARKER_LEGEND_LINE_PREFIX)
        && line.contains(&format!("queue-markers.md#{QUEUE_MARKER_LEGEND_ANCHOR}"))
}

/// Long-help legend for `agent-doc queue` and its lifecycle subcommands.
///
/// Rendered from the built-in defaults, never from [`crate::queue_icons`]:
/// clap builds help before the configured palette is installed, and reading
/// the process palette here would lock the defaults in.
pub fn queue_marker_legend_help() -> String {
    queue_marker_legend_help_for(&QueueIconSet::default())
}

/// [`queue_marker_legend_help`] for an explicit palette (`agent-doc queue
/// legend` prints the installed one).
pub fn queue_marker_legend_help_for(icons: &QueueIconSet) -> String {
    let mut out = String::from(
        "Queue markers (binary-owned prefixes on agent:run / agent:queue rows; never part of the work text):\n",
    );
    for marker in ALL_QUEUE_MARKERS {
        out.push_str(&format!(
            "  {}  {:<18} {}\n",
            marker.prefix_in(icons),
            marker.label(),
            marker.meaning()
        ));
    }
    out.push_str("Annotations:\n");
    for annotation in QUEUE_MARKER_ANNOTATIONS {
        out.push_str(&format!(
            "  {:<16} {}\n",
            annotation.token, annotation.meaning
        ));
    }
    out.push_str(if *icons == QueueIconSet::default() {
        "Defaults shown; override them in [queue_icons] (~/.config/agent-doc/config.toml).\n"
    } else {
        "Configured [queue_icons] palette shown (~/.config/agent-doc/config.toml).\n"
    });
    out.push_str(&format!("Full legend: {QUEUE_MARKER_LEGEND_URL}"));
    out
}

/// The book's marker table, rendered from the defaults. The legend page
/// embeds this text verbatim and a test fails when they drift.
pub fn queue_marker_legend_markdown_table() -> String {
    let icons = QueueIconSet::default();
    let mut out = String::from(
        "| Marker | `[queue_icons]` key | State | Meaning |\n| --- | --- | --- | --- |\n",
    );
    for marker in ALL_QUEUE_MARKERS {
        out.push_str(&format!(
            "| {} | `{}` | {} | {} |\n",
            marker.prefix_in(&icons),
            marker.config_key(),
            marker.label(),
            marker.meaning()
        ));
    }
    out.push_str("\n| Annotation | Meaning |\n| --- | --- |\n");
    for annotation in QUEUE_MARKER_ANNOTATIONS {
        out.push_str(&format!(
            "| `{}` | {} |\n",
            annotation.token, annotation.meaning
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ALL_LIFECYCLE_STATES;

    /// `#queuefail`: the terminal ❌ state is in every rendered legend.
    #[test]
    fn the_failed_terminal_state_is_in_every_legend() {
        let line = queue_marker_legend_line_for(&QueueIconSet::default());
        assert!(line.contains(FAILED_ROW_LEGEND_ENTRY), "{line}");
        let help = queue_marker_legend_help();
        assert!(help.contains(FAILED_ROW_MEANING), "{help}");
        assert!(help.contains("agent-doc queue fail"), "{help}");
        let table = queue_marker_legend_markdown_table();
        assert!(table.contains("| `❌` |"), "{table}");
    }

    /// Destructures every palette field without `..`: adding a
    /// `[queue_icons]` field fails to compile here until it is given a
    /// legend entry, and the assertion proves the entry exists.
    #[test]
    fn every_palette_field_has_a_legend_entry() {
        let QueueIconSet {
            seen,
            pending,
            blocked,
            claimed,
            running,
            reported,
            lost,
            lost_claimed,
            lost_running,
            lost_reported,
            reconciling,
            unknown,
            skipped,
            awaiting_operator,
            operator_action,
            prioritized,
            agent_prioritized,
        } = QueueIconSet::default();
        let fields = [
            seen,
            pending,
            blocked,
            claimed,
            running,
            reported,
            lost,
            lost_claimed,
            lost_running,
            lost_reported,
            reconciling,
            unknown,
            skipped,
            awaiting_operator,
            operator_action,
            prioritized,
            agent_prioritized,
        ];
        let icons = QueueIconSet::default();
        let legend: Vec<&str> = ALL_QUEUE_MARKERS
            .iter()
            .map(|marker| marker.prefix_in(&icons))
            .collect();
        assert_eq!(fields.len(), ALL_QUEUE_MARKERS.len());
        for field in &fields {
            assert!(
                legend.contains(&field.as_str()),
                "{field} has no legend entry"
            );
        }
        let keys: Vec<&str> = icons.entries().iter().map(|(key, _)| *key).collect();
        let legend_keys: Vec<&str> = ALL_QUEUE_MARKERS
            .iter()
            .map(|marker| marker.config_key())
            .collect();
        assert_eq!(keys, legend_keys, "legend order must match the palette");
    }

    /// The exhaustive match fails to compile for a new lifecycle variant; the
    /// assertions prove it is in both the lifecycle and legend lists.
    #[test]
    fn every_lifecycle_state_is_listed_and_documented() {
        for state in [
            QueueLifecycleMarker::Seen,
            QueueLifecycleMarker::Pending,
            QueueLifecycleMarker::Blocked,
            QueueLifecycleMarker::Claimed,
            QueueLifecycleMarker::Running,
            QueueLifecycleMarker::Reported,
            QueueLifecycleMarker::Lost,
            QueueLifecycleMarker::LostClaimed,
            QueueLifecycleMarker::LostRunning,
            QueueLifecycleMarker::LostReported,
            QueueLifecycleMarker::Reconciling,
            QueueLifecycleMarker::Unknown,
            QueueLifecycleMarker::Skipped,
            QueueLifecycleMarker::AwaitingOperator,
        ] {
            match state {
                QueueLifecycleMarker::Seen
                | QueueLifecycleMarker::Pending
                | QueueLifecycleMarker::Blocked
                | QueueLifecycleMarker::Claimed
                | QueueLifecycleMarker::Running
                | QueueLifecycleMarker::Reported
                | QueueLifecycleMarker::Lost
                | QueueLifecycleMarker::LostClaimed
                | QueueLifecycleMarker::LostRunning
                | QueueLifecycleMarker::LostReported
                | QueueLifecycleMarker::Reconciling
                | QueueLifecycleMarker::Unknown
                | QueueLifecycleMarker::Skipped
                | QueueLifecycleMarker::AwaitingOperator => {}
            }
            assert!(ALL_LIFECYCLE_STATES.contains(&state), "{state:?}");
            assert!(
                ALL_QUEUE_MARKERS.contains(&QueueMarker::Lifecycle(state)),
                "{state:?} has no legend entry"
            );
            let marker = QueueMarker::Lifecycle(state);
            assert_eq!(
                marker.prefix_in(&QueueIconSet::default()),
                state.default_prefix()
            );
        }
        assert_eq!(ALL_LIFECYCLE_STATES.len(), 14);
        assert_eq!(QueueLifecycleMarker::Seen.default_prefix(), "👀");
        assert!(
            QueueMarker::Lifecycle(QueueLifecycleMarker::Seen)
                .meaning()
                .contains("👀"),
            "the spec names the seen glyph"
        );
    }

    #[test]
    fn help_line_and_table_name_every_marker() {
        let icons = QueueIconSet::default();
        let help = queue_marker_legend_help();
        let line = queue_marker_legend_line_for(&icons);
        let table = queue_marker_legend_markdown_table();
        for marker in ALL_QUEUE_MARKERS {
            let prefix = marker.prefix_in(&icons);
            for (surface, text) in [("help", &help), ("line", &line), ("table", &table)] {
                assert!(
                    text.contains(prefix),
                    "{surface} is missing {prefix} ({marker:?})"
                );
            }
            assert!(help.contains(marker.meaning()));
            assert!(table.contains(marker.meaning()));
            assert!(line.contains(marker.label()));
        }
        for annotation in QUEUE_MARKER_ANNOTATIONS {
            assert!(help.contains(annotation.token));
            assert!(table.contains(annotation.token));
        }
        assert!(help.contains("🔄  needs reconcile"));
        assert!(help.contains("⛔  blocked"));
        assert!(line.contains("⛔ blocked"));
        assert!(help.contains("☑️  keep: worker done"));
        assert!(line.contains("☑️ keep: worker done"));
        assert!(line.contains(QUEUE_TERMINAL_LEGEND_ENTRY));
        // `#treetopglyph`: both tree glyphs are on every surface.
        for (glyph, entry, meaning) in [
            (
                TREE_DELETE_GLYPH,
                TREE_DELETE_LEGEND_ENTRY,
                TREE_DELETE_MEANING,
            ),
            (TREE_KEEP_GLYPH, TREE_KEEP_LEGEND_ENTRY, TREE_KEEP_MEANING),
        ] {
            assert!(line.contains(entry), "{line}");
            assert!(help.contains(glyph) && help.contains(meaning));
            assert!(table.contains(glyph) && table.contains(meaning));
        }
        assert_eq!(
            line.matches(AGENT_DOC_REPLY_GLYPH).count(),
            1,
            "the legend names the generated-row glyph exactly once: {line}"
        );
        assert!(line.contains(QUEUE_REPLY_LEGEND_ENTRY), "{line}");
        assert!(help.contains(QUEUE_REPLY_MEANING));
        assert!(table.contains(QUEUE_REPLY_MEANING));
        assert!(table.contains(QUEUE_TERMINAL_TOKEN));
        assert!(table.contains(QUEUE_TERMINAL_MEANING));
    }

    #[test]
    fn legend_line_is_single_line_and_self_identifying() {
        let line = queue_marker_legend_line_for(&QueueIconSet::default());
        assert!(!line.contains('\n'));
        assert!(is_queue_marker_legend_line(&line));
        assert!(is_queue_marker_legend_line(&format!("  {line}  ")));
        // Never an annotation or list shape a queue/tracked-work parser reads.
        assert!(!line.contains("[#"));
        assert!(!line.trim_start().starts_with('-'));
        assert!(!is_queue_marker_legend_line(
            "Queue markers: the 🔄 row is stale"
        ));
        assert!(!is_queue_marker_legend_line("Status: all green"));
    }

    #[test]
    fn legend_line_follows_a_custom_palette() {
        let icons = QueueIconSet::from_config(&crate::QueueIconConfig {
            reconciling: Some("RECON>".into()),
            ..crate::QueueIconConfig::default()
        })
        .unwrap();
        let line = queue_marker_legend_line_for(&icons);
        assert!(line.contains("RECON> needs reconcile"));
        assert!(!line.contains("🔄"));
        assert!(is_queue_marker_legend_line(&line));
    }

    /// The book page embeds the generated table verbatim.
    #[test]
    fn book_legend_page_matches_the_generated_table() {
        let page = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../docs/guide/queue-markers.md"
        ))
        .expect("docs/guide/queue-markers.md exists");
        assert!(
            page.contains(&queue_marker_legend_markdown_table()),
            "docs/guide/queue-markers.md drifted from the generated legend; \
             paste the output of `agent-doc queue legend --markdown` into it"
        );
        assert!(page.starts_with("# Queue Markers"));
    }

    /// The README's short table is prose, so it is checked for coverage
    /// rather than embedded: every default prefix and the stable anchor link.
    #[test]
    fn readme_queue_marker_section_covers_every_marker() {
        let readme = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../README.md"))
            .expect("README.md exists");
        let section = readme
            .split("\n## Queue markers\n")
            .nth(1)
            .and_then(|rest| rest.split("\n## ").next())
            .expect("README.md has a `## Queue markers` section");
        let icons = QueueIconSet::default();
        for marker in ALL_QUEUE_MARKERS {
            let prefix = marker.prefix_in(&icons);
            assert!(
                section.contains(&format!("`{prefix}`")),
                "README queue markers section is missing {prefix}"
            );
        }
        assert!(
            section.contains(&format!("`{AGENT_DOC_REPLY_GLYPH}`")),
            "README queue markers section is missing the generated-row glyph"
        );
        assert!(section.contains("docs/guide/queue-markers.md#queue-markers"));
    }
}
