//! `#blockedlabelflip`: the one rendering decision for a held queue row.
//!
//! Several writers paint the same row: preflight queue maintenance, the queue
//! command projector (whole document, or one claim's row with every other row
//! kept), the relay's controller-handoff overlay, and the disregard repaint.
//! Each derives the label from the same document, so each must read the same
//! facts. When one of them forgot the open prompt-blocker review, it painted
//! `⛔` where the others painted `⛔ ⟦blocked by prompt-blocker-…⟧`, the row
//! flipped on every other command, and the editor copy and the disk file
//! differed until the next save.
//!
//! [`RowHold::observe`] takes every fact that can hold a row, so a writer
//! cannot leave one out, and [`RowHold::citations`] is the only place their
//! order is decided.

use agent_doc_document::queue_projection::{QueueLifecycleMarker, blocked_marker_ids};
use agent_doc_element_queue::QueueItemIdentity;

use crate::document_queue::{OrderedStepWait, with_step_wait_citation};
use crate::prompt_pressure::{ReviewBlockedPrompts, blocked_row_citations};
use crate::queue_blocked::QueueBlockers;

/// Everything that holds one live queue row out of drain and dispatch.
#[derive(Debug, Clone)]
pub struct RowHold<'a> {
    tracked: Option<&'a [String]>,
    review_id: Option<&'a str>,
    external_review: bool,
    step: Option<&'a OrderedStepWait>,
    agent_citation: Option<String>,
}

impl<'a> RowHold<'a> {
    /// Observe the holds of the row `text` with work `identity`.
    ///
    /// `step` is the row's `ordered_step_waits` entry. `agent_citation` is the
    /// `agent=<name>` citation of a refused stage harness
    /// (`#stageagentharness`): the CLI passes the hold it derived, and a writer
    /// that cannot see the launch `PATH` passes the painted one.
    pub fn observe(
        text: &str,
        identity: &QueueItemIdentity,
        blockers: &'a QueueBlockers,
        reviews: &'a ReviewBlockedPrompts,
        step: Option<&'a OrderedStepWait>,
        agent_citation: Option<String>,
    ) -> Self {
        Self {
            tracked: blockers.blockers_for_row(text),
            review_id: reviews.holding_review_id(text, identity),
            external_review: reviews.holds_external_identity(identity),
            step,
            agent_citation,
        }
    }

    /// An open review waits on external evidence. It outranks every attempt.
    pub fn externally_blocked(&self) -> bool {
        self.external_review
    }

    /// An open review holds the row (`#blockerreportterminal`).
    pub fn review_held(&self) -> bool {
        self.review_id.is_some()
    }

    /// Whether anything holds the row, so it rests `⛔`.
    pub fn is_blocked(&self) -> bool {
        self.external_review
            || self.review_id.is_some()
            || self.tracked.is_some()
            || self.step.is_some()
            || self.agent_citation.is_some()
    }

    /// The ids the row's `⛔ ⟦blocked by …⟧` label names, in label order.
    pub fn citations(&self) -> Vec<String> {
        let mut citations = with_step_wait_citation(
            blocked_row_citations(self.tracked.unwrap_or_default(), self.review_id),
            self.step,
        );
        if let Some(agent) = &self.agent_citation
            && !citations.contains(agent)
        {
            citations.push(agent.clone());
        }
        citations
    }

    /// The label ids for a row painted with `marker`. Only `⛔` has a label.
    pub fn citations_for(&self, marker: QueueLifecycleMarker) -> Vec<String> {
        if marker == QueueLifecycleMarker::Blocked {
            self.citations()
        } else {
            Vec::new()
        }
    }

    /// The label ids for a row whose painted marker a writer keeps because the
    /// row is not its subject. A `⛔` nothing holds any more keeps the label it
    /// shows: only a writer that owns the row may retire it.
    pub fn citations_for_kept_row(&self, marker: QueueLifecycleMarker, text: &str) -> Vec<String> {
        if marker == QueueLifecycleMarker::Blocked && !self.is_blocked() {
            return blocked_marker_ids(text);
        }
        self.citations_for(marker)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prompt_pressure::review_blocked_prompts;
    use crate::queue_claim::claim_identity;

    const REVIEW: &str = concat!(
        "<!-- agent:review -->\n",
        "- [/] [#prompt-blocker-widget] The widget waits on a choice.\n",
        "  - **Complete by:** record the choice\n",
        "  - **Prompt:** #ship the widget [#q-0123456789ab]\n",
        "<!-- /agent:review -->\n",
    );
    const ROW: &str = "⛔ ⟦blocked by prompt-blocker-widget⟧ #ship the widget [#q-0123456789ab]";

    fn citations(document: &str, row: &str, agent: Option<&str>) -> Vec<String> {
        let blockers = QueueBlockers::from_content(document);
        let reviews = review_blocked_prompts(document);
        RowHold::observe(
            row,
            &claim_identity(row),
            &blockers,
            &reviews,
            None,
            agent.map(str::to_string),
        )
        .citations_for_kept_row(QueueLifecycleMarker::Blocked, row)
    }

    #[test]
    fn an_open_review_is_cited_whatever_label_the_row_shows() {
        for row in [ROW, "⛔ #ship the widget [#q-0123456789ab]"] {
            assert_eq!(citations(REVIEW, row, None), ["prompt-blocker-widget"]);
        }
        assert_eq!(
            citations(REVIEW, ROW, Some("agent=grok")),
            ["prompt-blocker-widget", "agent=grok"]
        );
    }

    /// A resolved review and a review archived out of the document both stop
    /// holding the row. A kept row is not relabelled by a writer it is not the
    /// subject of; its owner retires the `⛔`.
    #[test]
    fn a_resolved_or_archived_review_holds_nothing_and_keeps_the_shown_label() {
        for document in [REVIEW.replace("- [/]", "- [x]"), String::new()] {
            let blockers = QueueBlockers::from_content(&document);
            let reviews = review_blocked_prompts(&document);
            let hold = RowHold::observe(ROW, &claim_identity(ROW), &blockers, &reviews, None, None);
            assert!(!hold.is_blocked());
            assert!(hold.citations().is_empty());
            assert_eq!(citations(&document, ROW, None), ["prompt-blocker-widget"]);
        }
    }

    #[test]
    fn only_a_blocked_marker_carries_a_label() {
        let blockers = QueueBlockers::from_content(REVIEW);
        let reviews = review_blocked_prompts(REVIEW);
        let hold = RowHold::observe(ROW, &claim_identity(ROW), &blockers, &reviews, None, None);
        assert!(hold.is_blocked() && hold.review_held() && !hold.externally_blocked());
        assert!(hold.citations_for(QueueLifecycleMarker::Running).is_empty());
    }
}
