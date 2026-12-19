//! Agent provenance for binary queue writes (`#queueeditselfsteer`).
//!
//! Mid-turn steering compares the live queue against what the agent was last
//! told (`SteeringWatermark::acknowledged_queue`). A queue write the binary
//! makes on the agent's behalf (`agent-doc queue edit`, `queue follow-up`, a
//! detached `queue report-complete` follow-up insertion, the controller
//! projection of that retained report-complete or `queue follow-up` target, or a
//! claim/start/report lifecycle repaint) changes the live queue too. Before
//! this module, nothing told the watermark about that write, so the next
//! observation reported the agent's own edit back to the same turn as
//! operator steering: a `queue edit` of the running row arrived as
//! `change=deleted current_item=true` ("the operator removed the item this
//! turn is executing") plus `change=added` for the new text.
//!
//! Every landed binary queue write is recorded as an [`AgentQueueWrite`]: the
//! executable-row transitions from the document it planned against to the one
//! it wrote, under a per-document sequence number. Each steering consumer
//! replays the writes it has not yet seen onto its acknowledged queue
//! ([`rebase_through_agent_queue_writes`]) before it observes, so the agent's
//! own rows read as already known and only operator edits remain steering.
//!
//! The replay is fail-safe. A transition applies only while its effect is
//! still visible: a row the write replaced or removed must still be absent
//! from the live queue. An operator edit made after the agent write still
//! differs from the acknowledged row and is still reported, with the agent's
//! text as its `previous`.

use serde::{Deserialize, Serialize};

use super::{SteeringWatermark, executable_queue_items};

/// One executable queue row an agent write changed, by normalized lineage
/// text (the same text `acknowledged_queue` holds).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentQueueTransition {
    /// The row before the write. `None` when the write added the row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// The row after the write. `None` when the write removed the row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    /// For an added row: the row that precedes it after the write, so a
    /// replay can insert it in queue order. `None` means the queue start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
}

/// One landed agent queue write, in per-document sequence order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentQueueWrite {
    pub seq: u64,
    /// The writer, for diagnostics (`queue_row_edit`,
    /// `queue_claim_runtime_projection`, ...).
    #[serde(default)]
    pub source: String,
    pub transitions: Vec<AgentQueueTransition>,
}

/// The executable-row transitions from `before` to `after`.
///
/// Rows are aligned in queue order. A replaced run pairs its rows by
/// position: the binary planned the write, so a 1:1 replacement is an edit of
/// that row (a `queue edit --text` keeps its place even when it changes the
/// row's work identity). A row that only moved is not a transition.
pub fn agent_queue_write_transitions(before: &str, after: &str) -> Vec<AgentQueueTransition> {
    let old: Vec<String> = executable_queue_items(before)
        .into_iter()
        .map(|item| item.norm)
        .collect();
    let new: Vec<String> = executable_queue_items(after)
        .into_iter()
        .map(|item| item.norm)
        .collect();
    if old == new {
        return Vec::new();
    }
    let mut transitions = Vec::new();
    let preceding = |index: usize| index.checked_sub(1).map(|i| new[i].clone());
    for op in similar::capture_diff_slices(similar::Algorithm::Myers, &old, &new) {
        match op {
            similar::DiffOp::Equal { .. } => {}
            similar::DiffOp::Delete {
                old_index, old_len, ..
            } => {
                for row in &old[old_index..old_index + old_len] {
                    transitions.push(AgentQueueTransition {
                        from: Some(row.clone()),
                        to: None,
                        after: None,
                    });
                }
            }
            similar::DiffOp::Insert {
                new_index, new_len, ..
            } => {
                for (index, row) in new.iter().enumerate().skip(new_index).take(new_len) {
                    transitions.push(AgentQueueTransition {
                        from: None,
                        to: Some(row.clone()),
                        after: preceding(index),
                    });
                }
            }
            similar::DiffOp::Replace {
                old_index,
                old_len,
                new_index,
                new_len,
            } => {
                for offset in 0..old_len.max(new_len) {
                    let from = (offset < old_len).then(|| old[old_index + offset].clone());
                    let to = (offset < new_len).then(|| new[new_index + offset].clone());
                    let after = (from.is_none() && to.is_some())
                        .then(|| preceding(new_index + offset))
                        .flatten();
                    transitions.push(AgentQueueTransition { from, to, after });
                }
            }
        }
    }
    // A row the write only moved is neither removed nor added.
    let removed: Vec<String> = transitions
        .iter()
        .filter(|t| t.to.is_none())
        .filter_map(|t| t.from.clone())
        .collect();
    let added: Vec<String> = transitions
        .iter()
        .filter(|t| t.from.is_none())
        .filter_map(|t| t.to.clone())
        .collect();
    transitions.retain(|t| match (&t.from, &t.to) {
        (Some(from), None) => !added.contains(from),
        (None, Some(to)) => !removed.contains(to),
        _ => true,
    });
    transitions
}

/// Replay the agent writes this watermark has not seen onto its acknowledged
/// queue, so they are known to the agent and never surface as operator
/// steering. `current` is the live document the consumer is about to observe.
///
/// Returns how many transitions applied.
pub fn rebase_through_agent_queue_writes(
    watermark: &mut SteeringWatermark,
    writes: &[AgentQueueWrite],
    current: &str,
) -> usize {
    let mut pending: Vec<&AgentQueueWrite> = writes
        .iter()
        .filter(|write| write.seq > watermark.agent_queue_writes_through)
        .collect();
    if pending.is_empty() {
        return 0;
    }
    pending.sort_by_key(|write| write.seq);
    let live: Vec<String> = executable_queue_items(current)
        .into_iter()
        .map(|item| item.norm)
        .collect();
    let live_count = |text: &str| live.iter().filter(|row| *row == text).count();
    let mut applied = 0;
    for write in &pending {
        for transition in &write.transitions {
            let acknowledged = &mut watermark.acknowledged_queue;
            match (&transition.from, &transition.to) {
                (Some(from), to) => {
                    // The write's removal of `from` must still be in effect:
                    // the live queue holds fewer copies than the agent knows.
                    let Some(index) = acknowledged.iter().position(|row| row == from) else {
                        continue;
                    };
                    if live_count(from) >= ack_count(acknowledged, from) {
                        continue;
                    }
                    match to {
                        Some(to) if ack_count(acknowledged, to) < live_count(to).max(1) => {
                            acknowledged[index] = to.clone();
                        }
                        _ => {
                            acknowledged.remove(index);
                        }
                    }
                    if watermark.current_item.as_deref() == Some(from.as_str())
                        && let Some(to) = to
                    {
                        watermark.current_item = Some(to.clone());
                    }
                    applied += 1;
                }
                (None, Some(to)) => {
                    if ack_count(acknowledged, to) >= live_count(to).max(1) {
                        continue;
                    }
                    let index = match &transition.after {
                        None => 0,
                        Some(anchor) => acknowledged
                            .iter()
                            .rposition(|row| row == anchor)
                            .map_or(acknowledged.len(), |i| i + 1),
                    };
                    acknowledged.insert(index, to.clone());
                    applied += 1;
                }
                (None, None) => {}
            }
        }
        watermark.agent_queue_writes_through = watermark.agent_queue_writes_through.max(write.seq);
    }
    applied
}

fn ack_count(acknowledged: &[String], text: &str) -> usize {
    acknowledged.iter().filter(|row| *row == text).count()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::super::{
        DEFAULT_STEERING_DEBOUNCE_MS, ObserveContext, SteeringChange, SteeringDispatch, observe,
        render_steering_context,
    };
    use super::*;

    fn doc(queue: &str) -> String {
        doc_with_marker("<!-- agent:queue -->", queue)
    }

    fn doc_with_marker(marker: &str, queue: &str) -> String {
        format!(
            "# Session\n\n{marker}\n{queue}<!-- /agent:queue -->\n\n<!-- agent:exchange -->\nEarlier prompt.\n<!-- /agent:exchange -->\n"
        )
    }

    fn quiet_ctx(owned: &BTreeSet<String>) -> ObserveContext<'_> {
        ObserveContext {
            now_ms: 100_000,
            document_changed_ms: Some(0),
            debounce_ms: DEFAULT_STEERING_DEBOUNCE_MS,
            binary_owned_queue_ids: owned,
            explicit_send: false,
            max_hold_ms: agent_doc_debounce::edit_settle::DEFAULT_MAX_HOLD_MS,
            classifier: &agent_doc_debounce::edit_settle::DeterministicOnly,
            median_pause_ms: None,
        }
    }

    fn write(seq: u64, before: &str, after: &str) -> AgentQueueWrite {
        AgentQueueWrite {
            seq,
            source: "queue_row_edit".to_string(),
            transitions: agent_queue_write_transitions(before, after),
        }
    }

    /// The reported symptom: the coordinator's `queue edit --text` of the row
    /// its turn is executing came back as "the operator REMOVED the queue item
    /// this turn is executing" plus an added item. With the write recorded, the
    /// same edit is the agent's own and steers nothing.
    #[test]
    fn coordinator_queue_edit_of_the_current_row_is_not_operator_steering() {
        let owned = BTreeSet::new();
        let baseline = doc("- fix the alpha parser\n- update the beta table\n");
        let edited =
            doc("- fix the alpha parser and add the gamma test\n- update the beta table\n");
        let watermark = SteeringWatermark::seed(
            "cycle-1",
            &baseline,
            Some("fix the alpha parser"),
            Vec::new(),
        );

        // Without provenance the agent's write reads as operator steering.
        let unattributed = observe(&watermark, &edited, &quiet_ctx(&owned));
        assert!(
            !unattributed.ready.is_empty(),
            "the repro must steer without provenance"
        );

        let mut rebased = watermark.clone();
        let applied = rebase_through_agent_queue_writes(
            &mut rebased,
            &[write(1, &baseline, &edited)],
            &edited,
        );
        assert_eq!(applied, 1);
        assert_eq!(rebased.agent_queue_writes_through, 1);
        assert_eq!(
            rebased.current_item.as_deref(),
            Some("fix the alpha parser and add the gamma test"),
            "the running row follows the agent's edit"
        );
        let obs = observe(&rebased, &edited, &quiet_ctx(&owned));
        assert!(obs.ready.is_empty(), "{:?}", obs.ready);
        assert_eq!(obs.pending, 0);

        // Replaying the same write again is a no-op.
        let mut again = obs.next.clone();
        assert_eq!(
            rebase_through_agent_queue_writes(&mut again, &[write(1, &baseline, &edited)], &edited),
            0
        );
    }

    /// An identity-changing `queue edit` (a different tracked id) is still one
    /// row the agent replaced in place, never a deletion plus an addition.
    #[test]
    fn identity_changing_edit_pairs_by_position() {
        let before = doc("- do [#alpha]\n- do [#beta]\n");
        let after = doc("- do [#gamma]\n- do [#beta]\n");
        assert_eq!(
            agent_queue_write_transitions(&before, &after),
            vec![AgentQueueTransition {
                from: Some("do [#alpha]".to_string()),
                to: Some("do [#gamma]".to_string()),
                after: None,
            }]
        );
        let owned = BTreeSet::new();
        let mut watermark =
            SteeringWatermark::seed("cycle-1", &before, Some("do [#alpha]"), Vec::new());
        let unattributed = observe(&watermark, &after, &quiet_ctx(&owned));
        assert!(
            unattributed
                .ready
                .iter()
                .any(|item| item.change == SteeringChange::Deleted && item.current_item),
            "repro: {:?}",
            unattributed.ready
        );
        rebase_through_agent_queue_writes(&mut watermark, &[write(1, &before, &after)], &after);
        let obs = observe(&watermark, &after, &quiet_ctx(&owned));
        assert!(obs.ready.is_empty(), "{:?}", obs.ready);
    }

    /// A binary lifecycle repaint (claim, start, report-complete) that also
    /// rewrites the row's text is the binary's own projection.
    #[test]
    fn binary_marker_repaints_with_text_changes_are_not_steering() {
        let owned = BTreeSet::new();
        let marker = "<!-- agent:queue subagents -->";
        let pending = doc_with_marker(marker, "- 📥 do [#alpha]\n- do [#beta]\n");
        let claimed = doc_with_marker(marker, "- 🟡 do [#alpha]\n- do [#beta]\n");
        let running = doc_with_marker(marker, "- 🚧 do [#alpha]\n- do [#beta]\n");
        let reported = doc_with_marker(
            marker,
            "- 🔄 do [#alpha] (stays open: integration pending)\n- do [#beta]\n",
        );
        let mut watermark = SteeringWatermark::seed("cycle-1", &pending, None, Vec::new());
        let mut writes = Vec::new();
        for (seq, (before, after)) in [
            (&pending, &claimed),
            (&claimed, &running),
            (&running, &reported),
        ]
        .into_iter()
        .enumerate()
        {
            writes.push(write(seq as u64 + 1, before, after));
        }
        let unattributed = observe(&watermark, &reported, &quiet_ctx(&owned));
        assert!(
            !unattributed.ready.is_empty(),
            "repro must steer without provenance"
        );
        rebase_through_agent_queue_writes(&mut watermark, &writes, &reported);
        let obs = observe(&watermark, &reported, &quiet_ctx(&owned));
        assert!(obs.ready.is_empty(), "{:?}", obs.ready);
    }

    /// A genuine operator edit of the same row after the agent's write still
    /// steers, against the agent's text.
    #[test]
    fn operator_edit_after_an_agent_write_still_steers() {
        let owned = BTreeSet::new();
        let baseline = doc("- fix the alpha parser\n- update the beta table\n");
        let edited =
            doc("- fix the alpha parser and add the gamma test\n- update the beta table\n");
        let operator = doc(
            "- fix the alpha parser and add the gamma test\n- update the beta table and the delta chart\n",
        );
        let mut watermark = SteeringWatermark::seed(
            "cycle-1",
            &baseline,
            Some("fix the alpha parser"),
            Vec::new(),
        );
        rebase_through_agent_queue_writes(
            &mut watermark,
            &[write(1, &baseline, &edited)],
            &operator,
        );
        let obs = observe(&watermark, &operator, &quiet_ctx(&owned));
        assert_eq!(obs.ready.len(), 1, "{:?}", obs.ready);
        assert_eq!(obs.ready[0].change, SteeringChange::Edited);
        assert_eq!(
            obs.ready[0].previous.as_deref(),
            Some("update the beta table")
        );
        assert_eq!(
            obs.ready[0].verbatim,
            "update the beta table and the delta chart"
        );

        // An operator rewrite of the agent-edited current row steers too,
        // with the agent's text as what the turn last knew.
        let rewrite = doc("- fix the alpha parser only\n- update the beta table\n");
        let mut watermark = SteeringWatermark::seed(
            "cycle-1",
            &baseline,
            Some("fix the alpha parser"),
            Vec::new(),
        );
        rebase_through_agent_queue_writes(
            &mut watermark,
            &[write(1, &baseline, &edited)],
            &rewrite,
        );
        let obs = observe(&watermark, &rewrite, &quiet_ctx(&owned));
        assert_eq!(obs.ready.len(), 1, "{:?}", obs.ready);
        assert!(obs.ready[0].current_item, "{:?}", obs.ready[0]);
        assert_eq!(obs.ready[0].change, SteeringChange::Edited);
        assert_eq!(
            obs.ready[0].previous.as_deref(),
            Some("fix the alpha parser and add the gamma test")
        );
    }

    /// The observed loop. An older binary re-inserted a bare
    /// pull-request title comment beside a reported claimed copy, and
    /// synthesized a follow-up under that copy. Steering reported both as
    /// `dispatch=subagent change=added` and asked for a claim. Neither is
    /// work, so neither steers. An operator row added beside them still does.
    #[test]
    fn added_title_comment_and_its_debris_never_steer() {
        let owned = BTreeSet::new();
        let mark = "<!-- agent-doc:pr-title -->";
        let title = "fix(queue): keep a struck pull-request title comment inert";
        let marker = "<!-- agent:run id=\"main\" subagents -->";
        let tree = |extra_copy: &str, follow_up: &str| {
            format!(
                "- ### https://github.com/acme/widgets/pull/12\n{extra_copy}  - ☑️ [#subagent:pr12title#2] %% {title} %% {mark} [#q-fb664ef05c28]\n    - **Response [#r-efb879f11139]**\n      - **State:** Complete.\n{follow_up}  - %% fix/x %%\n  - %% open %%\n  - #review\n"
            )
        };
        let baseline =
            doc_with_marker(marker, &tree("", "")).replace("agent:queue -->", "agent:run -->");
        let current = doc_with_marker(
            marker,
            &format!(
                "{}- write the delta notes\n",
                tree(
                    &format!("  - %% {title} %% {mark}\n"),
                    "    - 📥 Complete the remaining work for the parent item.\n"
                )
            ),
        )
        .replace("agent:queue -->", "agent:run -->");
        let watermark = SteeringWatermark::seed("cycle-1", &baseline, None, Vec::new());
        let obs = observe(&watermark, &current, &quiet_ctx(&owned));
        let ready = obs
            .ready
            .iter()
            .map(|item| (item.change, item.verbatim.clone()))
            .collect::<Vec<_>>();
        assert!(
            ready
                .iter()
                .all(|(_, verbatim)| !verbatim.contains("pr-title")
                    && !verbatim.contains("Complete the remaining work")),
            "{ready:?}"
        );
        assert_eq!(
            ready,
            vec![(SteeringChange::Added, "write the delta notes".to_string())],
            "{ready:?}"
        );
        assert_eq!(obs.ready[0].dispatch, SteeringDispatch::Subagent);
    }

    /// An agent-added follow-up row and an agent-removed row are known to the
    /// agent; an operator row added beside them still steers.
    #[test]
    fn agent_follow_up_insertions_are_known_operator_additions_still_steer() {
        let owned = BTreeSet::new();
        let baseline = doc("- fix the alpha parser\n- update the beta table\n");
        let followed = doc(
            "- fix the alpha parser\n- agent: run the gamma install\n- update the beta table\n",
        );
        let operator = doc(
            "- fix the alpha parser\n- agent: run the gamma install\n- update the beta table\n- write the delta notes\n",
        );
        let mut watermark = SteeringWatermark::seed(
            "cycle-1",
            &baseline,
            Some("fix the alpha parser"),
            Vec::new(),
        );
        rebase_through_agent_queue_writes(
            &mut watermark,
            &[write(1, &baseline, &followed)],
            &operator,
        );
        assert_eq!(
            watermark.acknowledged_queue,
            [
                "fix the alpha parser",
                "agent: run the gamma install",
                "update the beta table"
            ]
        );
        let obs = observe(&watermark, &operator, &quiet_ctx(&owned));
        assert_eq!(obs.ready.len(), 1, "{:?}", obs.ready);
        assert_eq!(obs.ready[0].change, SteeringChange::Added);
        assert_eq!(obs.ready[0].verbatim, "write the delta notes");

        // The agent consuming the current row is not an operator deletion.
        let consumed = doc("- update the beta table\n");
        let mut watermark = SteeringWatermark::seed(
            "cycle-1",
            &baseline,
            Some("fix the alpha parser"),
            Vec::new(),
        );
        rebase_through_agent_queue_writes(
            &mut watermark,
            &[write(1, &baseline, &consumed)],
            &consumed,
        );
        let obs = observe(&watermark, &consumed, &quiet_ctx(&owned));
        assert!(obs.ready.is_empty(), "{:?}", obs.ready);
    }

    /// The same operator deletion of the current row is still steering when no
    /// agent write removed it.
    #[test]
    fn operator_deletion_of_the_current_row_still_steers_beside_an_unrelated_agent_write() {
        let owned = BTreeSet::new();
        let baseline = doc("- fix the alpha parser\n- update the beta table\n");
        let agent = doc("- fix the alpha parser\n- update the beta table and chart\n");
        let operator = doc("- update the beta table and chart\n");
        let mut watermark = SteeringWatermark::seed(
            "cycle-1",
            &baseline,
            Some("fix the alpha parser"),
            Vec::new(),
        );
        rebase_through_agent_queue_writes(
            &mut watermark,
            &[write(1, &baseline, &agent)],
            &operator,
        );
        let obs = observe(&watermark, &operator, &quiet_ctx(&owned));
        assert_eq!(obs.ready.len(), 1, "{:?}", obs.ready);
        assert_eq!(obs.ready[0].change, SteeringChange::Deleted);
        assert!(obs.ready[0].current_item);
    }

    /// Legend: `🔄` (and every other held lifecycle marker) is never
    /// redispatched, so a change to such a row is never `dispatch=subagent`,
    /// even in a `subagents` queue.
    #[test]
    fn held_lifecycle_rows_are_never_subagent_dispatch() {
        let owned = BTreeSet::new();
        let marker = "<!-- agent:queue subagents -->";
        let baseline = doc_with_marker(marker, "- fix the alpha parser\n");
        for held in ["🔄", "☑️", "🚧", "🟡"] {
            let current = doc_with_marker(
                marker,
                &format!("- fix the alpha parser\n- {held} update the beta table\n"),
            );
            let watermark = SteeringWatermark::seed(
                "cycle-1",
                &baseline,
                Some("fix the alpha parser"),
                Vec::new(),
            );
            let obs = observe(&watermark, &current, &quiet_ctx(&owned));
            assert_eq!(obs.ready.len(), 1, "{held}: {:?}", obs.ready);
            assert_ne!(obs.ready[0].dispatch, SteeringDispatch::Subagent, "{held}");
            let rendered = render_steering_context("plan.md", &obs.ready, 0).unwrap();
            assert!(
                !rendered.contains("dispatch=subagent"),
                "{held}: {rendered}"
            );
        }
        // A pending row in the same queue still dispatches to a subagent.
        let current = doc_with_marker(
            marker,
            "- fix the alpha parser\n- 📥 update the beta table\n",
        );
        let watermark = SteeringWatermark::seed(
            "cycle-1",
            &baseline,
            Some("fix the alpha parser"),
            Vec::new(),
        );
        let obs = observe(&watermark, &current, &quiet_ctx(&owned));
        assert_eq!(obs.ready.len(), 1, "{:?}", obs.ready);
        assert_eq!(obs.ready[0].dispatch, SteeringDispatch::Subagent);
    }

    #[test]
    fn moved_rows_are_not_transitions() {
        let before = doc("- alpha task\n- beta task\n");
        let after = doc("- beta task\n- alpha task\n");
        assert!(agent_queue_write_transitions(&before, &after).is_empty());
    }
}
